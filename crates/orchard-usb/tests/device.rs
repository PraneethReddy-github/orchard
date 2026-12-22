//! Drives a trusted fake phone: facts, forgetting, and reading media over AFC.

mod fake;

use std::ops::ControlFlow;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use fake::{Device, Fake, Node, STEP, device_key_pem, pattern, record, start, within};
use idevice::afc::opcode::{AfcFopenMode, AfcOpcode};
use orchard_core::archive::{Archive, PRIVATE};
use orchard_core::copy::{CopyError, Job, OnConflict, Outcome, copy};
use orchard_core::device::{Battery, DeviceBus, Facts, Link, Reading, Report, Trust};
use orchard_core::source::{Meta, Source, SourceError};
use orchard_usb::{DeviceMedia, UsbBus};

const MIB: usize = 1024 * 1024;
const MTIME: i64 = 1_700_000_000_123_456_789;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A bus with trusted phones, each holding its own pair record.
fn phones(udids: &[&str]) -> (tempfile::TempDir, Fake, UsbBus) {
    let devices = udids
        .iter()
        .zip(1..)
        .map(|(udid, id)| Device::new(id, udid, Link::Usb).trusted());
    let (dir, fake, bus) = start(devices);
    for udid in udids {
        fake.set_pair_record_for(udid, record(&format!("HOST-{udid}")).bytes);
    }
    (dir, fake, bus)
}

async fn open(bus: &UsbBus, udid: &str) -> DeviceMedia {
    within(10, bus.open_media(udid))
        .await
        .expect("open a media session")
}

/// Runs blocking `Source` calls the way the application does, and passes the session back.
async fn on_thread<R: Send + 'static>(
    mut media: DeviceMedia,
    secs: u64,
    work: impl FnOnce(&mut DeviceMedia) -> R + Send + 'static,
) -> (DeviceMedia, R) {
    within(secs, async move {
        tokio::task::spawn_blocking(move || {
            let result = work(&mut media);
            (media, result)
        })
        .await
        .expect("a media call panicked")
    })
    .await
}

fn collect(media: &mut DeviceMedia, path: &str, offset: u64) -> Result<Vec<u8>, SourceError> {
    let mut bytes = Vec::new();
    media.read(path, offset, &mut |chunk| {
        bytes.extend_from_slice(chunk);
        ControlFlow::Continue(())
    })?;
    Ok(bytes)
}

fn write_opcodes() -> Vec<u64> {
    use AfcOpcode::*;
    [
        WriteFile,
        WritePart,
        Truncate,
        RemovePath,
        MakeDir,
        WriteFileAtom,
        Write,
        FileSetSize,
        RenamePath,
        FileLock,
        MakeLink,
        SetFileTime,
        RemovePathAndContents,
    ]
    .map(|op| op as u64)
    .to_vec()
}

/// Operations the device must never see from a read-only importer.
fn forbidden(ops: &[u64]) -> Vec<u64> {
    let denied = write_opcodes();
    ops.iter()
        .copied()
        .filter(|op| denied.contains(op))
        .collect()
}

fn assert_read_only(fake: &Fake) {
    let state = fake.shared.state();
    assert!(!state.afc.ops.is_empty(), "no AFC traffic was recorded");
    assert_eq!(
        forbidden(&state.afc.ops),
        Vec::<u64>::new(),
        "{:?}",
        state.afc.ops
    );
    let modes: Vec<_> = state.afc.opens.iter().map(|(_, mode)| *mode).collect();
    assert!(
        modes
            .iter()
            .all(|mode| *mode == AfcFopenMode::RdOnly as u64),
        "files must be opened read-only: {modes:?}"
    );
}

