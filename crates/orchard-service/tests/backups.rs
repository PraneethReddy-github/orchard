//! Makes, checks and removes backups of a simulated device.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_core::contents::fixture::write;
use orchard_core::device::{Battery, Facts, Reading, Trust};
use orchard_core::extract::Wanted;
use orchard_core::personal::{ATTACHMENTS, PersonalKind, fixture::files};
use orchard_core::protocol::{
    BackupItems, BackupStep, BackupWork, BackupsState, ErrorCode, ItemsOf,
};
use orchard_core::store::{BackupSettings, Settings, Store};
use orchard_service::backups::Backups;
use orchard_service::hub::{Hub, Timing};
use orchard_service::simulation::{Device, SimulatedBus};

const PHONE: &str = "00008110-000A1111";

struct Fixture {
    dir: tempfile::TempDir,
    bus: Arc<SimulatedBus>,
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    backups: Arc<Backups>,
}

fn known<T>(value: T) -> Reading<T> {
    Reading::Known(value)
}

/// What a device sends: two files that are listed, and its lists.
fn content(phone: &Path) {
    let ids = [
        format!("aa{}", "0".repeat(38)),
        format!("bb{}", "0".repeat(38)),
    ];
    for id in &ids {
        std::fs::create_dir_all(phone.join(&id[..2])).unwrap();
        std::fs::write(phone.join(&id[..2]).join(id), id).unwrap();
    }
    let list = "<plist version=\"1.0\"><dict><key>IsEncrypted</key><false/></dict></plist>";
    std::fs::write(phone.join("Manifest.plist"), list).unwrap();
    let db = rusqlite::Connection::open(phone.join("Manifest.db")).unwrap();
    db.execute_batch("CREATE TABLE Files (fileID TEXT, flags INTEGER)")
        .unwrap();
    for id in ids {
        db.execute("INSERT INTO Files VALUES (?1, 1)", [id])
            .unwrap();
    }
}

fn device(phone: &Path, chunk_delay_ms: u64, used: u64) -> Device {
    Device {
        udid: PHONE.into(),
        trust: Trust::Trusted,
        facts: Facts {
            name: "Test phone".into(),
            product_type: "iPhone17,1".into(),
            os_version: "26.1".into(),
            serial: Reading::Unsupported,
            battery: Battery {
                percent: Reading::Unsupported,
                charging: Reading::Unsupported,
                health_percent: Reading::Unsupported,
                cycles: Reading::Unsupported,
            },
            capacity_bytes: known(used),
            free_bytes: known(0),
        },
        answers: Vec::new(),
        delay_ms: 0,
        media: None,
        backup: Some(phone.to_owned()),
        apps: None,
        inspect: None,
        chunk_delay_ms,
    }
}

impl Fixture {
    async fn start(chunk_delay_ms: u64, used: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let phone = dir.path().join("phone");
        content(&phone);
        std::fs::create_dir(dir.path().join("drive")).unwrap();
        let bus = Arc::new(SimulatedBus::default());
        let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
        let hub = Hub::new(bus.clone(), store.clone(), Timing::default(), true).unwrap();
        let scratch = dir.path().join("scratch");
        let backups = Backups::new(hub.clone(), bus.clone(), store.clone(), scratch).unwrap();
        tokio::spawn(hub.clone().run());
        bus.attach(device(&phone, chunk_delay_ms, used));
        let fixture = Self {
            dir,
            bus,
            hub,
            store,
            backups,
        };
        fixture
            .until(|f| f.hub.snapshot().connected.iter().any(|d| d.facts.is_some()))
            .await;
        fixture
    }

    /// The service as it is after a new start, without what it remembers in memory.
    fn restart(&mut self) {
        let scratch = self.dir.path().join("scratch");
        let (bus, store) = (self.bus.clone(), self.store.clone());
        self.backups = Backups::new(self.hub.clone(), bus, store, scratch).unwrap();
    }

    fn drive(&self) -> String {
        self.dir.path().join("drive").to_string_lossy().into_owned()
    }

    fn state(&self) -> BackupsState {
        self.hub.snapshot().backups
    }

