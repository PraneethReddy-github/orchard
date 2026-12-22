//! A fake phone sends backups: whole, changed, cut off, refused and hostile ones.

mod fake;

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fake::{Backup, Device, Fake, record, start, within};
use orchard_core::backup::{About, BackupError, Vault};
use orchard_core::device::{DeviceBus, Link};
use orchard_usb::UsbBus;
use plist::{Dictionary, Value};

const UDID: &str = "00008110-000A1111";
static GO: AtomicBool = AtomicBool::new(false);

fn phone() -> (tempfile::TempDir, Fake, UsbBus) {
    let (dir, fake, bus) = start([Device::new(1, UDID, Link::Usb).trusted()]);
    fake.set_pair_record_for(UDID, record("HOST").bytes);
    (dir, fake, bus)
}

/// Blocks like the service does it.
async fn receive(bus: &UsbBus, into: &Path, stop: &'static AtomicBool) -> Result<u64, BackupError> {
    let (bus, into) = (bus.clone(), into.to_owned());
    let work = tokio::task::spawn_blocking(move || {
        let seen = Mutex::new((0, 0.0));
        let progress = |bytes: u64, share: Option<f64>| {
            let mut seen = seen.lock().unwrap();
            assert!(bytes >= seen.0 && share.is_none_or(|share| share >= seen.1));
            *seen = (bytes, share.unwrap_or(seen.1));
        };
        let done = bus.back_up(UDID, &into, &progress, stop);
        tokio::runtime::Handle::current().block_on(done)?;
        Ok(seen.into_inner().unwrap().0)
    });
    within(20, work).await.unwrap()
}

fn lists(date: &str) -> Vec<(String, Vec<u8>)> {
    let xml = |inner: &str| format!("<plist version=\"1.0\"><dict>{inner}</dict></plist>").into();
    let status = format!(
        "<key>SnapshotState</key><string>finished</string><key>UUID</key><string>{date}</string>"
    );
    [
        ("Status.plist", xml(&status)),
        ("Manifest.plist", xml("<key>IsEncrypted</key><true/>")),
        ("Manifest.db", b"encrypted".to_vec()),
    ]
    .map(|(name, content)| (format!("{UDID}/{name}"), content))
    .into()
}

fn moved(from: &str, to: &str) -> Value {
    let mut items = Dictionary::new();
    items.insert(from.into(), to.into());
    let order = vec!["DLMessageMoveItems".into(), items.into(), 0u64.into()];
    Value::Array(order)
}