fn visible_files(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read archive folder") {
            let path = entry.expect("entry").path();
            if path
                .strip_prefix(base)
                .is_ok_and(|p| p.starts_with(PRIVATE))
            {
                continue;
            }
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                out.push(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

// ---------------------------------------------------------------------------
// probe()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trusted_probe_returns_every_fact_and_never_invents_zero() {
    let mut sparse = Device::new(2, "SPARSE", Link::Usb).trusted();
    sparse.root.remove("SerialNumber");
    sparse.battery = Some(fake::dict([("BatteryCurrentCapacity", 7u64.into())]));
    sparse.disk = Some(fake::dict([("TotalDiskCapacity", 64u64.into())]));
    sparse.diagnostics = Some(fake::dict([("DesignCapacity", 3000u64.into())]));
    let mut broken = Device::new(3, "BROKEN", Link::Usb).trusted();
    broken.battery = None;
    broken.disk = None;
    broken.diagnostics = None;
    let (_dir, fake, bus) = start([Device::new(1, "FULL", Link::Usb).trusted(), sparse, broken]);
    let records: Vec<_> = ["FULL", "SPARSE", "BROKEN"]
        .into_iter()
        .map(|udid| {
            let record = record(&format!("HOST-{udid}"));
            fake.set_pair_record_for(udid, record.bytes.clone());
            (udid, record)
        })
        .collect();

    let probe = |udid: &'static str| {
        let bus = bus.clone();
        async move { within(15, bus.probe(udid)).await.expect(udid) }
    };

    assert_eq!(
        probe("FULL").await,
        Report {
            trust: Trust::Trusted,
            facts: Some(Facts {
                name: "Test Phone".into(),
                product_type: "iPhone15,2".into(),
                os_version: "17.4".into(),
                serial: Reading::Known("SER-123".into()),
                battery: Battery {
                    percent: Reading::Known(83),
                    charging: Reading::Known(true),
                    health_percent: Reading::Known(90),
                    cycles: Reading::Known(412),
                },
                capacity_bytes: Reading::Known(128_000_000_000),
                free_bytes: Reading::Known(64_000_000_000),
            }),
        }
    );

    // The device answered but has no such key: unsupported, not zero.
    let sparse = probe("SPARSE").await.facts.expect("sparse facts");
    assert_eq!(sparse.serial, Reading::Unsupported);
    assert_eq!(sparse.battery.percent, Reading::Known(7));
    assert_eq!(sparse.battery.charging, Reading::Unsupported);
    assert_eq!(sparse.battery.health_percent, Reading::Unsupported);
    assert_eq!(sparse.battery.cycles, Reading::Unsupported);
    assert_eq!(sparse.capacity_bytes, Reading::Known(64));
    assert_eq!(sparse.free_bytes, Reading::Unsupported);

    // Refused services could not be read at all: unavailable, not zero.
    let broken = probe("BROKEN").await.facts.expect("broken facts");
    assert_eq!(broken.serial, Reading::Known("SER-123".into()));
    assert_eq!(
        broken.battery,
        Battery {
            percent: Reading::Unavailable,
            charging: Reading::Unavailable,
            health_percent: Reading::Unavailable,
            cycles: Reading::Unavailable,
        }
    );
    assert_eq!(broken.capacity_bytes, Reading::Unavailable);
    assert_eq!(broken.free_bytes, Reading::Unavailable);

    // The client proved itself with the host certificate of the right pair record.
    let presented = fake.shared.client_certs.lock().unwrap().clone();
    for (udid, record) in &records {
        assert!(
            presented.contains(&record.host_certificate),
            "{udid} never saw its host certificate"
        );
    }
    let log = fake.log();
    assert!(
        log.contains(&"diagnostics IORegistry FULL".to_owned()),
        "{log:?}"
    );
    assert!(
        log.contains(&"lockdown StartService BROKEN".to_owned()),
        "{log:?}"
    );
    assert!(
        !log.iter()
            .any(|e| e.contains("Pair ") || e.contains("Unpair")),
        "{log:?}"
    );
}

