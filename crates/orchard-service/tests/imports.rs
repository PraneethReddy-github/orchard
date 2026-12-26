//! Imports real files from simulated devices through the service socket.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_clipboard::{ClipboardError, Reason};
use orchard_core::catalog::{Filter, Place};
use orchard_core::copy::OnConflict;
use orchard_core::device::{Battery, Facts, Reading, Trust};
use orchard_core::protocol::{
    ErrorCode, ExportFrom, ExportItem, ExportState, ExportWhat, Exported, FolderState, PictureSize,
    Reply, Request, Snapshot, Started, What,
};
use orchard_core::rules::{Action, Rule, Run, RunState, Trigger};
use orchard_core::store::{ArchiveRecord, JobState, JobSummary, Selection, Store, WaitFor};
use orchard_service::applock::AppLock;
use orchard_service::backups::Backups;
use orchard_service::client::{Client, ClientError, Updates};
use orchard_service::exchange::Exchange;
use orchard_service::explorer::{Explorer, Tools};
use orchard_service::exporter::Exporter;
use orchard_service::extend::Extend;
use orchard_service::gallery::Gallery;
use orchard_service::hub::{Hub, Timing};
use orchard_service::importer::Importer;
use orchard_service::inspector::Inspector;
use orchard_service::keeper::Keeper;
use orchard_service::mirror::Mirror;
use orchard_service::pasteboard::Pasteboard;
use orchard_service::rules::Rules;
use orchard_service::server::{self, App, InstanceLock};
use orchard_service::simulation::{Device, SimulatedBus};
use orchard_service::space::Drives;
use tokio::task::JoinSet;

const PHONE: &str = "0000-PHONE";

struct Service {
    bus: Arc<SimulatedBus>,
    socket: PathBuf,
    /// Dropping it stops everything at once, like a crash.
    _tasks: JoinSet<()>,
    _lock: InstanceLock,
}

impl Service {
    fn start(dir: &Path, bus: Arc<SimulatedBus>) -> Self {
        let pause = Duration::from_millis(20);
        let timing = Timing {
            steady: pause,
            attention: pause,
            prompt: pause,
            prompt_limit: pause,
        };
        let store = Store::open(&dir.join("orchard.db")).unwrap();
        let store = Arc::new(Mutex::new(store));
        let hub = Hub::new(bus.clone(), store.clone(), timing, true).unwrap();
        let importer =
            Importer::new(hub.clone(), bus.clone(), store.clone(), dir.join("scratch")).unwrap();
        let gallery = Gallery::new(
            store.clone(),
            importer.clone(),
            dir.join("pictures"),
            dir.join("scratch"),
        );
        let no_display = || Err(ClipboardError::Unavailable(Reason::NoDisplay));
        let file = dir.join("clips.db");
        let pasteboard =
            Pasteboard::new(hub.clone(), store.clone(), file, Box::new(no_display)).unwrap();
        let keeper = Keeper::new(hub.clone(), store.clone()).unwrap();
        let exporter = Exporter::new(hub.clone(), store.clone());
        let explorer = Explorer::new(
            hub.clone(),
            bus.clone(),
            store.clone(),
            gallery.clone(),
            Tools::new(dir.join("opened"), dir.join("mounts")),
        );
        let drives = Drives::new(hub.clone(), store.clone());
        let received = dir.join("received");
        let exchange = Exchange::new(
            hub.clone(),
            store.clone(),
            pasteboard.clone(),
            received,
            dir.join("outgoing"),
        )
        .unwrap();
        let backups = Backups::new(
            hub.clone(),
            bus.clone(),
            store.clone(),
            dir.join("backup-scratch"),
        )
        .unwrap();
        let rules = Rules::new(
            hub.clone(),
            store.clone(),
            importer.clone(),
            keeper.clone(),
            gallery.clone(),
            exporter.clone(),
            backups.clone(),
            pause,
        )
        .unwrap();
        let extend = Extend::new(
            hub.clone(),
            store.clone(),
            rules.clone(),
            dir.join("extend"),
        )
        .unwrap();
        tokio::spawn(extend.clone().run());
        let app = App {
            extend,
            rules: rules.clone(),
            drives: drives.clone(),
            hub: hub.clone(),
            importer: importer.clone(),
            gallery,
            pasteboard,
            keeper,
            backups,
            exporter,
            explorer,
            exchange,
            mirror: Mirror::new(
                hub.clone(),
                store.clone(),
                dir.join("mirror"),
                "no-such-receiver".into(),
                "/nonexistent".into(),
            )
            .unwrap(),
            retry_wireless: Arc::default(),
            lock: AppLock::new(store.clone()),
            inspector: Inspector::new(hub.clone(), bus.clone()),
            autostart: dir.join("autostart"),
            units: dir.join("units"),
            shared: dir.join("share"),
        };
        let lock = InstanceLock::acquire(&dir.join("lock")).unwrap().unwrap();
        let socket = dir.join("sock");
        let listener = server::bind(&socket, &lock).unwrap();
        let owner = dir.metadata().unwrap().uid();
        let mut tasks = JoinSet::new();
        tasks.spawn(server::serve(listener, app, owner));
        tasks.spawn(drives.run());
        tasks.spawn(rules.run());
        tasks.spawn(hub.run());
        tasks.spawn(importer.run());
        Self {
            bus,
            socket,
            _tasks: tasks,
            _lock: lock,
        }
    }

    async fn call(&self, request: Request) -> Result<Reply, ClientError> {
        let mut client = Client::connect(&self.socket).await?;
        client.call(request).await
    }

    async fn updates(&self) -> Updates {
        let client = Client::connect(&self.socket).await.unwrap();
        client.subscribe().await.unwrap()
    }

    async fn add_archive(&self, path: &Path) -> ArchiveRecord {
        let path = path.to_str().unwrap().to_owned();
        match self.call(Request::AddArchive { path }).await.unwrap() {
            Reply::Archive(archive) => archive,
            other => panic!("wrong reply: {other:?}"),
        }
    }

    async fn import(&self, archive: &ArchiveRecord) -> Option<i64> {
        let request = Request::StartImport {
            udid: PHONE.into(),
            archive: archive.id.clone(),
            selection: Selection::New,
            on_conflict: OnConflict::KeepBoth,
        };
        match self.call(request).await.unwrap() {
            Reply::Import(Started::Queued { job }) => Some(job),
            Reply::Import(_) => None,
            other => panic!("wrong reply: {other:?}"),
        }
    }
}

struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    /// Two parts of one Live Photo and a video of 4 MiB.
    fn new() -> Self {
        let files = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(files.phone().join("DCIM/100APPLE")).unwrap();
        std::fs::create_dir_all(files.archive()).unwrap();
        files.write("IMG_0001.HEIC", 1000);
        files.write("IMG_0001.MOV", 2000);
        files.write("IMG_0002.MOV", 4 * 1024 * 1024);
        files
    }

    fn phone(&self) -> PathBuf {
        self.dir.path().join("phone")
    }

    fn archive(&self) -> PathBuf {
        self.dir.path().join("archive")
    }

    fn write(&self, name: &str, size: usize) {
        let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(self.phone().join("DCIM/100APPLE").join(name), content).unwrap();
    }

    fn device(&self, chunk_delay_ms: u64) -> Device {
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
                capacity_bytes: Reading::Unsupported,
                free_bytes: Reading::Unsupported,
            },
            answers: vec![Trust::Trusted],
            backup: None,
            delay_ms: 0,
            media: Some(self.phone()),
            apps: None,
            inspect: None,
            chunk_delay_ms,
        }
    }

    fn assert_arrived(&self) {
        let target = self.archive().join("Test phone HONE/DCIM/100APPLE");
        let mut seen = 0;
        for entry in std::fs::read_dir(self.phone().join("DCIM/100APPLE")).unwrap() {
            let entry = entry.unwrap();
            let copy = std::fs::read(target.join(entry.file_name())).unwrap();
            assert!(copy == std::fs::read(entry.path()).unwrap(), "{entry:?}");
            seen += 1;
        }
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), seen);
    }
}

async fn until(updates: &mut Updates, wanted: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let mut last = None;
    let found = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let snapshot = updates.next().await.unwrap();
            if wanted(&snapshot) {
                return snapshot;
            }
            last = Some(snapshot.imports);
        }
    });
    match found.await {
        Ok(snapshot) => snapshot,
        Err(_) => panic!("the expected state never arrived, last was {last:#?}"),
    }
}

/// After a drive came back. The service looks for it as well and may have been quicker.
async fn go_on(service: &Service, id: i64) {
    match service.call(Request::ResumeImport { job: id }).await {
        Err(ClientError::Refused(f)) if f.code == ErrorCode::UnknownImport => {}
        other => _ = other.unwrap(),
    }
}

fn job(snapshot: &Snapshot, id: i64) -> &JobSummary {
    snapshot.imports.jobs.iter().find(|j| j.id == id).unwrap()
}

/// `None` as well while the snapshot is older than the job.
fn state(snapshot: &Snapshot, id: i64) -> Option<JobState> {
    let job = snapshot.imports.jobs.iter().find(|j| j.id == id)?;
    Some(job.state)
}

fn waits_for(snapshot: &Snapshot, id: i64) -> Option<WaitFor> {
    let job = snapshot.imports.jobs.iter().find(|j| j.id == id)?;
    job.waiting_for
}

fn new_files(snapshot: &Snapshot) -> Option<u64> {
    let media = snapshot.imports.media.get(PHONE)?;
    Some(media.library.as_ref()?.new_files)
}

async fn ready(files: &Files, chunk_delay_ms: u64) -> (Service, Updates, ArchiveRecord) {
    let service = Service::start(files.dir.path(), Arc::default());
    let mut updates = service.updates().await;
    service.bus.attach(files.device(chunk_delay_ms));
    until(&mut updates, |s| new_files(s) == Some(3)).await;
    let archive = service.add_archive(&files.archive()).await;
    (service, updates, archive)
}

