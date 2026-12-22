//! Drives the explorer with a simulated device and a fake mount program.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_core::device::{Battery, Facts, Reading, Trust};
use orchard_core::explore::{
    Bookmark, EntryKind, ExplorerState, FileCopy, FileDetails, FilePlace, Listing,
};
use orchard_core::protocol::{ErrorCode, Failure, Reply};
use orchard_core::store::Store;
use orchard_service::explorer::{Explorer, Tools};
use orchard_service::gallery::Gallery;
use orchard_service::hub::{Hub, Timing};
use orchard_service::importer::Importer;
use orchard_service::simulation::{Device, SimulatedBus};

const PHONE: &str = "0000-PHONE";
const APP: &str = "org.example.notes";

struct Fixture {
    dir: tempfile::TempDir,
    bus: Arc<SimulatedBus>,
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    explorer: Arc<Explorer>,
}

fn write(path: PathBuf, content: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn script(path: &Path, text: &str) {
    write(path.to_owned(), format!("#!/bin/sh\n{text}\n"));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Mounts only in its own list. `options` are those that the kernel would show.
fn fake_mount(root: &Path, options: &str) {
    let list = root.join("mountinfo");
    script(
        &root.join("ifuse"),
        &format!(
            "echo \"$@\" > {0}.args\nat=$(echo \"$1\" | sed 's/ /\\\\040/g')\nprintf '%s\\n' \"9 1 0:9 / $at {options} - fuse.ifuse ifuse rw\" >> {0}",
            list.display()
        ),
    );
    script(
        &root.join("fusermount"),
        &format!("echo \"$@\" >> {0}.ended\n: > {0}", list.display()),
    );
}

impl Fixture {
    async fn start() -> Self {
        Self::with_delay(0).await
    }

    async fn with_delay(chunk_delay_ms: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The kernel's own view of paths, because some systems have links on the way.
        let root = dir.path();
        write(root.join("phone/DCIM/100APPLE/IMG_0001.HEIC"), [1; 1000]);
        write(root.join("apps").join(APP).join("notes.txt"), "Hej");
        write(root.join("apps").join(APP).join("Old/a.txt"), "a");
        std::fs::create_dir(root.join("home")).unwrap();
        write(root.join("mountinfo"), "");
        fake_mount(root, "ro,nosuid");
        let pause = Duration::from_millis(20);
        let timing = Timing {
            steady: pause,
            attention: pause,
            prompt: pause,
            prompt_limit: pause,
        };
        let bus = Arc::new(SimulatedBus::default());
        let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
        let hub = Hub::new(bus.clone(), store.clone(), timing, true).unwrap();
        let explorer = explorer(root, &hub, &bus, &store);
        tokio::spawn(hub.clone().run());
        tokio::spawn(explorer.clone().run());
        let unknown = Battery {
            percent: Reading::Unsupported,
            charging: Reading::Unsupported,
            health_percent: Reading::Unsupported,
            cycles: Reading::Unsupported,
        };
        bus.attach(Device {
            udid: PHONE.into(),
            trust: Trust::Trusted,
            facts: Facts {
                name: "../Test phone".into(),
                product_type: "iPhone17,1".into(),
                os_version: "26.1".into(),
                serial: Reading::Unsupported,
                battery: unknown,
                capacity_bytes: Reading::Unsupported,
                free_bytes: Reading::Unsupported,
            },
            answers: Vec::new(),
            delay_ms: 0,
            media: Some(root.join("phone")),
            backup: None,
            apps: Some(root.join("apps")),
            inspect: None,
            chunk_delay_ms,
        });
        let fixture = Self {
            dir,
            bus,
            hub,
            store,
            explorer,
        };
        fixture
            .until(|f| f.hub.snapshot().connected.iter().any(|d| d.facts.is_some()))
            .await;
        fixture
    }

    async fn until(&self, wanted: impl Fn(&Self) -> bool) {
        for _ in 0..500 {
            if wanted(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never happened, last was {:#?}", self.state());
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    /// A path of this computer in the form that requests use.
    fn local(&self, path: &str) -> String {
        self.at(path).to_str().unwrap().into()
    }

    fn state(&self) -> ExplorerState {
        self.hub.snapshot().explorer
    }

    /// Requests block, so they run where the service runs them.
    async fn call<T: Send + 'static>(
        &self,
        work: impl FnOnce(Arc<Explorer>) -> T + Send + 'static,
    ) -> T {
        let explorer = self.explorer.clone();
        tokio::task::spawn_blocking(move || work(explorer))
            .await
            .unwrap()
    }

    async fn list(&self, place: FilePlace, folder: &str) -> Result<Listing, Failure> {
        let folder = folder.to_owned();
        match self.call(move |e| e.list(&place, &folder)).await? {
            Reply::Files(listing) => Ok(listing),
            other => panic!("wrong reply: {other:?}"),
        }
    }

    async fn details(&self, place: FilePlace, path: &str) -> FileDetails {
        let path = path.to_owned();
        match self.call(move |e| e.details(&place, &path)).await.unwrap() {
            Reply::FileDetails(details) => *details,
            other => panic!("wrong reply: {other:?}"),
        }
    }

    async fn start_copy(
        &self,
        from: FilePlace,
        paths: &[&str],
        to: FilePlace,
        folder: &str,
    ) -> Result<(), Failure> {
        let paths: Vec<String> = paths.iter().map(|&p| p.into()).collect();
        let folder = folder.to_owned();
        self.call(move |e| e.copy(from, &paths, to, &folder)).await
    }

    async fn copied(&self) -> FileCopy {
        self.until(|f| f.state().copy.is_some_and(|c| !c.running))
            .await;
        self.state().copy.unwrap()
    }
}

fn explorer(
    root: &Path,
    hub: &Arc<Hub>,
    bus: &Arc<SimulatedBus>,
    store: &Arc<Mutex<Store>>,
) -> Arc<Explorer> {
    let scratch = root.join("scratch");
    let importer = Importer::new(hub.clone(), bus.clone(), store.clone(), scratch.clone()).unwrap();
    let gallery = Gallery::new(store.clone(), importer, root.join("pictures"), scratch);
    let tools = Tools {
        home: root.join("home"),
        opened: root.join("opened"),
        mounts: root.join("mounts"),
        ifuse: root.join("ifuse"),
        fusermount: root.join("fusermount"),
        mountinfo: root.join("mountinfo"),
    };
    Explorer::new(hub.clone(), bus.clone(), store.clone(), gallery, tools)
}

fn media() -> FilePlace {
    FilePlace::Media { udid: PHONE.into() }
}

fn app() -> FilePlace {
    FilePlace::App {
        udid: PHONE.into(),
        app: APP.into(),
    }
}

fn names(listing: &Listing) -> Vec<&str> {
    listing.entries.iter().map(|e| e.name.as_str()).collect()
}

fn inside(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread")]
async fn photos_on_a_device_can_be_read_and_never_changed() {
    let f = Fixture::start().await;
    let listing = f.list(media(), "/DCIM/100APPLE").await.unwrap();
    assert_eq!(names(&listing), ["IMG_0001.HEIC"]);
    assert_eq!(listing.entries[0].size, 1000);
    assert!(!listing.writable);

    let photo = "/DCIM/100APPLE/IMG_0001.HEIC";
    let refusals = [
        f.call(|e| e.make_folder(&media(), "/DCIM/new")).await,
        f.call(|e| e.rename(&media(), photo, "other")).await,
        f.call(|e| e.remove(&media(), &[photo.into()], true)).await,
        f.start_copy(app(), &["/notes.txt"], media(), "/DCIM").await,
        f.start_copy(media(), &[photo], media(), "/DCIM").await,
    ];
    for refusal in refusals {
        let failure = refusal.unwrap_err();
        assert!(failure.message.contains("never changes"), "{failure}");
    }
    assert_eq!(inside(&f.at("phone/DCIM")), ["100APPLE"]);
    assert_eq!(inside(&f.at("phone/DCIM/100APPLE")), ["IMG_0001.HEIC"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_keeps_dates_and_never_replaces() {
    let f = Fixture::start().await;
    let photo = "/DCIM/100APPLE/IMG_0001.HEIC";
    let home = f.local("home");
    // Left over from a copy that was cut off.
    let left = "home/.orchard-copy-9d5ed678-fe57-4bcc-9a1d-2f0e4c3b2a10";
    write(f.at(left), "half");
    write(f.at("home/.orchard-copy-notes"), "mine too");
    write(f.at("home/img_0001.heic"), "mine");
    f.start_copy(media(), &[photo, "/DCIM"], FilePlace::Computer, &home)
        .await
        .unwrap();
    let copy = f.copied().await;
    assert_eq!((copy.files, copy.total, copy.failures), (2, 2, 0));
    assert_eq!((copy.bytes, copy.problem), (2000, None));
    assert_eq!(
        inside(&f.at("home")),
        [
            ".orchard-copy-notes",
            "DCIM",
            "IMG_0001 (2).HEIC",
            "img_0001.heic"
        ]
    );
    assert_eq!(std::fs::read(f.at("home/img_0001.heic")).unwrap(), b"mine");
    let date = |path: &str| f.at(path).metadata().unwrap().modified().unwrap();
    assert_eq!(
        date("home/DCIM/100APPLE/IMG_0001.HEIC"),
        date("phone/DCIM/100APPLE/IMG_0001.HEIC")
    );

    // Back to the phone, into an app.
    let path = f.local("home/DCIM");
    f.start_copy(FilePlace::Computer, &[&path], app(), "/Old")
        .await
        .unwrap();
    assert_eq!(f.copied().await.files, 1);
    let there = f.at("apps").join(APP).join("Old/DCIM/100APPLE");
    assert_eq!(
        std::fs::read(there.join("IMG_0001.HEIC")).unwrap(),
        [1; 1000]
    );
    assert_eq!(inside(&there), ["IMG_0001.HEIC"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn links_are_reported_and_a_folder_never_goes_into_itself() {
    let f = Fixture::start().await;
    write(f.at("home/a/file"), "1");
    std::fs::create_dir(f.at("home/b")).unwrap();
    std::os::unix::fs::symlink(f.at("home"), f.at("home/a/loop")).unwrap();
    std::os::unix::fs::symlink(f.at("home/a"), f.at("home/alias")).unwrap();
    let (a, b) = (f.local("home/a"), f.local("home/b"));
    for into in [a.clone(), f.local("home/alias")] {
        let failure = f
            .start_copy(FilePlace::Computer, &[&a], FilePlace::Computer, &into)
            .await
            .unwrap_err();
        assert!(failure.message.contains("into itself"), "{failure}");
    }
    f.start_copy(FilePlace::Computer, &[&a], FilePlace::Computer, &b)
        .await
        .unwrap();
    let copy = f.copied().await;
    assert_eq!((copy.files, copy.failures), (1, 1));
    assert_eq!(copy.failed[0].path, format!("{a}/loop"));
    assert_eq!(inside(&f.at("home/b/a")), ["file"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pulled_cable_leaves_no_half_file() {
    let f = Fixture::with_delay(20).await;
    write(f.at("phone/DCIM/big.MOV"), vec![7; 8 << 20]);
    let home = f.local("home");
    f.start_copy(media(), &["/DCIM/big.MOV"], FilePlace::Computer, &home)
        .await
        .unwrap();
    f.until(|f| f.state().copy.is_some_and(|c| c.bytes > 0))
        .await;
    let second = f
        .start_copy(media(), &["/DCIM"], FilePlace::Computer, &home)
        .await;
    assert_eq!(second.unwrap_err().code, ErrorCode::Busy);
    f.bus.detach(PHONE);
    let copy = f.copied().await;
    assert_eq!(copy.files, 0);
    assert!(copy.problem.unwrap().contains("not connected"));
    assert_eq!(inside(&f.at("home")), [""; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_copy_keeps_whole_files_only() {
    let f = Fixture::with_delay(20).await;
    write(f.at("home/big"), vec![7; 8 << 20]);
    let path = f.local("home/big");
    f.start_copy(FilePlace::Computer, &[&path], app(), "/")
        .await
        .unwrap();
    f.until(|f| f.state().copy.is_some_and(|c| c.bytes > 0))
        .await;
    f.explorer.stop_copy();
    assert!(f.copied().await.problem.unwrap().contains("Stopped"));
    assert_eq!(inside(&f.at("apps").join(APP)), ["Old", "notes.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_of_an_app_change_only_after_a_warning() {
    let f = Fixture::start().await;
    let listing = f.list(app(), "/").await.unwrap();
    assert_eq!(names(&listing), ["notes.txt", "Old"]);
    assert!(listing.writable);
    f.call(|e| e.make_folder(&app(), "/New")).await.unwrap();
    f.call(|e| e.rename(&app(), "/notes.txt", "list.txt"))
        .await
        .unwrap();
    let taken = f.call(|e| e.rename(&app(), "/list.txt", "Old")).await;
    assert_eq!(taken.unwrap_err().message, "This name is taken.");
    for bad in ["", "..", "a/b", "."] {
        let renamed = f.call(move |e| e.rename(&app(), "/list.txt", bad)).await;
        assert!(renamed.is_err(), "{bad:?}");
    }
    let unsure = f.call(|e| e.remove(&app(), &["/Old".into()], false)).await;
    assert_eq!(unsure.unwrap_err().code, ErrorCode::NeedsConfirmation);
    let root = f.call(|e| e.remove(&app(), &["/".into()], true)).await;
    assert!(root.is_err());
    f.call(|e| e.remove(&app(), &["/Old".into()], true))
        .await
        .unwrap();
    assert_eq!(inside(&f.at("apps").join(APP)), ["New", "list.txt"]);
    assert_eq!(f.state().changes, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn archives_and_foreign_mounts_are_left_alone() {
    let f = Fixture::start().await;
    write(f.at("home/photos/.orchard/archive.json"), "{}");
    write(f.at("home/photos/a.jpg"), "a");
    write(f.at("home/gvfs/DCIM/a.jpg"), "a");
    write(f.at("home/free/a.jpg"), "a");
    std::os::unix::fs::symlink(f.at("home/photos"), f.at("home/way in")).unwrap();
    let mounts = format!(
        "9 1 0:9 / {} rw - fuse.gvfsd-fuse x rw\n",
        f.local("home/gvfs")
    );
    write(f.at("mountinfo"), mounts);
    let local = |path: &str| f.local(path);

    for path in [
        "home/photos/a.jpg",
        "home/way in/a.jpg",
        "home/gvfs/DCIM/a.jpg",
    ] {
        let path = local(path);
        let (one, two) = (path.clone(), path.clone());
        assert!(
            f.call(move |e| e.rename(&FilePlace::Computer, &one, "b"))
                .await
                .is_err()
        );
        let removed = f
            .call(move |e| e.remove(&FilePlace::Computer, &[two], false))
            .await;
        assert!(removed.is_err(), "{path}");
        assert!(Path::new(&path).exists());
    }
    let source = local("home/free/a.jpg");
    for folder in ["home/photos", "home/way in", "home/gvfs/DCIM"] {
        let folder = local(folder);
        assert!(!f.list(FilePlace::Computer, &folder).await.unwrap().writable);
        let paths = [source.as_str()];
        let copy = f.start_copy(FilePlace::Computer, &paths, FilePlace::Computer, &folder);
        assert!(copy.await.is_err());
    }
    // An archive from elsewhere, deep in a folder.
    write(f.at("home/old/deep/.orchard/archive.json"), "{}");
    let old = local("home/old");
    let moved = f.call(move |e| e.rename(&FilePlace::Computer, &old, "b"));
    assert!(moved.await.unwrap_err().message.contains("an archive"));
    let private = local("home/free/.orchard");
    let made = f.call(move |e| e.make_folder(&FilePlace::Computer, &private));
    assert!(made.await.is_err());
    // An archive that Orchard knows also protects the folders around it.
    lock_archive(&f, "home/free");
    let around = local("home");
    let moved = f
        .call(move |e| e.rename(&FilePlace::Computer, &around, "b"))
        .await;
    assert!(moved.unwrap_err().message.contains("looks after"));
}

fn lock_archive(f: &Fixture, path: &str) {
    let mut imports = f.hub.snapshot().imports;
    imports.archives.push(orchard_core::store::ArchiveRecord {
        id: "one".into(),
        path: f.local(path),
    });
    f.hub.set_imports(imports);
}

#[tokio::test(flavor = "multi_thread")]
async fn search_and_details_say_what_is_there() {
    let f = Fixture::start().await;
    let found = f.call(|e| e.find(&media(), "/", "img_")).await.unwrap();
    let Reply::Matches { matches, more } = found else {
        panic!("wrong reply")
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, "/DCIM/100APPLE/IMG_0001.HEIC");
    assert!(!more);

    let folder = f.details(app(), "/").await.contents.unwrap();
    assert_eq!((folder.files, folder.bytes, folder.complete), (2, 4, true));
    let notes = f.details(app(), "/notes.txt").await;
    assert_eq!(notes.text.as_deref(), Some("Hej"));
    let missing = f.call(|e| e.details(&app(), "/none")).await;
    assert!(missing.is_err());

    std::os::unix::fs::symlink("/nowhere", f.at("home/broken")).unwrap();
    let home = f.list(FilePlace::Computer, &f.local("home")).await.unwrap();
    assert!(home.entries[0].link && home.entries[0].kind == EntryKind::Other);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_opened_from_a_private_copy() {
    let f = Fixture::start().await;
    write(
        f.at("apps").join(APP).join("run.desktop"),
        "[Desktop Entry]",
    );
    let refused = f.call(|e| e.open_file(&app(), "/run.desktop")).await;
    assert!(refused.unwrap_err().message.contains("could run something"));
    let opened = f.call(|e| e.open_file(&app(), "/notes.txt")).await.unwrap();
    let Reply::File { path } = opened else {
        panic!("wrong reply")
    };
    assert!(Path::new(&path).starts_with(f.at("opened")));
    assert!(path.ends_with("/notes.txt"));
    assert_eq!(std::fs::read(&path).unwrap(), b"Hej");
    let mode = Path::new(&path).metadata().unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o400);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mount_is_read_only_and_ends_with_its_device() {
    let f = Fixture::start().await;
    let local = f.call(|e| e.mount(&FilePlace::Computer)).await;
    assert!(local.is_err());

    // A program that ignores the wish for a read-only mount.
    fake_mount(f.dir.path(), "rw,nosuid");
    assert!(f.call(|e| e.mount(&media())).await.is_err());
    assert!(f.state().mounts.is_empty());
    assert_eq!(std::fs::read(f.at("mountinfo")).unwrap(), b"");

    fake_mount(f.dir.path(), "ro,nosuid");
    let Reply::File { path } = f.call(|e| e.mount(&app())).await.unwrap() else {
        panic!("wrong reply")
    };
    assert_eq!(f.state().mounts[0].path, path);
    let given = std::fs::read_to_string(f.at("mountinfo.args")).unwrap();
    assert!(
        given.ends_with(&format!("--udid {PHONE} -o ro --documents {APP}\n")),
        "{given}"
    );
    let again = f.call(|e| e.mount(&app())).await.unwrap();
    assert_eq!(again, Reply::File { path: path.clone() });
    // The file manager ended it.
    write(f.at("mountinfo"), "");
    f.call(|e| e.mount(&app())).await.unwrap();
    assert_eq!(f.state().mounts.len(), 1);
    assert!(!std::fs::read(f.at("mountinfo")).unwrap().is_empty());
    let foreign = f.call(|e| e.unmount("/home")).await;
    assert!(foreign.is_err());

    f.bus.detach(PHONE);
    f.until(|f| f.state().mounts.is_empty()).await;
    let ended = std::fs::read_to_string(f.at("mountinfo.ended")).unwrap();
    assert!(ended.contains(&path), "{ended}");
}

#[tokio::test(flavor = "multi_thread")]
async fn bookmarks_survive_a_restart() {
    let f = Fixture::start().await;
    let bookmark = |label: &str| Bookmark {
        place: app(),
        path: "/Old".into(),
        label: label.into(),
    };
    f.explorer.add_bookmark(bookmark("first")).unwrap();
    f.explorer.add_bookmark(bookmark("second")).unwrap();
    explorer(f.dir.path(), &f.hub, &f.bus, &f.store);
    assert_eq!(f.state().bookmarks, [bookmark("second")]);
    f.explorer.remove_bookmark(&app(), "/Old").unwrap();
    assert!(f.state().bookmarks.is_empty());
}