// ---------------------------------------------------------------------------
// forget() and request_trust()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forget_unpairs_the_device_and_deletes_only_its_own_record() {
    let (_dir, fake, bus) = phones(&["AAAA", "BBBB"]);

    within(15, bus.forget("AAAA")).await.expect("forget");

    assert_eq!(
        fake.shared.state().unpaired,
        [("AAAA".to_owned(), "HOST-AAAA".to_owned())]
    );
    assert_eq!(fake.deleted(), ["AAAA"]);
    assert!(!fake.has_pair_record("AAAA"));
    assert!(fake.has_pair_record("BBBB"));
    let log = fake.log();
    let at = |what: &str| log.iter().position(|e| e == what);
    assert!(
        at("lockdown Unpair AAAA") < at("DeletePairRecord"),
        "the device must hear about it first: {log:?}"
    );
    assert!(at("lockdown Unpair BBBB").is_none(), "{log:?}");

    // The other phone is untouched and the forgotten one has to be paired again.
    let other = within(15, bus.probe("BBBB")).await.expect("probe");
    assert_eq!(other.trust, Trust::Trusted);
    let forgotten = within(15, bus.probe("AAAA")).await.expect("probe");
    assert_eq!(
        forgotten,
        Report {
            trust: Trust::Untrusted,
            facts: None
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forget_always_removes_this_computers_record() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    // One phone refuses the session, one is not attached, one was never paired.
    fake.attach(Device::new(9, "STALE", Link::Usb));
    fake.set_pair_record_for("STALE", record("HOST-STALE").bytes);
    fake.set_pair_record_for("AWAY", record("HOST-AWAY").bytes);

    within(15, bus.forget("STALE")).await.expect("stale");
    within(15, bus.forget("AWAY")).await.expect("absent");
    assert_eq!(fake.deleted(), ["STALE", "AWAY"]);
    assert!(
        fake.shared.state().unpaired.is_empty(),
        "no phone was asked"
    );

    let deletes = |fake: &Fake| {
        fake.log()
            .iter()
            .filter(|e| *e == "DeletePairRecord")
            .count()
    };
    let before = deletes(&fake);
    within(15, bus.forget("NEVER")).await.expect("no record");
    assert_eq!(deletes(&fake), before, "nothing to delete means no request");
    assert!(fake.has_pair_record("AAAA"));
}

/// Waits until `done` holds. Background work has no handle to await.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < STEP, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forget_finishes_when_the_caller_goes_away() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    fake.shared.state().reply_delay = Duration::from_millis(300);

    tokio::select! {
        _ = bus.forget("AAAA") => panic!("forget returned before the device answered"),
        () = within(10, fake.shared.seen.notified()) => {}
    }
    // The future is gone now. The record must still be deleted.
    eventually("pair record deleted", || fake.deleted() == ["AAAA"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_trust_finishes_when_the_caller_goes_away() {
    let (_dir, fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);
    {
        let mut state = fake.shared.state();
        state.device_key_pem = device_key_pem();
        state.reply_delay = Duration::from_millis(300);
    }

    tokio::select! {
        _ = bus.request_trust("AAAA") => panic!("returned before the device answered"),
        () = within(20, fake.shared.seen.notified()) => {}
    }
    eventually("pair record saved", || {
        fake.saved().iter().any(|(udid, _)| udid == "AAAA")
    })
    .await;
}

// ---------------------------------------------------------------------------
// list() and stat()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn list_hides_dots_and_stat_maps_kinds_and_errors() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    fake.file("DCIM/100APPLE/IMG_0001.HEIC", pattern(1234, 1), MTIME);
    fake.node(
        "DCIM/100APPLE/alias",
        Node::Link {
            target: "/etc/passwd".into(),
        },
    );
    fake.node("DCIM/100APPLE/private", Node::Locked);
    let media = open(&bus, "AAAA").await;

    let (_media, _) = on_thread(media, 10, |media| {
        let mut names = media.list("DCIM/100APPLE").expect("list");
        names.sort();
        assert_eq!(names, ["IMG_0001.HEIC", "alias", "private"]);
        assert_eq!(media.list("").expect("root"), ["DCIM"]);
        assert!(matches!(media.list("nope"), Err(SourceError::NotFound)));

        assert_eq!(
            media.stat("DCIM/100APPLE/IMG_0001.HEIC").expect("file"),
            Meta {
                size: 1234,
                modified_ns: MTIME,
                is_dir: false
            }
        );
        let folder = media.stat("DCIM/100APPLE").expect("folder");
        assert!(folder.is_dir);

        // Following a link could leave the media area.
        assert!(matches!(
            media.stat("DCIM/100APPLE/alias"),
            Err(SourceError::Denied)
        ));
        assert!(matches!(
            media.stat("DCIM/100APPLE/private"),
            Err(SourceError::Denied)
        ));
        assert!(matches!(
            media.stat("DCIM/100APPLE/missing"),
            Err(SourceError::NotFound)
        ));
        assert!(matches!(
            collect(media, "DCIM/100APPLE/private", 0),
            Err(SourceError::Denied)
        ));
        assert!(matches!(
            collect(media, "DCIM/100APPLE/missing", 0),
            Err(SourceError::NotFound)
        ));
    })
    .await;
    assert_read_only(&fake);
}

// ---------------------------------------------------------------------------
// read()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_delivers_exact_bytes_for_every_boundary_size_and_offset() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    let sizes = [0, 1, MIB - 1, MIB, MIB + 1, 3 * MIB + MIB / 2];
    for (seed, size) in (1..).zip(sizes) {
        fake.file(&format!("DCIM/f{size}.bin"), pattern(size, seed), MTIME);
    }
    let media = open(&bus, "AAAA").await;

    let (_media, _) = on_thread(media, 20, move |media| {
        for (seed, size) in (1..).zip(sizes) {
            let want = pattern(size, seed);
            let path = format!("DCIM/f{size}.bin");
            assert!(
                collect(media, &path, 0).expect("read") == want,
                "size {size}"
            );
        }
        let big = pattern(sizes[5], 6);
        for offset in [1, 1_500_000, MIB, sizes[5] - 1, sizes[5]] {
            let path = format!("DCIM/f{}.bin", sizes[5]);
            let got = collect(media, &path, offset as u64).expect("read from offset");
            assert!(got == big[offset..], "offset {offset}");
        }
    })
    .await;
    let seeks = fake.shared.state().afc.seeks.clone();
    assert_eq!(
        seeks,
        [
            1,
            1_500_000,
            MIB as u64,
            3 * MIB as u64 + MIB as u64 / 2 - 1,
            3 * MIB as u64 + MIB as u64 / 2
        ]
    );
    assert_read_only(&fake);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sink_that_stops_early_leaves_the_session_usable_and_the_file_closed() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    let big = pattern(3 * MIB, 1);
    let small = pattern(5000, 2);
    fake.file("DCIM/big.bin", big.clone(), MTIME);
    fake.file("DCIM/small.bin", small.clone(), MTIME);
    let media = open(&bus, "AAAA").await;

    let (_media, _) = on_thread(media, 10, move |media| {
        let mut first = Vec::new();
        media
            .read("DCIM/big.bin", 0, &mut |chunk| {
                first.extend_from_slice(chunk);
                ControlFlow::Break(())
            })
            .expect("early stop is not an error");
        assert!(!first.is_empty() && first.len() < big.len());
        assert!(first == big[..first.len()]);
        assert!(collect(media, "DCIM/small.bin", 0).expect("next file") == small);
    })
    .await;
    let state = fake.shared.state();
    assert_eq!(state.afc.open_files(), 0, "a handle was left open");
    assert_eq!(state.afc.closed, 2);
    assert_eq!(state.afc.sessions, 1, "one session served both files");
    drop(state);
    assert_read_only(&fake);
}

// ---------------------------------------------------------------------------
// Cable pulled
// ---------------------------------------------------------------------------

const PULL_TEST: &str = "cable_pulled_mid_file_is_gone_quietly";

async fn pulled_cable() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    fake.file("DCIM/clip.mov", pattern(4 * MIB, 3), MTIME);

    // Once with half an answer on the wire, once with none.
    for (after, half) in [(MIB as u64 + MIB as u64 / 2, true), (0, false)] {
        fake.cut_afc(after, half);
        let media = open(&bus, "AAAA").await;
        let began = Instant::now();
        let (media, result) = on_thread(media, 10, |media| {
            let mut got = 0;
            let result = media.read("DCIM/clip.mov", 0, &mut |chunk| {
                got += chunk.len();
                ControlFlow::Continue(())
            });
            (result, got)
        })
        .await;
        let (result, got) = result;
        assert!(matches!(result, Err(SourceError::Gone)), "{result:?}");
        assert!(got < 4 * MIB, "the whole file arrived");
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "took {:?}",
            began.elapsed()
        );

        // The session is dead, and says so quickly instead of waiting.
        let (_media, again) = on_thread(media, 10, |media| media.stat("DCIM/clip.mov")).await;
        assert!(matches!(again, Err(SourceError::Gone)), "{again:?}");
    }
    assert_read_only(&fake);
}