fn about(started: i64) -> About {
    About {
        device: "Test Phone".into(),
        os_version: "17.4".into(),
        started,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_backup_changes_and_moves_files_without_touching_the_first() {
    let (_dir, fake, bus) = phone();
    let drive = tempfile::tempdir().unwrap();
    let vault = Vault::choose(drive.path()).unwrap().0;
    let big = vec![5u8; 700_000];
    let mut files = lists("1");
    files.push((format!("{UDID}/aa/aa01"), big.clone()));
    files.push((format!("{UDID}/bb/bb01"), b"first".to_vec()));
    fake.shared.state().backup.files = files;
    let one = vault.begin(UDID, &GO).unwrap();
    assert!(receive(&bus, one.root(), &GO).await.unwrap() > 700_000);
    let first = vault.finish(&one, &about(1_000), &mut |_| {}, &GO).unwrap();
    assert!(first.encrypted && first.absent.is_none());

    let mut files = lists("2");
    files.push((format!("{UDID}/bb/bb01"), b"second".to_vec()));
    let path = |name: &str| format!("{UDID}/{name}");
    fake.shared.state().backup = Backup {
        orders: vec![
            moved(&path("aa/aa01"), &path("cc/aa01")),
            moved(&path("not/there"), &path("dd/x")),
        ],
        files,
        ..Backup::default()
    };
    let two = vault.begin(UDID, &GO).unwrap();
    receive(&bus, two.root(), &GO).await.unwrap();
    let second = vault.finish(&two, &about(5_000), &mut |_| {}, &GO).unwrap();
    let read = |id: &str, name: &str| {
        std::fs::read(vault.folder(UDID, id).unwrap().join(UDID).join(name)).ok()
    };
    assert_eq!(read(&first.id, "aa/aa01"), Some(big.clone()));
    assert_eq!(read(&first.id, "bb/bb01").unwrap(), b"first");
    assert_eq!(read(&second.id, "aa/aa01"), None);
    assert_eq!(read(&second.id, "cc/aa01"), Some(big));
    assert_eq!(read(&second.id, "bb/bb01").unwrap(), b"second");
    let info = read(&second.id, "Info.plist").unwrap();
    assert!(String::from_utf8(info).unwrap().contains("Test Phone"));
    let log = fake.shared.state().log.join("\n");
    assert!(log.contains("backup Backup\nbackup status 0\nbackup status -1"));
    for backup in [first, second] {
        let check = vault.check(UDID, &backup.id, &mut |_| {}, &GO).unwrap();
        assert!(check.changed.is_empty() && check.missing.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_ends_early_says_why() {
    let (_dir, fake, bus) = phone();
    let drive = tempfile::tempdir().unwrap();
    let vault = Vault::choose(drive.path()).unwrap().0;
    let mut files = lists("1");
    files.push((format!("{UDID}/aa/aa01"), vec![5u8; 200_000]));

    fake.shared.state().backup = Backup {
        files: files.clone(),
        cut: true,
        ..Backup::default()
    };
    let attempt = vault.begin(UDID, &GO).unwrap();
    let cut = receive(&bus, attempt.root(), &GO).await;
    assert!(matches!(cut, Err(BackupError::Gone)), "{cut:?}");

    fake.shared.state().backup = Backup {
        files: files.clone(),
        error: Some((105, "Insufficient free disk space")),
        ..Backup::default()
    };
    let refused = receive(&bus, attempt.root(), &GO).await.unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Insufficient free disk space (105)")
    );

    static STOP: AtomicBool = AtomicBool::new(false);
    fake.shared.state().backup = Backup {
        files,
        hang: true,
        ..Backup::default()
    };
    let later = tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        STOP.store(true, Ordering::Relaxed);
    });
    let stopped = receive(&bus, attempt.root(), &STOP).await;
    assert!(matches!(stopped, Err(BackupError::Stopped)), "{stopped:?}");
    later.await.unwrap();

    // The drive went away.
    std::fs::remove_dir_all(attempt.root()).unwrap();
    std::fs::write(attempt.root(), b"").unwrap();
    let gone = receive(&bus, attempt.root(), &GO).await;
    assert!(matches!(gone, Err(BackupError::Io(_))), "{gone:?}");
    assert!(vault.list().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_cannot_reach_beyond_the_folder_of_the_backup() {
    let (_dir, fake, bus) = phone();
    let drive = tempfile::tempdir().unwrap();
    let vault = Vault::choose(drive.path()).unwrap().0;
    std::fs::write(drive.path().join("own"), b"own").unwrap();
    let one = vault.begin(UDID, &GO).unwrap();
    fake.shared.state().backup.files = lists("1");
    receive(&bus, one.root(), &GO).await.unwrap();
    let first = vault.finish(&one, &about(1_000), &mut |_| {}, &GO).unwrap();

    // Moving something out of its folder could plant a link where the vault writes.
    let own = format!("{UDID}/Manifest.db");
    let removed = Value::Array(vec!["../../own".into()]);
    let orders = [
        moved("../../own", "../../moved"),
        moved(&own, "files.jsonl"),
        Value::Array(vec!["DLMessageRemoveItems".into(), removed, 0u64.into()]),
    ];
    let outside = drive.path().join("own").to_str().unwrap().to_owned();
    let mut plans: Vec<Backup> = orders
        .into_iter()
        .map(|order| Backup {
            orders: vec![order],
            files: lists("2"),
            ..Backup::default()
        })
        .collect();
    for path in ["../../own".to_owned(), outside, "backup.json.new".into()] {
        let mut files = lists("2");
        files.push((path, b"taken".to_vec()));
        plans.push(Backup {
            files,
            ..Backup::default()
        });
    }
    for plan in plans {
        fake.shared.state().backup = plan;
        let attempt = vault.begin(UDID, &GO).unwrap();
        // The device gets a refusal, or its backup ends.
        let _ = receive(&bus, attempt.root(), &GO).await;
        assert_eq!(std::fs::read_dir(attempt.root()).unwrap().count(), 1);
        assert_eq!(std::fs::read(drive.path().join("own")).unwrap(), b"own");
        assert!(!drive.path().join("moved").exists());
    }
    let check = vault.check(UDID, &first.id, &mut |_| {}, &GO).unwrap();
    assert!(check.changed.is_empty() && check.missing.is_empty());
}

/// Its path is an empty folder of the computer then.
#[tokio::test(flavor = "multi_thread")]
async fn a_drive_that_goes_away_is_not_replaced_by_the_folder_it_was_in() {
    let (_dir, fake, bus) = phone();
    let place = tempfile::tempdir().unwrap();
    let drive = place.path().join("drive");
    std::fs::create_dir(&drive).unwrap();
    let vault = Vault::choose(&drive).unwrap().0;
    let attempt = vault.begin(UDID, &GO).unwrap();
    let mut files = lists("1");
    files.push((format!("{UDID}/aa/aa01"), vec![5u8; 200_000]));
    fake.shared.state().backup = Backup {
        files,
        ..Backup::default()
    };
    std::fs::rename(&drive, place.path().join("unplugged")).unwrap();
    std::fs::create_dir(&drive).unwrap();
    assert!(receive(&bus, attempt.root(), &GO).await.is_err());
    assert_eq!(std::fs::read_dir(&drive).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_sends_one_backup_and_leaves_it_as_it_is() {
    let (_dir, fake, bus) = phone();
    let drive = tempfile::tempdir().unwrap();
    let vault = Vault::choose(drive.path()).unwrap().0;
    let mut files = lists("1");
    files.push((format!("{UDID}/aa/aa01"), vec![5u8; 200_000]));
    fake.shared.state().backup.files = files;
    let one = vault.begin(UDID, &GO).unwrap();
    receive(&bus, one.root(), &GO).await.unwrap();
    let backup = vault.finish(&one, &about(1_000), &mut |_| {}, &GO).unwrap();
    std::fs::write(drive.path().join("own"), b"own").unwrap();

    let send = |plan: Backup| {
        fake.shared.state().backup = plan;
        let copy = vault.stage(UDID, &backup.id, &GO).unwrap();
        let (bus, root) = (bus.clone(), copy.root().to_owned());
        let work = tokio::task::spawn_blocking(move || {
            let sent = bus.restore(UDID, &root, UDID, Some("secret"), &|_, _| {}, &GO);
            tokio::runtime::Handle::current().block_on(sent)
        });
        let vault = &vault;
        async move {
            let done = within(20, work).await.unwrap();
            vault.abandon(&copy).unwrap();
            done
        }
    };
    let path = |name: &str| format!("{UDID}/{name}");
    // The device can order changes, which only reach the copy.
    let removed = Value::Array(vec![path("aa").into()]);
    send(Backup {
        orders: vec![moved(&path("Manifest.db"), &path("moved"))],
        wanted: vec![
            path("aa/aa01"),
            path("moved"),
            path("nothing"),
            "../../own".into(),
        ],
        ..Backup::default()
    })
    .await
    .unwrap();
    {
        let mut state = fake.shared.state();
        let got = state.restored.take().unwrap();
        assert_eq!(got.source, UDID);
        let on = |name| got.options.get(name).and_then(Value::as_boolean);
        assert_eq!(on("RemoveItemsNotRestored"), Some(false));
        assert_eq!(on("RestoreSystemFiles"), Some(true));
        assert_eq!(on("RestorePreserveSettings"), Some(false));
        let password = got.options.get("Password").and_then(Value::as_string);
        assert_eq!(password, Some("secret"));
        let content: Vec<_> = got.files.into_iter().map(|(_, content)| content).collect();
        assert!(content[0] == Some(vec![5u8; 200_000]));
        assert_eq!(content[1..], [Some(b"encrypted".to_vec()), None, None]);
    }
    let refused = send(Backup {
        orders: vec![Value::Array(vec![
            "DLMessageRemoveItems".into(),
            removed,
            0u64.into(),
        ])],
        error: Some((211, "Find My must be off")),
        ..Backup::default()
    });
    let refused = refused.await.unwrap_err().to_string();
    assert!(refused.contains("Find My must be off (211)"), "{refused}");

    let check = vault.check(UDID, &backup.id, &mut |_| {}, &GO).unwrap();
    assert!(check.changed.is_empty() && check.missing.is_empty());
    let left = std::fs::read_dir(drive.path().join(UDID)).unwrap().count();
    assert_eq!(left, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_never_goes_over_wifi() {
    let (_dir, fake, bus) = start([Device::new(1, UDID, Link::Network).trusted()]);
    fake.set_pair_record_for(UDID, record("HOST").bytes);
    let from = tempfile::tempdir().unwrap();
    std::fs::create_dir(from.path().join(UDID)).unwrap();
    let refused = within(
        20,
        bus.restore(UDID, from.path(), UDID, None, &|_, _| {}, &GO),
    )
    .await;
    assert!(matches!(refused, Err(BackupError::Gone)), "{refused:?}");
    assert!(fake.shared.state().restored.is_none());
}
