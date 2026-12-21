//! Imports real files from simulated devices through the service socket.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_clipboard::{ClipboardError, Reason};
use orchard_core::catalog::{Filter, Place};
use orchard_core::copy::OnConflict;
use orchard_core::device::{Battery, Facts, Reading, Trust};
use orchard_core::protocol::{ErrorCode, PictureSize, Reply, Request, Snapshot, Started};
use orchard_core::store::{ArchiveRecord, JobState, JobSummary, Selection, Store, WaitFor};
use orchard_service::client::{Client, ClientError, Updates};
use orchard_service::gallery::Gallery;
use orchard_service::hub::{Hub, Timing};
use orchard_service::importer::Importer;
use orchard_service::pasteboard::Pasteboard;
use orchard_service::server::{self, App, InstanceLock};
use orchard_service::simulation::{Device, SimulatedBus};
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
        let pasteboard = Pasteboard::new(hub.clone(), store, file, Box::new(no_display)).unwrap();
        let app = App {
            hub: hub.clone(),
            importer: importer.clone(),
            gallery,
            pasteboard,
            autostart: dir.join("autostart"),
        };
        let lock = InstanceLock::acquire(&dir.join("lock")).unwrap().unwrap();
        let socket = dir.join("sock");
        let listener = server::bind(&socket, &lock).unwrap();
        let owner = dir.metadata().unwrap().uid();
        let mut tasks = JoinSet::new();
        tasks.spawn(server::serve(listener, app, owner));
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
            delay_ms: 0,
            media: Some(self.phone()),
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
    service
        .call(Request::ResumeImport { job: id })
        .await
        .unwrap();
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