/// The scenario runs in a child process so that anything written to standard output,
/// from any thread, can be seen. Test output capture would hide it.
#[test]
fn cable_pulled_mid_file_is_gone_quietly() {
    const CHILD: &str = "ORCHARD_TEST_PULLED_CABLE";
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(pulled_cable());
        return;
    }
    let mut child = Command::new(std::env::current_exe().expect("test binary"))
        .args([PULL_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the scenario");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the scenario did not finish");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let output = child.wait_with_output().expect("collect output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(status.success(), "scenario failed\n{stdout}\n{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");

    // Only the test harness itself may speak.
    let framing = [
        String::new(),
        "running 1 test".to_owned(),
        format!("test {PULL_TEST} ... ok"),
    ];
    for line in stdout.lines() {
        assert!(
            framing.iter().any(|f| f == line) || line.starts_with("test result: ok."),
            "unexpected standard output: {line:?}\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// End to end
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_video_resumes_and_arrives_whole() {
    const PATH: &str = "DCIM/100APPLE/VIDEO_0001.MOV";
    let (_dir, fake, bus) = phones(&["AAAA"]);
    let video = pattern(70 * MIB, 9);
    fake.file(PATH, video.clone(), MTIME);
    let target = tempfile::tempdir().expect("archive folder");
    let archive = Arc::new(Archive::create(target.path(), "e2e").expect("archive"));
    let stop = Arc::new(AtomicBool::new(false));

    let attempt = |media: DeviceMedia| {
        let (archive, stop) = (archive.clone(), stop.clone());
        on_thread(media, 60, move |media| {
            let meta = media.stat(PATH).expect("stat");
            let job = Job {
                device: "AAAA",
                path: PATH,
                meta,
                target: PATH,
                on_conflict: OnConflict::Skip,
            };
            copy(media, &archive, &job, &stop, &mut |_| {})
        })
    };

    // Unplugged at 40 MiB.
    fake.cut_afc(40 * MIB as u64, false);
    let (_dead, first) = attempt(open(&bus, "AAAA").await).await;
    assert!(
        matches!(first, Err(CopyError::Source(SourceError::Gone))),
        "{first:?}"
    );
    assert!(
        visible_files(target.path()).is_empty(),
        "half a file is visible"
    );
    assert!(
        fake.shared.state().afc.seeks.is_empty(),
        "the first run starts at zero"
    );

    // New session, same copy.
    let (_media, second) = attempt(open(&bus, "AAAA").await).await;
    let done = second.expect("second run");
    assert_eq!(done.outcome, Outcome::Imported);
    assert_eq!(done.path, PATH);

    let state = fake.shared.state();
    assert_eq!(state.afc.sessions, 2);
    let [offset] = state.afc.seeks[..] else {
        panic!("expected one seek, got {:?}", state.afc.seeks);
    };
    assert!(
        (32 * MIB as u64..=40 * MIB as u64).contains(&offset),
        "resumed at {offset}"
    );
    drop(state);

    let stored = std::fs::read(target.path().join(PATH)).expect("imported file");
    assert!(stored == video, "imported bytes differ");
    assert_eq!(visible_files(target.path()), [PATH]);
    assert_read_only(&fake);
}

// ---------------------------------------------------------------------------
// Nothing is ever written
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_phone_only_ever_receives_read_requests() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    fake.file("DCIM/a.bin", pattern(2 * MIB + 3, 4), MTIME);
    fake.node(
        "DCIM/link",
        Node::Link {
            target: "a.bin".into(),
        },
    );
    fake.node("DCIM/locked", Node::Locked);

    // A bit of everything: listing, stats, full and partial reads, errors, a cut cable.
    let media = open(&bus, "AAAA").await;
    let (_media, _) = on_thread(media, 20, |media| {
        let _ = media.list("DCIM");
        let _ = media.stat("DCIM/link");
        let _ = media.stat("DCIM/missing");
        let _ = collect(media, "DCIM/locked", 0);
        let _ = collect(media, "DCIM/a.bin", 0);
        let _ = collect(media, "DCIM/a.bin", MIB as u64);
        let _ = media.read("DCIM/a.bin", 0, &mut |_| ControlFlow::Break(()));
    })
    .await;
    within(10, bus.probe("AAAA")).await.expect("probe");
    fake.cut_afc(MIB as u64, false);
    let media = open(&bus, "AAAA").await;
    let (_media, cut) = on_thread(media, 10, |media| collect(media, "DCIM/a.bin", 0)).await;
    assert!(matches!(cut, Err(SourceError::Gone)), "{cut:?}");

    let ops = fake.afc_ops();
    for wanted in [
        AfcOpcode::ReadDir,
        AfcOpcode::GetFileInfo,
        AfcOpcode::FileOpen,
        AfcOpcode::FileSeek,
        AfcOpcode::Read,
        AfcOpcode::FileClose,
    ] {
        assert!(ops.contains(&(wanted as u64)), "{wanted:?} never recorded");
    }
    assert_read_only(&fake);

    // The check itself must be able to fail.
    assert_eq!(
        forbidden(&[AfcOpcode::Write as u64, AfcOpcode::Read as u64]),
        [0x10]
    );
    assert_eq!(forbidden(&[0x22]), [0x22]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seek_that_does_nothing_is_not_trusted() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    fake.file("DCIM/a.bin", pattern(5000, 4), MTIME);
    fake.shared.state().afc.ignore_seeks = true;
    on_thread(open(&bus, "AAAA").await, 20, |media| {
        let result = collect(media, "DCIM/a.bin", 1000);
        assert!(matches!(result, Err(SourceError::Failed(_))), "{result:?}");
        assert!(collect(media, "DCIM/a.bin", 0).is_ok());
    })
    .await;
}

// ---------------------------------------------------------------------------
// Documents of apps
// ---------------------------------------------------------------------------

const NOTES: &str = "org.example.notes";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_apps_that_share_their_documents_are_listed() {
    let (_dir, _fake, bus) = phones(&["AAAA"]);
    let apps = within(10, bus.apps("AAAA")).await.unwrap();
    let names: Vec<_> = apps.iter().map(|app| app.name.as_str()).collect();
    assert_eq!(names, ["notes", "org.example.unnamed", "Ärende"]);
    let refused = within(10, bus.open_app("AAAA", "org.example.no")).await;
    let refused = refused.err().expect("an app that shares nothing");
    assert!(matches!(refused, SourceError::Failed(_)), "{refused:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documents_are_written_and_nothing_is_replaced() {
    let (_dir, fake, bus) = phones(&["AAAA"]);
    fake.file("Documents/taken.txt", b"old".to_vec(), MTIME);
    fake.file("DCIM/IMG_1.JPG", b"photo".to_vec(), MTIME);
    let mut app = within(10, bus.open_app("AAAA", NOTES)).await.unwrap();
    let mut media = open(&bus, "AAAA").await;
    let big = pattern(2 * MIB + 5, 9);
    let work = move || {
        assert_eq!(app.list("").unwrap(), ["taken.txt"]);
        assert!(matches!(app.create("taken.txt"), Err(SourceError::Exists)));
        app.make_folder("new").unwrap();
        assert!(matches!(app.make_folder("new"), Err(SourceError::Exists)));
        app.create("new/part").unwrap();
        app.append(&big).unwrap();
        app.finish(MTIME).unwrap();
        let taken = app.rename("new/part", "taken.txt");
        assert!(matches!(taken, Err(SourceError::Exists)));
        app.rename("new/part", "new/big.bin").unwrap();
        let meta = app.stat("new/big.bin").unwrap();
        assert_eq!((meta.size, meta.modified_ns), (big.len() as u64, MTIME));

        // The device is full in the middle of a file, and the session goes on.
        app.create("huge").unwrap();
        app.append(&big).unwrap();
        assert!(matches!(app.append(&big), Err(SourceError::Full)));
        app.finish(0).unwrap();
        app.remove("huge").unwrap();

        // Neither the folder of the app itself nor a way out of it.
        for path in ["", "..", "../DCIM", "new/../../DCIM"] {
            assert!(app.remove(path).is_err(), "{path}");
            assert!(app.make_folder(path).is_err(), "{path}");
            assert!(app.create(path).is_err(), "{path}");
            assert!(app.rename("taken.txt", path).is_err(), "{path}");
        }
        // From another session of the device straight into this one.
        app.create("photo").unwrap();
        let mut written = Ok(());
        let read = media.read("DCIM/IMG_1.JPG", 0, &mut |bytes| {
            written = app.append(bytes);
            ControlFlow::Continue(())
        });
        read.unwrap();
        written.unwrap();
        app.finish(0).unwrap();
        assert_eq!(app.stat("photo").unwrap().size, 5);
        app.remove("photo").unwrap();
        app.remove("new").unwrap();
        assert_eq!(app.list("").unwrap(), ["taken.txt"]);
    };
    within(20, tokio::task::spawn_blocking(work)).await.unwrap();
    let state = fake.shared.state();
    assert_eq!(state.afc.open_files(), 0, "a handle was left open");
    assert!(state.afc.tree.contains_key("/DCIM/IMG_1.JPG"));
}