/// Waits until part of the video, but not all of it, was copied.
async fn half_way(updates: &mut Updates) {
    until(updates, |s| {
        s.imports
            .active
            .iter()
            .any(|a| a.path.ends_with("IMG_0002.MOV") && a.copied > 0 && a.copied < a.size)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn everything_new_arrives_once() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let id = service.import(&archive).await.unwrap();
    let done = until(&mut updates, |s| {
        state(s, id) == Some(JobState::Done) && new_files(s) == Some(0)
    })
    .await;
    assert_eq!((job(&done, id).imported, job(&done, id).failed), (3, 0));
    files.assert_arrived();
    assert_eq!(service.import(&archive).await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pulled_cable_resumes_by_itself() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    let id = service.import(&archive).await.unwrap();
    half_way(&mut updates).await;
    service.bus.detach(PHONE);
    until(&mut updates, |s| waits_for(s, id) == Some(WaitFor::Device)).await;
    service.bus.attach(files.device(0));
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_service_finishes_the_import() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    let id = service.import(&archive).await.unwrap();
    half_way(&mut updates).await;
    service.bus.detach(PHONE);
    drop(service);
    // The old copy may still be inside one read when the new service starts.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let service = Service::start(files.dir.path(), Arc::default());
    let mut updates = service.updates().await;
    service.bus.attach(files.device(0));
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_import_stays_paused_until_it_is_resumed() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    let id = service.import(&archive).await.unwrap();
    half_way(&mut updates).await;
    service
        .call(Request::PauseImport { job: id })
        .await
        .unwrap();
    let paused = until(&mut updates, |s| state(s, id) == Some(JobState::Paused)).await;
    assert!(
        paused.imports.active[0].copied > 0,
        "progress stays visible"
    );
    service.bus.detach(PHONE);
    service.bus.attach(files.device(0));
    let after = until(&mut updates, |s| {
        new_files(s).is_some() && s.connected.len() == 1
    })
    .await;
    assert_eq!(job(&after, id).state, JobState::Paused);
    service
        .call(Request::ResumeImport { job: id })
        .await
        .unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_import_ends_and_keeps_what_arrived() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    let id = service.import(&archive).await.unwrap();
    half_way(&mut updates).await;
    service
        .call(Request::CancelImport { job: id })
        .await
        .unwrap();
    let ended = until(&mut updates, |s| s.imports.active.is_empty()).await;
    assert_eq!(job(&ended, id).state, JobState::Cancelled);
    let again = service.call(Request::ResumeImport { job: id }).await;
    assert!(matches!(
        again,
        Err(ClientError::Refused(f)) if f.code == ErrorCode::UnknownImport
    ));
    // What is missing can simply be imported again.
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_or_different_drive_is_waited_for() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let away = files.dir.path().join("away");
    std::fs::rename(files.archive(), &away).unwrap();
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| waits_for(s, id) == Some(WaitFor::Drive)).await;
    // An empty mount point must never be filled.
    std::fs::create_dir(files.archive()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(std::fs::read_dir(files.archive()).unwrap().count(), 0);
    std::fs::remove_dir(files.archive()).unwrap();
    std::fs::rename(&away, files.archive()).unwrap();
    go_on(&service, id).await;
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vanished_file_fails_alone_and_can_be_imported_later() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let bad = files.phone().join("DCIM/100APPLE/IMG_0001.HEIC");
    let content = std::fs::read(&bad).unwrap();
    std::fs::remove_file(&bad).unwrap();
    let id = service.import(&archive).await.unwrap();
    let ended = until(&mut updates, |s| state(s, id) == Some(JobState::Incomplete)).await;
    assert_eq!((job(&ended, id).imported, job(&ended, id).failed), (2, 1));
    let Reply::Failures(failed) = service.call(Request::Failures { job: id }).await.unwrap() else {
        panic!("wrong reply");
    };
    assert!(failed[0].path.ends_with("IMG_0001.HEIC") && !failed[0].reason.is_empty());
    std::fs::write(&bad, content).unwrap();
    service
        .call(Request::Scan { udid: PHONE.into() })
        .await
        .unwrap();
    until(&mut updates, |s| new_files(s) == Some(1)).await;
    assert!(service.import(&archive).await.is_some());
    until(&mut updates, |s| new_files(s) == Some(0)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_can_import_by_itself_when_it_connects() {
    let files = Files::new();
    let (service, mut updates, _) = ready(&files, 0).await;
    let request = |udid: &str| Request::ImportOnConnect {
        udid: udid.into(),
        on: true,
    };
    assert!(service.call(request("nobody")).await.is_err());
    service.call(request(PHONE)).await.unwrap();
    let on = until(&mut updates, |s| s.remembered[0].import_on_connect).await;
    assert!(
        on.imports.jobs.is_empty(),
        "nothing starts before it connects again"
    );
    service.bus.detach(PHONE);
    until(&mut updates, |s| s.connected.is_empty()).await;
    service.bus.attach(files.device(0));
    until(&mut updates, |s| new_files(s) == Some(0)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_photos_library_only_adds_counts_and_leaves_no_copy() {
    let files = Files::new();
    let folder = files.phone().join("PhotoData");
    std::fs::create_dir_all(&folder).unwrap();
    let db = rusqlite::Connection::open(folder.join("Photos.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE ZASSET (Z_PK INTEGER, ZDIRECTORY TEXT, ZFILENAME TEXT, ZHIDDEN INTEGER);
         INSERT INTO ZASSET VALUES (1, 'DCIM/100APPLE', 'IMG_0001.HEIC', 1);
         INSERT INTO ZASSET VALUES (2, 'DCIM/100APPLE', 'IMG_0077.HEIC', 0);",
    )
    .unwrap();
    drop(db);
    let (_service, mut updates, _) = ready(&files, 0).await;
    let seen = until(&mut updates, |s| {
        s.imports.media[PHONE]
            .library
            .as_ref()
            .is_some_and(|l| l.hints.is_some())
    })
    .await;
    let library = seen.imports.media[PHONE].library.clone().unwrap();
    let hints = library.hints.unwrap();
    assert_eq!((hints.possibly_missing, hints.library_says_hidden), (1, 1));
    assert_eq!(library.files, 3, "hints never change what was found");
    let scratch = files.dir.path().join("scratch");
    assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_make_no_sense_are_refused() {
    let files = Files::new();
    let (service, _updates, _) = ready(&files, 0).await;
    let code = |result: Result<Reply, ClientError>| match result {
        Err(ClientError::Refused(failure)) => failure.code,
        other => panic!("accepted: {other:?}"),
    };
    let path = "relative/folder".to_owned();
    let relative = service.call(Request::AddArchive { path }).await;
    assert_eq!(code(relative), ErrorCode::ArchiveUnavailable);
    let path = "/does/not/exist".to_owned();
    let missing = service.call(Request::AddArchive { path }).await;
    assert_eq!(code(missing), ErrorCode::ArchiveUnavailable);
    let unknown = service.call(Request::PauseImport { job: 99 }).await;
    assert_eq!(code(unknown), ErrorCode::UnknownImport);
    let udid = "nobody".to_owned();
    let nobody = service.call(Request::Scan { udid }).await;
    assert_eq!(code(nobody), ErrorCode::UnknownDevice);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_goes_on_while_an_older_one_misses_its_drive() {
    let files = Files::new();
    let (service, mut updates, first) = ready(&files, 0).await;
    let away = files.dir.path().join("away");
    std::fs::rename(files.archive(), &away).unwrap();
    let stuck = service.import(&first).await.unwrap();
    until(&mut updates, |s| {
        waits_for(s, stuck) == Some(WaitFor::Drive)
    })
    .await;
    let other = files.dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let second = service.add_archive(&other).await;
    let id = service.import(&second).await.unwrap();
    let done = until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    assert_eq!(state(&done, stuck), Some(JobState::Waiting));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_answer_to_an_import_says_why_nothing_was_queued() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let start = |udid: &str| Request::StartImport {
        udid: udid.into(),
        archive: archive.id.clone(),
        selection: Selection::New,
        on_conflict: OnConflict::KeepBoth,
    };
    let unknown = service.call(start("nobody")).await;
    assert!(matches!(
        unknown,
        Err(ClientError::Refused(f)) if f.code == ErrorCode::NotScanned
    ));
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| {
        state(s, id) == Some(JobState::Done) && new_files(s) == Some(0)
    })
    .await;
    let again = service.call(start(PHONE)).await.unwrap();
    assert_eq!(again, Reply::Import(Started::NothingNew));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_import_frees_the_space_of_its_unfinished_file() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 20).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| {
        s.imports
            .active
            .iter()
            .any(|a| a.size > 1_000_000 && a.copied > 0)
    })
    .await;
    service
        .call(Request::CancelImport { job: id })
        .await
        .unwrap();
    let partials = files.archive().join(".orchard/partial");
    for _ in 0..100 {
        if std::fs::read_dir(&partials).unwrap().count() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the unfinished file is still there");
}

fn photo(path: &Path, side: u32, color: [u8; 3]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbImage::from_pixel(side, side / 2, image::Rgb(color))
        .save_with_format(path, image::ImageFormat::Jpeg)
        .unwrap();
}

async fn picture(service: &Service, key: &str, size: PictureSize) -> Result<PathBuf, ClientError> {
    let request = Request::Picture {
        udid: PHONE.into(),
        key: key.into(),
        size,
    };
    match service.call(request).await? {
        Reply::Picture { path } => Ok(path.into()),
        other => panic!("wrong reply: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pictures_come_from_the_device_first_and_from_the_archive_later() {
    let files = Files::new();
    let key = "DCIM/100APPLE/IMG_0005";
    let (service, mut updates, archive) = ready(&files, 0).await;
    let original = files.phone().join(format!("{key}.JPG"));
    photo(&original, 3000, [200, 30, 30]);
    let thumbnail = format!("PhotoData/Thumbnails/V2/{key}.JPG/5005.JPG");
    photo(&files.phone().join(thumbnail), 200, [30, 30, 200]);
    service
        .call(Request::Scan { udid: PHONE.into() })
        .await
        .unwrap();
    until(&mut updates, |s| new_files(s) == Some(4)).await;
    let read = |path: PathBuf| image::open(path).unwrap().to_rgb8();

    let small = read(picture(&service, key, PictureSize::Small).await.unwrap());
    assert_eq!(small.dimensions(), (200, 100));
    assert!(
        small.get_pixel(5, 5).0[2] > 150,
        "the device's own thumbnail"
    );
    let large = read(picture(&service, key, PictureSize::Large).await.unwrap());
    assert_eq!(large.dimensions(), (2400, 1200));
    assert!(large.get_pixel(5, 5).0[0] > 150);
    // A video without a thumbnail is no reason to read gigabytes.
    let refused = picture(&service, "DCIM/100APPLE/IMG_0002", PictureSize::Small).await;
    assert!(matches!(
        refused,
        Err(ClientError::Refused(f)) if f.code == ErrorCode::NoPicture
    ));

    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    service.bus.detach(PHONE);
    until(&mut updates, |s| s.connected.is_empty()).await;
    std::fs::remove_dir_all(files.dir.path().join("pictures")).unwrap();
    let saved = read(picture(&service, key, PictureSize::Small).await.unwrap());
    assert_eq!(saved.dimensions(), (360, 180));
    assert!(
        saved.get_pixel(5, 5).0[0] > 150,
        "made from the saved original"
    );
    let scratch = files.dir.path().join("scratch");
    assert_eq!(std::fs::read_dir(scratch).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn browsing_follows_an_import() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let filter = |place| Filter {
        place,
        ..Filter::default()
    };
    let count = async |place| match service
        .call(Request::Browse {
            filter: filter(place),
        })
        .await
    {
        Ok(Reply::Outline(outline)) => (outline.count, outline.revision),
        other => panic!("wrong reply: {other:?}"),
    };
    let before = count(Some(Place::Unsaved)).await;
    assert_eq!((before.0, count(Some(Place::Saved)).await.0), (2, 0));
    let id = service.import(&archive).await.unwrap();
    let done = until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    assert_ne!(done.imports.catalog, before.1);
    assert_eq!(count(Some(Place::Saved)).await.0, 2);
    let request = Request::Assets {
        filter: filter(None),
        offset: 1,
        limit: 10,
    };
    let Ok(Reply::Assets { assets, revision }) = service.call(request).await else {
        panic!("wrong reply");
    };
    assert_eq!((assets.len(), revision), (1, count(None).await.1));
    let request = Request::Pieces {
        udid: PHONE.into(),
        key: "DCIM/100APPLE/IMG_0001".into(),
    };
    let Ok(Reply::Pieces(pieces)) = service.call(request).await else {
        panic!("wrong reply");
    };
    assert!(pieces.len() == 2 && pieces.iter().all(|p| p.on_device && p.copies.len() == 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_was_read_in_part_is_never_called_complete() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| {
        state(s, id) == Some(JobState::Done) && new_files(s) == Some(0)
    })
    .await;
    // Links count as entries that cannot be read.
    std::os::unix::fs::symlink("/", files.phone().join("DCIM/101APPLE")).unwrap();
    service
        .call(Request::Scan { udid: PHONE.into() })
        .await
        .unwrap();
    until(&mut updates, |s| {
        s.imports.media[PHONE]
            .library
            .as_ref()
            .is_some_and(|l| l.unread > 0)
    })
    .await;
    let request = Request::StartImport {
        udid: PHONE.into(),
        archive: archive.id,
        selection: Selection::New,
        on_conflict: OnConflict::KeepBoth,
    };
    let reply = service.call(request).await.unwrap();
    assert_eq!(reply, Reply::Import(Started::ScanIncomplete));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_device_leaves_no_list_and_starts_over_when_trusted_again() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 20).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Running)).await;
    service
        .call(Request::Forget { udid: PHONE.into() })
        .await
        .unwrap();
    until(&mut updates, |s| {
        s.imports.jobs.is_empty() && s.imports.media.is_empty() && s.imports.active.is_empty()
    })
    .await;
    service
        .call(Request::RequestTrust { udid: PHONE.into() })
        .await
        .unwrap();
    until(&mut updates, |s| new_files(s).is_some_and(|new| new > 0)).await;
}

/// Waits until a folder is idle and gives its state.
async fn idle(service: &Service, id: &str) -> FolderState {
    // A new subscription starts with the present state, so nothing older is seen.
    let updates = &mut service.updates().await;
    let folder = |s: &Snapshot| s.upkeep.folders.get(id).cloned().unwrap_or_default();
    let snapshot = until(updates, |s| folder(s).task.is_none()).await;
    folder(&snapshot)
}

async fn items(service: &Service, id: &str) -> Vec<(String, What)> {
    let request = Request::UpkeepItems {
        id: id.into(),
        offset: 0,
        limit: 100,
    };
    match service.call(request).await.unwrap() {
        Reply::UpkeepItems { items, .. } => items.into_iter().map(|i| (i.path, i.what)).collect(),
        other => panic!("wrong reply: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_copy_is_compared_updated_checked_and_undone() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let job = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, job) == Some(JobState::Done)).await;

    let folder = files.dir.path().join("copy");
    std::fs::create_dir(&folder).unwrap();
    let add = |confirmed| Request::AddReplica {
        archive: archive.id.clone(),
        path: folder.to_str().unwrap().into(),
        confirmed,
    };
    // Both folders of this test are on one drive, which is worth a question.
    let refused = service.call(add(false)).await.unwrap_err();
    assert!(
        matches!(&refused, ClientError::Refused(f) if f.code == ErrorCode::NeedsConfirmation),
        "{refused:?}"
    );
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    let Reply::Replica(replica) = service.call(add(true)).await.unwrap() else {
        panic!("no second copy");
    };
    let id = replica.id.clone();
    let done = |request| {
        let service = &service;
        async move {
            service
                .call(request)
                .await
                .map(|reply| assert_eq!(reply, Reply::Done))
        }
    };
    let preview = || Request::PreviewReplica {
        id: id.clone(),
        contents: true,
    };
    let apply = |plan, displace| Request::ApplyReplica {
        id: id.clone(),
        plan,
        displace,
    };

    done(preview()).await.unwrap();
    let plan = idle(&service, &id).await.plan.unwrap();
    assert_eq!((plan.totals.new, plan.totals.changed), (3, 0));
    // Nothing was written yet, and a plan that was never shown is refused.
    assert!(!folder.join("Test phone").exists());
    assert!(done(apply(plan.number + 1, false)).await.is_err());
    done(apply(plan.number, false)).await.unwrap();
    let synced = idle(&service, &id).await.synced.unwrap();
    assert_eq!((synced.written, synced.failed, synced.ended), (3, 0, None));
    assert!(done(apply(plan.number, false)).await.is_err());

    let check = || Request::CheckFolder {
        id: id.clone(),
        contents: true,
    };
    done(check()).await.unwrap();
    let checked = idle(&service, &id).await.checked.unwrap();
    assert_eq!((checked.files, checked.problems), (3, 0));

    // Damage of the same size, and a file of its own.
    let (path, what) = {
        let found = walk(&folder)
            .into_iter()
            .find(|p| p.ends_with("IMG_0001.HEIC"));
        (found.unwrap(), vec![7u8; 1000])
    };
    std::fs::write(&path, &what).unwrap();
    std::fs::write(folder.join("mine.txt"), "mine").unwrap();
    done(check()).await.unwrap();
    assert_eq!(idle(&service, &id).await.checked.unwrap().problems, 1);
    let name = path
        .strip_prefix(&folder)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(items(&service, &id).await, [(name.clone(), What::Damaged)]);

    done(preview()).await.unwrap();
    let plan = idle(&service, &id).await.plan.unwrap();
    assert_eq!((plan.totals.changed, plan.totals.replica_only), (1, 1));
    done(apply(plan.number, true)).await.unwrap();
    let synced = idle(&service, &id).await.synced.unwrap();
    assert_eq!((synced.written, synced.moved_aside), (1, 2));
    assert_eq!(std::fs::read(&path).unwrap().len(), 1000);
    assert_ne!(std::fs::read(&path).unwrap(), what);
    assert!(!folder.join("mine.txt").exists());

    let displaced = Request::Displaced {
        id: id.clone(),
        offset: 0,
        limit: 10,
    };
    let Reply::Displaced { files: aside, .. } = service.call(displaced).await.unwrap() else {
        panic!("no list");
    };
    let mine = aside.iter().find(|d| d.path == "mine.txt").unwrap();
    assert_eq!(aside.len(), 2);
    done(Request::Restore {
        id: id.clone(),
        run: mine.run.clone(),
        path: mine.path.clone(),
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read(folder.join("mine.txt")).unwrap(), b"mine");

    // Leaving the list leaves the files, and the folder is recognized later.
    done(Request::RemoveReplica { id: id.clone() })
        .await
        .unwrap();
    assert!(path.exists());
    let Reply::Replica(again) = service.call(add(false)).await.unwrap() else {
        panic!("no second copy");
    };
    assert_eq!(again.id, id);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plan_is_applied_once_and_a_check_takes_it_away() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let job = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, job) == Some(JobState::Done)).await;
    let folder = files.dir.path().join("copy");
    std::fs::create_dir(&folder).unwrap();
    let add = Request::AddReplica {
        archive: archive.id.clone(),
        path: folder.to_str().unwrap().into(),
        confirmed: true,
    };
    let Reply::Replica(replica) = service.call(add).await.unwrap() else {
        panic!("no second copy");
    };
    let id = replica.id;
    let preview = || Request::PreviewReplica {
        id: id.clone(),
        contents: false,
    };
    // Several windows press the button at the same moment, and a later one may come
    // after the first has finished.
    for round in 0..15 {
        service.call(preview()).await.unwrap();
        let plan = idle(&service, &id).await.plan.unwrap();
        let apply = || {
            service.call(Request::ApplyReplica {
                id: id.clone(),
                plan: plan.number,
                displace: false,
            })
        };
        let (a, b, c, d) = tokio::join!(apply(), apply(), apply(), apply());
        let started = [a, b, c, d].iter().filter(|r| r.is_ok()).count();
        assert_eq!(started, 1, "round {round}");
        idle(&service, &id).await;
    }
    assert_eq!(idle(&service, &id).await.synced.unwrap().written, 0);

    // A check leaves no plan behind, and so no button for a list that is not its own.
    std::fs::write(files.archive().join("later.txt"), "x").unwrap();
    service.call(preview()).await.unwrap();
    let plan = idle(&service, &id).await.plan.unwrap();
    let check = Request::CheckFolder {
        id: id.clone(),
        contents: false,
    };
    service.call(check).await.unwrap();
    assert!(idle(&service, &id).await.plan.is_none());
    let apply = Request::ApplyReplica {
        id: id.clone(),
        plan: plan.number,
        displace: false,
    };
    assert!(service.call(apply).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_second_copy_is_a_problem_and_no_reason_to_write() {
    let files = Files::new();
    let (service, _updates, archive) = ready(&files, 0).await;
    let folder = files.dir.path().join("copy");
    std::fs::create_dir(&folder).unwrap();
    let add = Request::AddReplica {
        archive: archive.id.clone(),
        path: folder.to_str().unwrap().into(),
        confirmed: true,
    };
    let Reply::Replica(replica) = service.call(add).await.unwrap() else {
        panic!("no second copy");
    };
    // The drive was unplugged and only its mount folder is left.
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir(&folder).unwrap();
    let preview = Request::PreviewReplica {
        id: replica.id.clone(),
        contents: false,
    };
    service.call(preview).await.unwrap();
    let state = idle(&service, &replica.id).await;
    assert!(state.plan.is_none());
    assert!(
        state
            .problem
            .unwrap()
            .contains("drive may not be connected")
    );
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
}

fn walk(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().path());
    entries
        .flat_map(|path| {
            if path.is_dir() {
                walk(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// The state after the export that was just started. A short one can end between two updates.
async fn settled_export(service: &Service) -> ExportState {
    loop {
        let Reply::Snapshot(now) = service.call(Request::Snapshot).await.unwrap() else {
            panic!("wrong reply");
        };
        if now.export.task.is_none() {
            return now.export;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn exported(service: &Service) -> Vec<ExportItem> {
    let request = Request::ExportItems {
        offset: 0,
        limit: 500,
    };
    match service.call(request).await.unwrap() {
        Reply::ExportItems { items, more: false } => items,
        other => panic!("wrong reply: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn exports_leave_originals_alone_and_apply_only_what_was_shown() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let taken = files.phone().join("DCIM/100APPLE/IMG_0009.JPG");
    photo(&taken, 64, [200, 40, 40]);
    let scan = Request::Scan { udid: PHONE.into() };
    service.call(scan).await.unwrap();
    until(&mut updates, |s| new_files(s) == Some(4)).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let out = files.dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let export = |key: &str, output: &Path, what| Request::Export {
        from: ExportFrom::Items {
            assets: [(PHONE.to_owned(), vec![format!("DCIM/100APPLE/{key}")])].into(),
        },
        output: output.to_str().unwrap().into(),
        what,
    };
    let originals = |template: &str| ExportWhat::Originals {
        template: template.into(),
        utc: true,
    };

    // Nothing is written before the plan was seen, and an old plan is refused.
    let wrong = export("IMG_0009", &out, originals("{nonsense}"));
    assert!(service.call(wrong).await.is_err());
    let request = export("IMG_0009", &out, originals("sorted/{name}"));
    service.call(request).await.unwrap();
    let shown = settled_export(&service).await;
    let plan = shown.plan.unwrap();
    assert_eq!((plan.new, plan.present, plan.failed), (1, 0, 0));
    assert_eq!(exported(&service).await[0].target, "sorted/IMG_0009.JPG");
    assert!(std::fs::read_dir(&out).unwrap().next().is_none());
    let old = Request::ApplyExport {
        plan: plan.number + 1,
    };
    assert!(service.call(old).await.is_err());
    let apply = Request::ApplyExport { plan: plan.number };
    service.call(apply.clone()).await.unwrap();
    let done = settled_export(&service).await;
    assert_eq!(done.result.unwrap().made, 1);
    assert!(out.join("sorted/IMG_0009.JPG").is_file());
    assert!(service.call(apply).await.is_err());

    let jpeg = || ExportWhat::Jpeg {
        longest_side: Some(32),
    };
    let request = export("IMG_0009", &out, jpeg());
    service.call(request).await.unwrap();
    settled_export(&service).await;
    assert_eq!(exported(&service).await[0].target, "IMG_0009.jpg");
    assert_eq!(
        image::image_dimensions(out.join("IMG_0009.jpg")).unwrap(),
        (32, 16)
    );

    // Into the archive itself, an original that changed, and one that is not saved.
    let inside = Path::new(&archive.path);
    service
        .call(export("IMG_0009", inside, jpeg()))
        .await
        .unwrap();
    settled_export(&service).await;
    let refused = exported(&service).await;
    assert_eq!(refused[0].outcome, Exported::Failed);
    assert!(refused[0].detail.as_ref().unwrap().contains("archive"));
    let mut saved = walk(inside).into_iter();
    let original = saved.find(|p| p.ends_with("IMG_0009.JPG")).unwrap();
    let mut bytes = std::fs::read(&original).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(&original, bytes).unwrap();
    for key in ["IMG_0009", "IMG_7777"] {
        service.call(export(key, &out, jpeg())).await.unwrap();
        settled_export(&service).await;
        assert_eq!(
            exported(&service).await[0].outcome,
            Exported::Failed,
            "{key}"
        );
    }
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_takes_the_edit_and_names_what_it_could_not_read() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let at = |path: &str| files.phone().join(path);
    photo(&at("DCIM/100APPLE/IMG_0009.JPG"), 64, [200, 40, 40]);
    let edit = at("PhotoData/Mutations/DCIM/100APPLE/IMG_0009/Adjustments/FullSizeRender.jpg");
    photo(&edit, 64, [40, 40, 200]);
    let scan = || Request::Scan { udid: PHONE.into() };
    service.call(scan()).await.unwrap();
    until(&mut updates, |s| new_files(s) == Some(5)).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let out = files.dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let export = |what| Request::Export {
        from: ExportFrom::Saved {
            filter: Filter {
                text: "IMG_0009".into(),
                ..Filter::default()
            },
        },
        output: out.to_str().unwrap().into(),
        what,
    };
    let originals = || ExportWhat::Originals {
        template: "{name}".into(),
        utc: true,
    };
    service.call(export(originals())).await.unwrap();
    settled_export(&service).await;
    let mut names: Vec<_> = exported(&service).await;
    names.sort_by(|a, b| a.target.cmp(&b.target));
    let names: Vec<_> = names.iter().map(|i| i.target.as_str()).collect();
    assert_eq!(names, ["IMG_0009 (edited).jpg", "IMG_0009.JPG"]);
    let jpeg = || ExportWhat::Jpeg { longest_side: None };
    service.call(export(jpeg())).await.unwrap();
    assert_eq!(settled_export(&service).await.result.unwrap().made, 1);
    let pixel = image::open(out.join("IMG_0009.jpg")).unwrap().to_rgb8();
    assert!(pixel.get_pixel(5, 5).0[2] > 150, "the edit");

    // The saved edit is gone: neither the plan, nor what follows it, may hide that.
    let saved = walk(Path::new(&archive.path)).into_iter();
    let saved: Vec<_> = saved
        .filter(|p| p.ends_with("Adjustments/FullSizeRender.jpg"))
        .collect();
    assert_eq!(saved.len(), 1);
    std::fs::remove_file(&saved[0]).unwrap();
    service.call(export(originals())).await.unwrap();
    let plan = settled_export(&service).await.plan.unwrap();
    assert_eq!((plan.new, plan.failed), (1, 1));
    let apply = Request::ApplyExport { plan: plan.number };
    service.call(apply).await.unwrap();
    let result = settled_export(&service).await.result.unwrap();
    assert_eq!((result.made, result.failed), (1, 1));
    service.call(export(jpeg())).await.unwrap();
    let result = settled_export(&service).await.result.unwrap();
    assert_eq!((result.made, result.failed), (0, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_measures_only_drives_that_are_there() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let usage = async || match service.call(Request::Usage).await.unwrap() {
        Reply::Usage(report) => report,
        other => panic!("wrong reply: {other:?}"),
    };
    let first = usage().await;
    let (phone, saved) = (&first.devices[0], &first.archives[0]);
    assert_eq!(phone.usage.all, saved.usage.all);
    assert_eq!(phone.usage.saved, phone.usage.all);
    assert!(phone.usage.all.items > 0 && phone.scan.is_some_and(|s| s.complete));
    until(&mut updates, |s| s.drives.len() == 1).await;
    assert_eq!(usage().await.archives[0].history.len(), 1);

    // The folder is there, but it is not the archive any more.
    let path = Path::new(&archive.path);
    std::fs::rename(path, path.with_extension("away")).unwrap();
    std::fs::create_dir(path).unwrap();
    let away = usage().await;
    assert_eq!(away.archives[0].usage.all, first.archives[0].usage.all);
    until(&mut updates, |s| s.drives.is_empty()).await;
}

const RULE: &str = "6b1f3a52-58a5-4f0e-9d25-0c7e0e2f6a11";

fn rule(trigger: Trigger, actions: Vec<Action>) -> Request {
    let rule = Rule {
        id: RULE.into(),
        name: "Evening".into(),
        on: true,
        trigger,
        conditions: Vec::new(),
        actions,
    };
    Request::SaveRule { rule }
}

/// Waits for the end of the newest of this many runs.
async fn run_ended(updates: &mut Updates, count: usize) -> Run {
    let ended =
        |s: &Snapshot| s.rules.runs.len() == count && s.rules.runs[0].state != RunState::Running;
    let snapshot = until(updates, ended).await;
    snapshot.rules.runs[0].clone()
}

fn all_files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut waiting = vec![folder.to_owned()];
    while let Some(inside) = waiting.pop() {
        for entry in std::fs::read_dir(inside).unwrap() {
            let entry = entry.unwrap();
            // Records of the archive itself.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            match entry.file_type().unwrap().is_dir() {
                true => waiting.push(entry.path()),
                false => found.push(entry.path()),
            }
        }
    }
    found.sort();
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn the_whole_routine_runs_twice_without_doubles() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let (copy, sorted) = (
        files.dir.path().join("copy"),
        files.dir.path().join("sorted"),
    );
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::create_dir_all(&sorted).unwrap();
    let add = Request::AddReplica {
        archive: archive.id.clone(),
        path: copy.to_str().unwrap().into(),
        confirmed: true,
    };
    let Reply::Replica(replica) = service.call(add).await.unwrap() else {
        panic!("wrong reply")
    };
    let device = Some(PHONE.to_owned());
    let actions = vec![
        Action::Import {
            archive: archive.id.clone(),
        },
        Action::Check {
            folder: archive.id.clone(),
        },
        Action::Organize {
            folder: sorted.to_str().unwrap().into(),
            template: "{year}/{name}".into(),
        },
        Action::Replicate {
            replica: replica.id.clone(),
        },
        Action::Check {
            folder: replica.id.clone(),
        },
        Action::Notify,
    ];
    let save = rule(
        Trigger::Connected {
            device: device.clone(),
        },
        actions,
    );
    service.call(save).await.unwrap();
    let now = || Request::RunRule {
        id: RULE.into(),
        device: None,
    };

    // Nobody looked at the second copy yet, so everything before it is done and it is not.
    service.call(now()).await.unwrap();
    let run = run_ended(&mut updates, 1).await;
    assert_eq!(
        (run.state, run.steps.len()),
        (RunState::NeedsPerson, 3),
        "{run:?}"
    );
    assert!(all_files(&copy).is_empty());
    let id = replica.id.clone();
    let preview = Request::PreviewReplica {
        id: id.clone(),
        contents: true,
    };
    service.call(preview).await.unwrap();
    let plan = until(&mut updates, |s| {
        s.upkeep.folders.get(&id).is_some_and(|f| f.plan.is_some())
    })
    .await;
    let plan = plan.upkeep.folders[&id].plan.unwrap().number;
    let apply = Request::ApplyReplica {
        id: id.clone(),
        plan,
        displace: false,
    };
    service.call(apply).await.unwrap();
    until(&mut updates, |s| {
        s.upkeep
            .folders
            .get(&id)
            .is_some_and(|f| f.synced.is_some() && f.task.is_none())
    })
    .await;

    // From here on a new photo and the cable are enough.
    files.write("IMG_0003.JPG", 3000);
    service.bus.detach(PHONE);
    until(&mut updates, |s| s.connected.is_empty()).await;
    service.bus.attach(files.device(0));
    let run = run_ended(&mut updates, 2).await;
    assert_eq!((run.state, run.steps.len()), (RunState::Done, 5), "{run:?}");
    let after = [files.archive(), copy, sorted].map(|folder| all_files(&folder));
    assert_eq!(after.each_ref().map(Vec::len), [4, 4, 4], "{after:#?}");

    service.call(now()).await.unwrap();
    let run = run_ended(&mut updates, 3).await;
    assert_eq!(run.state, RunState::Done, "{run:?}");
    let folders = [
        files.archive(),
        files.dir.path().join("copy"),
        files.dir.path().join("sorted"),
    ];
    assert_eq!(folders.each_ref().map(|folder| all_files(folder)), after);

    // Taken while the phone stays connected, so the last list of it does not have it. And one
    // copy got another date, which is no reason to stop.
    files.write("IMG_0004.JPG", 4000);
    let touched = std::fs::File::options().write(true).open(&after[1][0]);
    let past = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    touched.unwrap().set_modified(past).unwrap();
    service.call(now()).await.unwrap();
    let run = run_ended(&mut updates, 4).await;
    assert_eq!(run.state, RunState::Done, "{run:?}");
    assert_eq!(folders.map(|folder| all_files(&folder).len()), [5, 5, 5]);
    files.assert_arrived();
}

fn import_rule(archive: &ArchiveRecord) -> Request {
    let archive = archive.id.clone();
    let connected = Trigger::Connected { device: None };
    rule(connected, vec![Action::Import { archive }])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_does_not_call_an_import_whole_while_another_one_is_paused() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    service.call(import_rule(&archive)).await.unwrap();
    let id = service.import(&archive).await.unwrap();
    half_way(&mut updates).await;
    service
        .call(Request::PauseImport { job: id })
        .await
        .unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Paused)).await;
    files.write("IMG_0009.JPG", 3000);
    let run = Request::RunRule {
        id: RULE.into(),
        device: None,
    };
    service.call(run.clone()).await.unwrap();
    let ended = run_ended(&mut updates, 1).await;
    assert_eq!(ended.state, RunState::NeedsPerson, "{ended:?}");
    service
        .call(Request::ResumeImport { job: id })
        .await
        .unwrap();
    service.call(run).await.unwrap();
    let ended = run_ended(&mut updates, 2).await;
    assert_eq!(ended.state, RunState::Done, "{ended:?}");
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn what_comes_up_during_a_run_begins_one_more() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    service.call(import_rule(&archive)).await.unwrap();
    let run = Request::RunRule {
        id: RULE.into(),
        device: None,
    };
    service.call(run).await.unwrap();
    half_way(&mut updates).await;
    service.bus.detach(PHONE);
    until(&mut updates, |s| s.connected.is_empty()).await;
    service.bus.attach(files.device(0));
    let ended = run_ended(&mut updates, 2).await;
    assert_eq!(ended.state, RunState::Done, "{ended:?}");
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_waits_a_while_for_a_drive() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let folder = archive.id.clone();
    let check = rule(
        Trigger::Network { name: "x".into() },
        vec![Action::Check { folder }],
    );
    service.call(check).await.unwrap();
    let path = Path::new(&archive.path);
    let away = path.with_extension("away");
    std::fs::rename(path, &away).unwrap();
    let run = Request::RunRule {
        id: RULE.into(),
        device: None,
    };
    service.call(run.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::rename(&away, path).unwrap();
    let ended = run_ended(&mut updates, 1).await;
    assert_eq!(ended.state, RunState::Done, "{ended:?}");

    std::fs::rename(path, &away).unwrap();
    service.call(run).await.unwrap();
    let ended = run_ended(&mut updates, 2).await;
    assert_eq!(ended.state, RunState::Failed);
    assert!(ended.problem.unwrap().contains("Is its drive connected?"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_cannot_update_the_second_copy_of_another_archive() {
    let files = Files::new();
    let (service, _updates, archive) = ready(&files, 0).await;
    let folder = |name: &str| {
        let path = files.dir.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let add = Request::AddArchive {
        path: folder("other"),
    };
    let Reply::Archive(other) = service.call(add).await.unwrap() else {
        panic!("wrong reply")
    };
    let add = Request::AddReplica {
        archive: other.id.clone(),
        path: folder("copy"),
        confirmed: true,
    };
    let Reply::Replica(replica) = service.call(add).await.unwrap() else {
        panic!("wrong reply")
    };
    let save = |archive: &ArchiveRecord| {
        let archive = archive.id.clone();
        let replica = replica.id.clone();
        let connected = Trigger::Connected { device: None };
        rule(
            connected,
            vec![Action::Import { archive }, Action::Replicate { replica }],
        )
    };
    assert!(service.call(save(&archive)).await.is_err());
    service.call(save(&other)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_or_stopped_rule_says_so_and_can_begin_again() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    let import = vec![
        Action::Import {
            archive: archive.id.clone(),
        },
        Action::Notify,
    ];
    let connected = Trigger::Connected { device: None };
    service.call(rule(connected, import)).await.unwrap();
    let run = Request::RunRule {
        id: RULE.into(),
        device: None,
    };
    service.call(run.clone()).await.unwrap();
    half_way(&mut updates).await;
    let again = service.call(run.clone()).await;
    assert!(matches!(again, Err(ClientError::Refused(f)) if f.code == ErrorCode::Busy));
    service
        .call(Request::StopRule { id: RULE.into() })
        .await
        .unwrap();
    // The last word on both can come at once.
    until(&mut updates, |s| {
        s.rules.runs[0].state == RunState::Stopped && s.imports.jobs[0].state == JobState::Cancelled
    })
    .await;

    service.call(run).await.unwrap();
    until(&mut updates, |s| s.rules.runs[0].state == RunState::Running).await;
    half_way(&mut updates).await;
    service.bus.detach(PHONE);
    drop(service);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let service = Service::start(files.dir.path(), Arc::default());
    let mut updates = service.updates().await;
    let cut = until(&mut updates, |s| !s.rules.runs.is_empty()).await;
    assert_eq!(cut.rules.runs[0].state, RunState::Failed);
    // The device is there again, so the rule begins and follows the import that was cut off.
    service.bus.attach(files.device(0));
    let run = run_ended(&mut updates, 3).await;
    assert_eq!(run.state, RunState::Done, "{run:?}");
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn damage_ends_a_rule_before_the_second_copy() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let photo = files
        .archive()
        .join("Test phone HONE/DCIM/100APPLE/IMG_0001.HEIC");
    std::fs::write(&photo, vec![9u8; 1000]).unwrap();
    let actions = vec![
        Action::Check {
            folder: archive.id.clone(),
        },
        Action::Replicate {
            replica: "none".into(),
        },
    ];
    service
        .call(rule(Trigger::Daily { minute: 0 }, actions))
        .await
        .unwrap();
    let run = Request::RunRule {
        id: RULE.into(),
        device: None,
    };
    service.call(run).await.unwrap();
    let run = run_ended(&mut updates, 1).await;
    assert_eq!((run.state, run.steps.len()), (RunState::Failed, 0));
    assert!(run.problem.unwrap().contains("missing or damaged"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_stays_below_the_limit_and_reports_every_file() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 0).await;
    let Reply::Settings(mut settings) = service.call(Request::Settings).await.unwrap() else {
        panic!("wrong reply");
    };
    settings.imports.max_speed = 1;
    let request = Request::SaveSettings { settings };
    service.call(request).await.unwrap();
    let began = std::time::Instant::now();
    let id = service.import(&archive).await.unwrap();
    let ended = until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let bytes = job(&ended, id).bytes;
    // The first piece of every file is there before anything can wait.
    let least = bytes.saturating_sub(1_000_000) as f64 / 1_000_000.0;
    assert!(began.elapsed().as_secs_f64() >= least, "{bytes} bytes");
    let request = Request::ImportReport { job: id, after: 0 };
    let Reply::ImportReport(items) = service.call(request).await.unwrap() else {
        panic!("wrong reply");
    };
    assert_eq!(items.len() as u64, job(&ended, id).files);
    assert!(items.iter().all(|item| item.sha256.is_some()));
    let Reply::ImportTotals(totals) = service.call(Request::ImportTotals).await.unwrap() else {
        panic!("wrong reply");
    };
    assert_eq!((totals.files, totals.bytes), (items.len() as u64, bytes));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_that_was_put_first_overtakes_the_one_that_runs() {
    let files = Files::new();
    let (service, mut updates, archive) = ready(&files, 40).await;
    let mut ids = Vec::new();
    for asset in ["DCIM/100APPLE/IMG_0002", "DCIM/100APPLE/IMG_0001"] {
        let request = Request::StartImport {
            udid: PHONE.into(),
            archive: archive.id.clone(),
            selection: Selection::Assets(vec![asset.into()]),
            on_conflict: OnConflict::KeepBoth,
        };
        match service.call(request).await.unwrap() {
            Reply::Import(Started::Queued { job }) => ids.push(job),
            other => panic!("wrong reply: {other:?}"),
        }
    }
    half_way(&mut updates).await;
    let request = Request::ImportFirst { job: ids[1] };
    service.call(request).await.unwrap();
    let now = until(&mut updates, |s| state(s, ids[1]) == Some(JobState::Done)).await;
    assert_ne!(state(&now, ids[0]), Some(JobState::Done));
    until(&mut updates, |s| state(s, ids[0]) == Some(JobState::Done)).await;
    files.assert_arrived();
}

#[tokio::test(flavor = "multi_thread")]
async fn many_small_files_are_all_proven_also_when_the_import_is_paused_between() {
    let files = Files::new();
    for i in 0..300 {
        files.write(&format!("IMG_1{i:03}.HEIC"), 1500);
    }
    let service = Service::start(files.dir.path(), Arc::default());
    let mut updates = service.updates().await;
    // Slow enough that a quick drive is not done before the pause.
    service.bus.attach(files.device(5));
    until(&mut updates, |s| new_files(s) == Some(303)).await;
    let archive = service.add_archive(&files.archive()).await;
    let id = service.import(&archive).await.unwrap();
    until(&mut updates, |s| {
        s.imports.jobs.iter().any(|j| j.imported > 20)
    })
    .await;
    service
        .call(Request::PauseImport { job: id })
        .await
        .unwrap();
    until(&mut updates, |s| state(s, id) != Some(JobState::Running)).await;
    service
        .call(Request::ResumeImport { job: id })
        .await
        .unwrap();
    let ended = until(&mut updates, |s| state(s, id) == Some(JobState::Done)).await;
    let ended = job(&ended, id);
    assert_eq!(
        (ended.imported, ended.failed),
        (303, 0),
        "nothing is done twice"
    );
    let stop = std::sync::atomic::AtomicBool::new(false);
    let depth = orchard_core::verify::Depth::Hash;
    let checked =
        orchard_core::verify::verify(&files.archive(), depth, &stop, &mut |_, _| {}).unwrap();
    assert_eq!((checked.verified, checked.lost_records), (303, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drive_that_leaves_between_small_files_costs_no_file_an_attempt() {
    let files = Files::new();
    for i in 0..200 {
        files.write(&format!("IMG_1{i:03}.HEIC"), 1500);
    }
    let service = Service::start(files.dir.path(), Arc::default());
    let mut updates = service.updates().await;
    service.bus.attach(files.device(5));
    until(&mut updates, |s| new_files(s) == Some(203)).await;
    let archive = service.add_archive(&files.archive()).await;
    let id = service.import(&archive).await.unwrap();
    let away = files.dir.path().join("away");
    for round in 1..=4 {
        until(&mut updates, |s| {
            s.imports.jobs.iter().any(|j| j.imported >= round * 5)
        })
        .await;
        // The place of the records cannot be written, as if the drive had left.
        std::fs::rename(files.archive(), &away).unwrap();
        let manifest = away.join(".orchard/manifest.jsonl");
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(&manifest, mode(0o400)).unwrap();
        until(&mut updates, |s| waits_for(s, id) == Some(WaitFor::Drive)).await;
        std::fs::set_permissions(&manifest, mode(0o600)).unwrap();
        std::fs::rename(&away, files.archive()).unwrap();
        go_on(&service, id).await;
    }
    let ended = until(&mut updates, |s| {
        matches!(state(s, id), Some(JobState::Done | JobState::Incomplete))
    })
    .await;
    let ended = job(&ended, id);
    assert_eq!(ended.failed, 0);
    assert_eq!(ended.imported + ended.already_present, 203);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let depth = orchard_core::verify::Depth::Hash;
    let checked =
        orchard_core::verify::verify(&files.archive(), depth, &stop, &mut |_, _| {}).unwrap();
    assert_eq!((checked.verified, checked.lost_records), (203, 0));
}