    async fn until(&self, wanted: impl Fn(&Self) -> bool) {
        for _ in 0..3000 {
            if wanted(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never happened, last was {:#?}", self.state());
    }

    /// Waits for the end of the task and tells its problem.
    async fn ended(&self, work: BackupWork) -> Option<String> {
        self.until(|f| f.state().task.is_none()).await;
        let end = self.state().ended.remove(PHONE).expect("a task ended");
        assert_eq!(end.work, work);
        end.problem
    }

    async fn make(&self) {
        self.backups.start(PHONE, true).unwrap();
        assert_eq!(self.ended(BackupWork::Make).await, None);
    }

    fn configure(&self, backups: BackupSettings) {
        let settings = Settings {
            backups,
            ..Settings::default()
        };
        self.hub.save_settings(&settings).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn backups_are_made_compared_checked_and_removed() {
    let f = Fixture::start(0, 1000).await;
    let refused = f.backups.start(PHONE, true).unwrap_err();
    assert_eq!(refused.code, ErrorCode::ArchiveUnavailable);
    f.backups.choose(&f.drive()).unwrap();
    f.make().await;
    // Something else on the phone.
    let changed = f
        .dir
        .path()
        .join("phone/aa")
        .join(format!("aa{}", "0".repeat(38)));
    std::fs::write(changed, "other").unwrap();
    f.make().await;
    let made = f.state().made;
    let [new, old] = made.as_slice() else {
        panic!("{made:#?}")
    };
    assert_eq!((new.absent, new.files), (Some(0), 5));
    let difference = f.backups.compare(PHONE, &old.id, &new.id).unwrap();
    assert_eq!((difference.changed, difference.same), (2, 3));

    f.backups.check(PHONE, &old.id).unwrap();
    assert_eq!(f.ended(BackupWork::Check).await, None);
    f.backups.remove(PHONE, &new.id).unwrap();
    let problem = f.ended(BackupWork::Remove).await.unwrap();
    assert!(problem.contains("newest good backup"), "{problem}");
    // A damaged one may go, and then the older one is the last good one.
    let file = Path::new(&f.drive()).join(PHONE).join(&new.id);
    let file = file.join(PHONE).join("Manifest.plist");
    std::fs::remove_file(file).unwrap();
    f.backups.check(PHONE, &new.id).unwrap();
    let problem = f.ended(BackupWork::Check).await;
    assert_eq!(problem.as_deref(), Some("One file is missing or damaged."));
    f.backups.remove(PHONE, &new.id).unwrap();
    assert_eq!(f.ended(BackupWork::Remove).await, None);
    assert_eq!(f.state().made.len(), 1);
    assert_eq!(f.state().made[0].checked.unwrap().damaged, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_is_stopped_or_cut_off_leaves_the_last_one() {
    let f = Fixture::start(300, 1000).await;
    f.backups.choose(&f.drive()).unwrap();
    f.make().await;
    let first = f.state().made;
    let phone = f.dir.path().join("phone");
    for id in ["aa", "bb"] {
        std::fs::write(
            phone.join(id).join(format!("{id}{}", "0".repeat(38))),
            "new",
        )
        .unwrap();
    }
    f.backups.start(PHONE, false).unwrap();
    assert_eq!(
        f.backups.start(PHONE, false).unwrap_err().code,
        ErrorCode::Busy
    );
    f.backups.stop();
    f.until(|f| f.state().task.is_none()).await;
    // Stopping is no problem to report.
    assert!(f.state().ended.is_empty());

    f.backups.start(PHONE, false).unwrap();
    f.until(|f| f.state().task.is_some_and(|t| t.bytes > 0))
        .await;
    f.bus.detach(PHONE);
    let problem = f.ended(BackupWork::Make).await.unwrap();
    assert!(problem.contains("no longer connected"), "{problem}");
    assert_eq!(f.state().made, first);
    let left = std::fs::read_dir(Path::new(&f.drive()).join(PHONE)).unwrap();
    assert_eq!(left.count(), 1, "nothing half made stays");
}

#[tokio::test(flavor = "multi_thread")]
async fn due_backups_begin_by_themselves_and_old_ones_go() {
    let mut f = Fixture::start(0, 1000).await;
    f.backups.choose(&f.drive()).unwrap();
    f.configure(BackupSettings {
        keep: Some(1),
        every_days: Some(1),
    });
    // Nobody asked for a first one.
    let run = tokio::spawn(f.backups.clone().run());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(f.state().made.is_empty() && f.state().ended.is_empty());
    run.abort();
    f.make().await;

    // As if it had been made long ago.
    let id = f.state().made[0].id.clone();
    let info = Path::new(&f.drive())
        .join(PHONE)
        .join(&id)
        .join("backup.json");
    let text = std::fs::read_to_string(&info).unwrap();
    let mut old: serde_json::Value = serde_json::from_str(&text).unwrap();
    old["started"] = 1_000.into();
    std::fs::write(&info, old.to_string()).unwrap();
    // It was just made here, and an attempt that ended in any way is not repeated at once.
    let run = tokio::spawn(f.backups.clone().run());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(f.state().made[0].id, id);
    run.abort();
    f.restart();
    let run = tokio::spawn(f.backups.clone().run());
    f.until(|f| f.state().made.first().is_some_and(|b| b.id != id))
        .await;
    assert_eq!(f.state().made.len(), 1, "the setting keeps one");
    run.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_folder_is_checked_before_anything_is_written() {
    let f = Fixture::start(0, u64::MAX / 4).await;
    let drive = f.dir.path().join("drive");
    std::fs::write(drive.join("letter.txt"), "mine").unwrap();
    f.backups.choose(&f.drive()).unwrap();
    let folder = f.state().folder.unwrap();
    assert!(folder.path.ends_with("/drive/Device backups"), "{folder:?}");
    // The same choice again finds the same folder.
    f.backups.choose(&f.drive()).unwrap();
    assert_eq!(f.state().folder.unwrap().path, folder.path);
    let asked = f.backups.start(PHONE, false).unwrap_err();
    assert_eq!(asked.code, ErrorCode::NeedsConfirmation);

    // Its drive is gone, and only the empty place is left.
    std::fs::rename(&folder.path, f.dir.path().join("away")).unwrap();
    std::fs::create_dir(&folder.path).unwrap();
    let refused = f.backups.start(PHONE, true).unwrap_err();
    assert!(refused.message.contains("drive"), "{}", refused.message);
    assert!(std::fs::read_dir(&folder.path).unwrap().next().is_none());

    let archive = f.dir.path().join("archive");
    std::fs::create_dir_all(archive.join(".orchard")).unwrap();
    // A link does not lead around the check.
    let linked = f.dir.path().join("linked");
    std::fs::create_dir(&linked).unwrap();
    std::os::unix::fs::symlink(&archive, linked.join("Device backups")).unwrap();
    assert!(f.backups.choose(&linked.to_string_lossy()).is_err());
    std::fs::create_dir(archive.join("2026")).unwrap();
    for inside in [
        archive.clone(),
        archive.join("2026"),
        f.dir.path().join("away").join("x"),
    ] {
        std::fs::create_dir_all(&inside).unwrap();
        assert!(f.backups.choose(&inside.to_string_lossy()).is_err());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_password_goes_to_the_device_and_nowhere_else() {
    let f = Fixture::start(0, 1000).await;
    let ask = || {
        let backups = f.backups.clone();
        tokio::task::spawn_blocking(move || backups.is_encrypted(PHONE))
    };
    let protect = |password: &str, on| {
        let (backups, password) = (f.backups.clone(), password.to_owned());
        tokio::task::spawn_blocking(move || backups.protect(PHONE, password, on))
    };
    assert!(!ask().await.unwrap().unwrap());
    assert!(protect("", true).await.unwrap().is_err());
    protect("secret", true).await.unwrap().unwrap();
    assert_eq!(f.ended(BackupWork::Protect).await, None);
    assert!(ask().await.unwrap().unwrap());
    let refused = protect("secret", true).await.unwrap().unwrap_err();
    assert_eq!(refused.code, ErrorCode::BadRequest);

    protect("wrong", false).await.unwrap().unwrap();
    let problem = f.ended(BackupWork::Unprotect).await.unwrap();
    assert!(problem.contains("password may be wrong"), "{problem}");
    protect("secret", false).await.unwrap().unwrap();
    assert_eq!(f.ended(BackupWork::Unprotect).await, None);

    let stored: Option<serde_json::Value> = f.store.lock().unwrap().value("app").unwrap();
    let seen = format!("{stored:?}{:?}", f.hub.snapshot());
    assert!(!seen.contains("secret") && !seen.contains("wrong\""));
    assert!(!f.dir.path().join("scratch").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_encrypted_backup_is_read_and_extracted_with_its_password_only() {
    let f = Fixture::start(0, 0).await;
    let phone = f.dir.path().join("phone");
    std::fs::remove_dir_all(&phone).unwrap();
    let mut files = files();
    let long = "x".repeat(300_000);
    let messages = files
        .iter_mut()
        .find(|(_, path, _)| path.ends_with("sms.db"));
    let messages = &mut messages.unwrap().2;
    *messages = with_long_messages(messages, &long);
    write(&phone, &files, Some("secret"));
    f.backups.choose(&f.drive()).unwrap();
    f.make().await;
    let id = f.state().made[0].id.clone();
    let open = |password| f.backups.open(PHONE, &id, password);
    let items = |of| f.backups.items(PHONE, &id, &of, 0, 100);
    let calls = Wanted::Personal {
        kind: PersonalKind::Calls,
    };
    let out = f.dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let out = out.to_string_lossy().into_owned();

    let chat = ItemsOf::Chat { chat: 1 };
    assert_eq!(open(None).unwrap_err().code, ErrorCode::NeedsPassword);
    let wrong = open(Some("Secret")).unwrap_err();
    assert_eq!(wrong.code, ErrorCode::WrongPassword);
    assert!(items(chat.clone()).is_err());
    let refused = f.backups.extract(PHONE, &id, calls.clone(), &out);
    assert_eq!(refused.unwrap_err().code, ErrorCode::NeedsPassword);

    let about = open(Some("secret")).unwrap();
    assert_eq!(about.kinds, PersonalKind::ALL);
    assert_eq!(about.apps, ["org.example.notes"]);
    assert_eq!(open(None).unwrap(), about, "it stays open");
    for kind in PersonalKind::ALL {
        let page = items(ItemsOf::Personal { kind }).unwrap();
        assert!(!page.more);
        assert!(!format!("{page:?}").contains("Ines"), "never in a log");
    }
    // Every page fits into one answer, whatever people write.
    let mut seen = 0;
    loop {
        let page = f.backups.items(PHONE, &id, &chat, seen, 100).unwrap();
        assert!(serde_json::to_string(&page).unwrap().len() < 800_000);
        let BackupItems::Messages(found) = page.items else {
            panic!("no messages");
        };
        seen += found.len();
        if !page.more {
            break;
        }
    }
    assert_eq!(seen, 32);

    f.backups.extract(PHONE, &id, calls.clone(), &out).unwrap();
    assert_eq!(f.ended(BackupWork::Extract).await, None);
    let folder = f.state().ended[PHONE].folder.clone().unwrap();
    assert!(folder.starts_with(&out));
    assert!(Path::new(&folder).join("Calls.csv").is_file());
    let whole = Wanted::Chat { chat: 1 };
    f.backups.extract(PHONE, &id, whole, &out).unwrap();
    assert_eq!(f.ended(BackupWork::Extract).await, None);
    let folder = f.state().ended[PHONE].folder.clone().unwrap();
    let text = std::fs::read_to_string(Path::new(&folder).join("+33600000001.csv"));
    assert!(text.unwrap().contains(&long), "extracted texts are whole");

    let made = f.state().folder.unwrap().path;
    f.backups.extract(PHONE, &id, calls.clone(), &made).unwrap();
    let problem = f.ended(BackupWork::Extract).await.unwrap();
    assert!(problem.contains("belongs to the backups"), "{problem}");

    let picture = ItemsOf::Folder {
        domain: ATTACHMENTS.into(),
        path: "Library/SMS/Attachments/aa".into(),
    };
    let BackupItems::Files(found) = items(picture).unwrap().items else {
        panic!("no files");
    };
    assert_eq!((found[0].name.as_str(), found[0].size), ("pier.jpg", 7));
    // Reading changes nothing.
    f.backups.check(PHONE, &id).unwrap();
    assert_eq!(f.ended(BackupWork::Check).await, None);
    f.backups.close();
    assert_eq!(open(None).unwrap_err().code, ErrorCode::NeedsPassword);
}

fn with_long_messages(database: &[u8], long: &str) -> Vec<u8> {
    let at = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(at.path(), database).unwrap();
    let db = rusqlite::Connection::open(at.path()).unwrap();
    db.pragma_update(None, "journal_mode", "delete").unwrap();
    for number in 100..130 {
        let row = (number, long);
        db.execute(
            "INSERT INTO message (ROWID, text, handle_id, date, is_from_me) VALUES (?1, ?2, 1, 1, 0)",
            row,
        )
        .unwrap();
        db.execute("INSERT INTO chat_message_join VALUES (1, ?1)", [number])
            .unwrap();
    }
    drop(db);
    std::fs::read(at.path()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_needs_a_fresh_plan_and_the_name_of_the_device() {
    let f = Fixture::start(0, 10_000_000).await;
    let phone = f.dir.path().join("phone");
    let restored = f.dir.path().join("phone.restored");
    std::fs::remove_dir_all(&phone).unwrap();
    write(&phone, &files(), Some("secret"));
    f.backups.choose(&f.drive()).unwrap();
    f.make().await;
    let id = f.state().made[0].id.clone();
    let plan = |password: Option<&str>| {
        let password = password.map(str::to_owned);
        f.backups.plan_restore(PHONE, PHONE, &id, password)
    };
    assert_eq!(plan(None).unwrap_err().code, ErrorCode::NeedsPassword);
    assert_eq!(plan(Some("x")).unwrap_err().code, ErrorCode::WrongPassword);

    let token = plan(Some("secret")).unwrap().token.unwrap();
    let refused = |token: &str, name: &str| {
        let refused = f.backups.restore(token, name).unwrap_err();
        assert_eq!(refused.code, ErrorCode::NeedsConfirmation);
    };
    refused("", "Test phone");
    // Every attempt uses up the plan, right or wrong.
    refused(&token, "Test phone");
    let token = plan(Some("secret")).unwrap().token.unwrap();
    refused(&token, "test phone 2");
    refused(&token, "Test phone");

    // What was looked at in one folder is not taken from another.
    let token = plan(Some("secret")).unwrap().token.unwrap();
    f.backups.choose(&f.state().folder.unwrap().path).unwrap();
    refused(&token, "Test phone");

    // What the service begins by itself is never a restore, also with a plan at hand.
    let old = f.state().made[0].started - 3 * 24 * 60 * 60 * 1000;
    let info = Path::new(&f.state().folder.unwrap().path)
        .join(PHONE)
        .join(&id);
    let info = info.join("backup.json");
    let text = std::fs::read_to_string(&info).unwrap();
    let began = format!("\"started\": {}", f.state().made[0].started);
    assert!(text.contains(&began));
    std::fs::write(&info, text.replace(&began, &format!("\"started\": {old}"))).unwrap();
    f.configure(BackupSettings {
        keep: None,
        every_days: Some(1),
    });
    let mut again = Fixture { ..f };
    let folder = again.state().folder.unwrap().path;
    again.restart();
    again.backups.choose(&folder).unwrap();
    let secret = || Some("secret".to_owned());
    let waiting = again.backups.plan_restore(PHONE, PHONE, &id, secret());
    let waiting = waiting.unwrap().token.unwrap();
    let run = tokio::spawn(again.backups.clone().run());
    again
        .until(|f| f.state().made.len() == 2 && f.state().task.is_none())
        .await;
    run.abort();
    let f = again;
    assert!(!restored.exists());

    // It still waits for a person.
    f.backups.restore(&waiting, "Test phone").unwrap();
    assert_eq!(f.ended(BackupWork::Restore).await, None);
    assert!(restored.join("Manifest.db").is_file());
    std::fs::remove_dir_all(&restored).unwrap();

    // Damage and a list that was cut short are found before the device gets anything.
    let folder = Path::new(&f.state().folder.unwrap().path)
        .join(PHONE)
        .join(&id);
    let list = std::fs::read_to_string(folder.join("files.jsonl")).unwrap();
    let last = list.trim_end().lines().last().unwrap();
    let content = list.lines().find(|line| line.contains("/")).unwrap();
    let content = content.split('"').find(|part| part.contains('/')).unwrap();
    let content = folder.join(PHONE).join(content);
    let whole = std::fs::read(&content).unwrap();
    for (list, content_now) in [
        (
            list.replace(last, "").trim_end().to_owned() + "\n",
            whole.clone(),
        ),
        (list.clone(), vec![b'x'; whole.len()]),
    ] {
        std::fs::write(folder.join("files.jsonl"), list).unwrap();
        // It shares its file with the other backup.
        std::fs::remove_file(&content).unwrap();
        std::fs::write(&content, content_now).unwrap();
        let plan = f.backups.plan_restore(PHONE, PHONE, &id, secret());
        let token = plan.unwrap().token.unwrap();
        f.backups.restore(&token, "Test phone").unwrap();
        let problem = f.ended(BackupWork::Restore).await.unwrap();
        assert!(problem.contains("nothing was sent"), "{problem}");
        assert!(!restored.exists());
    }
    let left = std::fs::read_dir(folder.parent().unwrap()).unwrap().count();
    assert_eq!(left, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_is_never_cut_once_the_device_gets_data() {
    let f = Fixture::start(60, 10_000_000).await;
    let phone = f.dir.path().join("phone");
    std::fs::remove_dir_all(&phone).unwrap();
    write(&phone, &files(), None);
    f.backups.choose(&f.drive()).unwrap();
    f.make().await;
    let id = f.state().made[0].id.clone();
    let restore = || {
        let plan = f.backups.plan_restore(PHONE, PHONE, &id, None).unwrap();
        f.backups
            .restore(&plan.token.unwrap(), "Test phone")
            .unwrap();
    };
    restore();
    f.until(|f| {
        f.state()
            .task
            .is_some_and(|t| t.step == BackupStep::Sending)
    })
    .await;
    assert_eq!(f.backups.stop_asked().unwrap_err().code, ErrorCode::Busy);
    // The end of the service waits for it.
    f.backups.stop_and_wait().await;
    assert_eq!(f.ended(BackupWork::Restore).await, None);
    assert!(f.dir.path().join("phone.restored/Manifest.db").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_backup_is_still_known_after_a_new_start() {
    let mut f = Fixture::start(0, 1000).await;
    f.backups.choose(&f.drive()).unwrap();
    f.make().await;
    std::fs::write(f.dir.path().join("phone/Manifest.db"), "broken").unwrap();
    f.backups.start(PHONE, true).unwrap();
    let problem = f.ended(BackupWork::Make).await;
    assert!(problem.is_some());
    f.restart();
    let end = f.state().ended.remove(PHONE).unwrap();
    assert_eq!(end.problem, problem);
    f.backups.forget(PHONE);
    f.restart();
    assert!(f.state().ended.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_the_end_of_the_service_cut_is_no_secret() {
    let mut f = Fixture::start(200, 1000).await;
    f.backups.choose(&f.drive()).unwrap();
    // A person who stops one knows about it.
    f.backups.start(PHONE, true).unwrap();
    assert!(f.backups.stop());
    f.until(|f| f.state().task.is_none()).await;
    f.restart();
    assert!(f.state().ended.is_empty());
    f.backups.choose(&f.drive()).unwrap();
    f.backups.start(PHONE, true).unwrap();
    f.backups.stop_and_wait().await;
    f.until(|f| f.state().task.is_none()).await;
    f.restart();
    let end = f.state().ended.remove(PHONE).unwrap();
    assert!(end.problem.unwrap().contains("Orchard ended"));
}
