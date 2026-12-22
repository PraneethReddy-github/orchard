//! Files on this computer and on devices side by side. Photos on a device are only read.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use orchard_core::archive::PRIVATE;
use orchard_core::backup::MARKER;
use orchard_core::copy::numbered;
use orchard_core::device::DeviceBus;
use orchard_core::explore::{
    Bookmark, Computer, Contents, Entry, EntryKind, ExplorerState, FileCopy, FileDetails,
    FilePlace, Listing, Match, Mount, NotCopied, join, local_entry, walk,
};
use orchard_core::media::{Format, format, starts_like_media};
use orchard_core::protocol::{ErrorCode, Failure, Reply, Snapshot};
use orchard_core::source::{Folder, Meta, Source, SourceError, is_safe};
use orchard_core::store::Store;
use tokio::runtime::Handle;

use crate::diagnose::unescape;
use crate::gallery::Gallery;
use crate::hub::{Hub, lock, storage};

/// A name on one line of the protocol takes about this much with its facts.
const ENTRY_TEXT: usize = 110;
/// Keeps a list well below the longest line of the protocol.
const LIST_TEXT: usize = 700 * 1024;
const MATCHES: usize = 500;
const SEARCH: Duration = Duration::from_secs(20);
const COUNTING: Duration = Duration::from_secs(3);
const TEXT: usize = 16 * 1024;
const LARGEST_PICTURE: u64 = 150 << 20;
const PICTURE_SIDE: u32 = 900;
/// Larger files should be copied to a place that the person chooses.
const LARGEST_OPENED: u64 = 1 << 30;
const FAILED: usize = 100;
const BOOKMARKS: usize = 100;
const LONGEST_LABEL: usize = 200;
const PROGRESS: Duration = Duration::from_millis(200);
const STOPPING: Duration = Duration::from_secs(5);
const MOUNTING: Duration = Duration::from_secs(20);
/// Nothing else uses this name, so whatever has it in a target folder is left over.
const PARTIAL: &str = ".orchard-copy-";
const BOOKMARK_KEY: &str = "bookmarks";
/// File systems through which a device's own files can be reached.
const DEVICE_MOUNTS: [&str; 4] = [
    "fuse.ifuse",
    "fuse.gvfsd-fuse",
    "fuse.kio-fuse",
    "fuse.gphotofs",
];
/// Longest look for archives in a folder that is about to move.
const LOOKING: Duration = Duration::from_secs(10);
const LONGEST_PATH: usize = 4096;
const LONGEST_REPORTED: usize = 300;

/// What the explorer needs from the system. Tests put their own things here.
pub struct Tools {
    pub home: PathBuf,
    /// For private copies of files that other programs open.
    pub opened: PathBuf,
    /// Where devices are mounted.
    pub mounts: PathBuf,
    pub ifuse: PathBuf,
    pub fusermount: PathBuf,
    pub mountinfo: PathBuf,
}

impl Tools {
    pub fn new(opened: PathBuf, mounts: PathBuf) -> Self {
        let has = |name: &str| {
            std::env::var_os("PATH")
                .is_some_and(|path| std::env::split_paths(&path).any(|at| at.join(name).is_file()))
        };
        Self {
            home: std::env::var_os("HOME").map_or_else(|| "/".into(), Into::into),
            opened,
            mounts,
            ifuse: "ifuse".into(),
            fusermount: if has("fusermount3") {
                "fusermount3".into()
            } else {
                "fusermount".into()
            },
            mountinfo: "/proc/self/mountinfo".into(),
        }
    }
}

pub struct Explorer {
    hub: Arc<Hub>,
    bus: Arc<dyn DeviceBus>,
    store: Arc<Mutex<Store>>,
    gallery: Arc<Gallery>,
    tools: Tools,
    inner: Mutex<Inner>,
    /// Held while something is mounted, so that no two get the same folder.
    mounting: Mutex<()>,
}

#[derive(Default)]
struct Inner {
    state: ExplorerState,
    stop: Arc<AtomicBool>,
}

enum Access {
    ReadOnly(Box<dyn Source>),
    Writable(Box<dyn Folder>),
}

impl Access {
    fn files(&mut self) -> &mut dyn Source {
        match self {
            Self::ReadOnly(source) => source.as_mut(),
            Self::Writable(folder) => folder.as_mut(),
        }
    }
}

struct Item {
    from: String,
    to: String,
    meta: Meta,
}

impl Explorer {
    pub fn new(
        hub: Arc<Hub>,
        bus: Arc<dyn DeviceBus>,
        store: Arc<Mutex<Store>>,
        gallery: Arc<Gallery>,
        tools: Tools,
    ) -> Arc<Self> {
        let bookmarks = lock(&store).value(BOOKMARK_KEY);
        let state = ExplorerState {
            home: tools.home.to_string_lossy().into_owned(),
            bookmarks: bookmarks
                .inspect_err(|error| tracing::warn!(%error, "bookmarks cannot be read"))
                .ok()
                .flatten()
                .unwrap_or_default(),
            ..ExplorerState::default()
        };
        // Nobody needs the copies of an earlier run any more.
        let _ = std::fs::remove_dir_all(&tools.opened);
        let explorer = Arc::new(Self {
            hub,
            bus,
            store,
            gallery,
            tools,
            inner: Mutex::new(Inner {
                state,
                ..Inner::default()
            }),
            mounting: Mutex::default(),
        });
        for left in explorer.mounted() {
            explorer.let_go(&left);
        }
        explorer.publish();
        explorer
    }

    /// Lets go of the mounts of devices that left, because programs hang on them.
    pub async fn run(self: Arc<Self>) {
        let mut updates = self.hub.subscribe();
        while updates.changed().await.is_ok() {
            let gone: Vec<Mount> = {
                let snapshot = updates.borrow_and_update();
                let is_here = |mount: &Mount| {
                    let udid = mount.place.device();
                    snapshot.connected.iter().any(|d| Some(&*d.udid) == udid)
                };
                let mounts = &snapshot.explorer.mounts;
                mounts.iter().filter(|m| !is_here(m)).cloned().collect()
            };
            for mount in gone {
                let explorer = self.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _turn = lock(&explorer.mounting);
                    // Another device may have taken the folder in the meantime.
                    let is_known = lock(&explorer.inner).state.mounts.contains(&mount);
                    if is_known {
                        explorer.let_go(Path::new(&mount.path));
                        explorer.forget_mount(&mount.path);
                    }
                })
                .await;
            }
        }
    }

    /// Ends a copy at a safe point and unmounts everything.
    pub fn stop(&self) {
        self.stop_copy();
        let until = Instant::now() + STOPPING;
        while lock(&self.inner)
            .state
            .copy
            .as_ref()
            .is_some_and(|c| c.running)
            && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        for left in self.mounted() {
            self.let_go(&left);
        }
    }

    pub fn apps(&self, udid: &str) -> Result<Reply, Failure> {
        let apps = Handle::current().block_on(self.bus.apps(udid));
        apps.map(Reply::SharingApps)
            .map_err(|error| device_failure(&error))
    }

    fn open(&self, place: &FilePlace) -> Result<Access, SourceError> {
        let runtime = Handle::current();
        Ok(match place {
            FilePlace::Computer => Access::Writable(Box::new(Computer::default())),
            FilePlace::Media { udid } => {
                Access::ReadOnly(runtime.block_on(self.bus.open_media(udid))?)
            }
            FilePlace::App { udid, app } => {
                Access::Writable(runtime.block_on(self.bus.open_app(udid, app))?)
            }
        })
    }

    fn reach(&self, place: &FilePlace) -> Result<Access, Failure> {
        self.open(place).map_err(|error| failure(place, &error))
    }

    fn reach_writable(&self, place: &FilePlace) -> Result<Box<dyn Folder>, Failure> {
        match self.reach(place)? {
            Access::Writable(folder) => Ok(folder),
            Access::ReadOnly(_) => Err(photos_stay()),
        }
    }

    pub fn list(&self, place: &FilePlace, folder: &str) -> Result<Reply, Failure> {
        let folder = inside(folder)?;
        let mut access = self.reach(place)?;
        let files = access.files();
        let mut names = files.list(folder).map_err(|error| failure(place, &error))?;
        names.sort_by_cached_key(|name| name.to_lowercase());
        let mut entries = Vec::new();
        let mut text = 0;
        for name in &names {
            text += written(name) + ENTRY_TEXT;
            if text > LIST_TEXT {
                break;
            }
            let entry = look(files, place, &join(folder, name));
            entries.push(entry.map_err(|error| failure(place, &error))?);
        }
        let writable = match place {
            FilePlace::Computer => {
                let real = Path::new("/").join(folder);
                rustix::fs::access(&real, rustix::fs::Access::WRITE_OK).is_ok()
                    && self.protected(&real).is_none()
            }
            place => place.is_writable(),
        };
        Ok(Reply::Files(Listing {
            left_out: names.len() - entries.len(),
            entries,
            writable,
        }))
    }

    pub fn find(&self, place: &FilePlace, folder: &str, text: &str) -> Result<Reply, Failure> {
        let folder = inside(folder)?;
        let text = text.trim().to_lowercase();
        if text.is_empty() {
            return Err(refused("Enter a part of the name."));
        }
        let mut access = self.reach(place)?;
        let until = Instant::now() + SEARCH;
        let (mut matches, mut more, mut size) = (Vec::new(), false, 0);
        let walked = walk(access.files(), folder, &mut |path, meta| {
            if matches.len() == MATCHES || size > LIST_TEXT || Instant::now() > until {
                more = true;
                return ControlFlow::Break(());
            }
            let name = path.rsplit('/').next().unwrap_or(path);
            // A folder that cannot be listed comes a second time, with its error.
            let again = matches.last().is_some_and(|m: &Match| m.path[1..] == *path);
            if name.to_lowercase().contains(&text) && !again && path != folder {
                size += 2 * written(path) + ENTRY_TEXT;
                let entry = match place {
                    FilePlace::Computer => local_entry(&Path::new("/").join(path), name.into()),
                    _ => entry(name, meta.as_ref().ok()),
                };
                matches.push(Match {
                    path: format!("/{path}"),
                    entry,
                });
            }
            ControlFlow::Continue(())
        });
        walked.map_err(|error| failure(place, &error))?;
        Ok(Reply::Matches { matches, more })
    }

    pub fn details(&self, place: &FilePlace, path: &str) -> Result<Reply, Failure> {
        let inner = inside(path)?;
        let mut access = self.reach(place)?;
        let files = access.files();
        let fail = |error: SourceError| failure(place, &error);
        let entry = if inner.is_empty() {
            files.list("").map_err(fail)?;
            Entry {
                name: "/".into(),
                kind: EntryKind::Folder,
                size: 0,
                modified: None,
                link: false,
            }
        } else {
            // Unlike in a list, a missing file is a failure here.
            if !matches!(place, FilePlace::Computer) {
                files.stat(inner).map_err(fail)?;
            } else if Path::new(path).symlink_metadata().is_err() {
                return Err(fail(SourceError::NotFound));
            }
            look(files, place, inner).map_err(fail)?
        };
        let mut details = FileDetails {
            path: path.into(),
            contents: None,
            picture: None,
            text: None,
            asset: None,
            entry,
        };
        match details.entry.kind {
            EntryKind::Folder => details.contents = Some(count(files, inner)),
            EntryKind::File => {
                if let FilePlace::Media { udid } = place {
                    details.asset = self.gallery.asset_at(udid, inner)?;
                }
                // Without a preview, the rest is still worth showing.
                if format(inner) == Format::Image && details.entry.size <= LARGEST_PICTURE {
                    let bytes = read_up_to(files, inner, LARGEST_PICTURE as usize);
                    let jpeg = bytes.ok().and_then(|bytes| {
                        self.gallery
                            .preview(&details.entry.name, bytes, PICTURE_SIDE)
                    });
                    details.picture = jpeg.map(|jpeg| BASE64_STANDARD.encode(jpeg));
                } else if format(inner) != Format::Video {
                    details.text = read_up_to(files, inner, TEXT).ok().and_then(as_text);
                }
            }
            EntryKind::Other => {}
        }
        Ok(Reply::FileDetails(Box::new(details)))
    }

    /// Programs decide by name or contents what to do with a file, and some would run it.
    pub fn open_file(&self, place: &FilePlace, path: &str) -> Result<Reply, Failure> {
        let inner = inside(path)?;
        let mut access = self.reach(place)?;
        let files = access.files();
        let entry = look(files, place, inner).map_err(|error| failure(place, &error))?;
        if entry.kind != EntryKind::File {
            return Err(refused("Only files can be opened."));
        }
        let head = read_up_to(files, inner, TEXT).map_err(|error| failure(place, &error))?;
        if !opens_safely(&entry.name, &head) {
            return Err(refused(
                "Orchard only opens pictures, videos, sound, PDF and plain text, because other files could run something. Copy it or show it in its folder instead.",
            ));
        }
        if *place == FilePlace::Computer {
            return Ok(Reply::File { path: path.into() });
        }
        if entry.size > LARGEST_OPENED {
            return Err(refused(
                "This file is very large. Copy it to a folder first.",
            ));
        }
        let target = private_copy(&self.tools.opened, &entry.name, &mut |sink| {
            files.read(inner, 0, sink)
        });
        let target = target.map_err(|error| failure(place, &error))?;
        Ok(Reply::File {
            path: target.to_string_lossy().into_owned(),
        })
    }

    pub fn make_folder(&self, place: &FilePlace, path: &str) -> Result<(), Failure> {
        let inner = inside(path)?;
        may_be_called(place, name_of(inner)?)?;
        self.may_change(place, inner, false)?;
        let mut folder = self.reach_writable(place)?;
        let made = folder.make_folder(inner);
        self.changed();
        made.map_err(|error| failure(place, &error))
    }

    pub fn rename(&self, place: &FilePlace, path: &str, name: &str) -> Result<(), Failure> {
        let inner = inside(path)?;
        let old = name_of(inner)?;
        if name.contains('/') || name_of(name).is_err() || !is_safe(name) {
            return Err(refused("This name cannot be used."));
        }
        may_be_called(place, name)?;
        if old == name {
            return Ok(());
        }
        self.may_change(place, inner, true)?;
        let mut folder = self.reach_writable(place)?;
        let renamed = folder.rename(
            inner,
            &format!("{}{name}", &inner[..inner.len() - old.len()]),
        );
        self.changed();
        renamed.map_err(|error| failure(place, &error))
    }

    pub fn remove(
        &self,
        place: &FilePlace,
        paths: &[String],
        forever: bool,
    ) -> Result<(), Failure> {
        for path in paths {
            let inner = inside(path)?;
            name_of(inner)?;
            self.may_change(place, inner, true)?;
        }
        let mut folder = self.reach_writable(place)?;
        if *place != FilePlace::Computer && !forever {
            return Err(Failure {
                code: ErrorCode::NeedsConfirmation,
                message: "A device has no trash. This cannot be undone.".into(),
            });
        }
        let removed = paths.iter().try_for_each(|path| {
            let removed = if *place == FilePlace::Computer {
                trash(path)
            } else {
                let removed = folder.remove(inside(path)?);
                removed.map_err(|error| failure(place, &error))
            };
            removed.map_err(|failure| Failure {
                message: format!("{path}: {}", failure.message),
                ..failure
            })
        });
        self.changed();
        removed
    }

    /// Photos on a device, records of an archive and foreign mounts of a device are not
    /// changed. `itself` says that the item moves or goes, and not only gets something new.
    fn may_change(&self, place: &FilePlace, inner: &str, itself: bool) -> Result<(), Failure> {
        match place {
            FilePlace::Media { .. } => return Err(photos_stay()),
            FilePlace::App { .. } => return Ok(()),
            FilePlace::Computer => {}
        }
        let path = Path::new("/").join(inner);
        let parent = path.parent().unwrap_or(Path::new("/"));
        let gone = |_| failure(place, &SourceError::NotFound);
        let real = parent.canonicalize().map_err(gone)?;
        let real = real.join(path.file_name().unwrap_or_default());
        if let Some(reason) = self.protected(&real) {
            return Err(refused(reason));
        }
        if itself {
            let holds = |folder: &str| {
                let folder = Path::new(folder);
                let known = folder.canonicalize();
                known.as_deref().unwrap_or(folder).starts_with(&real)
            };
            let snapshot = self.hub.snapshot();
            let mut kept = snapshot.imports.archives.iter().map(|a| a.path.as_str());
            let mut copies = snapshot.upkeep.replicas.iter().map(|r| r.path.as_str());
            if kept.any(holds) || copies.any(holds) {
                return Err(refused(
                    "This folder holds imported photos that Orchard looks after.",
                ));
            }
            // Also archives of another computer, or ones that were forgotten here.
            let until = Instant::now() + LOOKING;
            let mut found = None;
            let mut look = || {
                walk(&mut Computer::default(), inner, &mut |path, _| {
                    let name = path.rsplit('/').next();
                    if name == Some(PRIVATE) || name == Some(MARKER) {
                        found = Some(
                            "There is an archive or a backup in this folder. Orchard leaves it alone.",
                        );
                    } else if Instant::now() > until {
                        found = Some(
                            "This folder is too large to look for archives in it. Use your file manager.",
                        );
                    }
                    found.map_or(ControlFlow::Continue(()), |_| ControlFlow::Break(()))
                })
            };
            // A link moves alone, without what it leads to.
            let is_folder = real.symlink_metadata().is_ok_and(|meta| meta.is_dir());
            if is_folder && look().is_err() {
                return Err(refused(
                    "A part of this folder does not answer, so Orchard cannot look for archives in it.",
                ));
            }
            if let Some(reason) = found {
                return Err(refused(reason));
            }
        }
        Ok(())
    }

    /// Why nothing in this real path may be changed.
    fn protected(&self, real: &Path) -> Option<&'static str> {
        let holds = |at: &Path, name| at.join(name).symlink_metadata().is_ok();
        let private = |at: &Path| holds(at, PRIVATE) || holds(at, MARKER);
        if real.ancestors().any(private) {
            return Some(
                "This is an archive, a copy of one or a folder with backups. Changes here would break its records.",
            );
        }
        let mounts = std::fs::read_to_string(&self.tools.mountinfo).unwrap_or_default();
        let holds = |(at, _): &(PathBuf, String)| real.starts_with(at);
        // The deepest mount is the one that counts, and the last of several at one place.
        let (_, kind) = mounts_in(&mounts)
            .filter(holds)
            .max_by_key(|(at, _)| at.components().count())?;
        DEVICE_MOUNTS.contains(&&*kind).then_some(
            "This is a device that another program shows as a folder. Orchard only reads there.",
        )
    }

    pub fn copy(
        self: &Arc<Self>,
        from: FilePlace,
        paths: &[String],
        to: FilePlace,
        folder: &str,
    ) -> Result<(), Failure> {
        let target = inside(folder)?.to_owned();
        let sources: Vec<String> = paths
            .iter()
            .map(|path| {
                let inner = inside(path)?;
                name_of(inner)?;
                Ok(inner.to_owned())
            })
            .collect::<Result<_, Failure>>()?;
        if sources.is_empty() {
            return Err(refused("Choose something to copy."));
        }
        self.may_change(&to, &join(&target, PARTIAL), false)?;
        let real = |path: &str| {
            let path = Path::new("/").join(path);
            path.canonicalize().unwrap_or(path)
        };
        let into_itself = |source: &String| match from {
            FilePlace::Computer => real(&target).starts_with(real(source)),
            _ => Path::new(&target).starts_with(source),
        };
        if from == to && sources.iter().any(into_itself) {
            return Err(refused("A folder cannot be copied into itself."));
        }
        let stop = {
            let mut inner = lock(&self.inner);
            if inner.state.copy.as_ref().is_some_and(|copy| copy.running) {
                return Err(Failure {
                    code: ErrorCode::Busy,
                    message: "Another copy is running. Wait for it, or stop it.".into(),
                });
            }
            inner.stop = Arc::default();
            inner.state.copy = Some(FileCopy {
                to: to.clone(),
                folder: folder.into(),
                running: true,
                files: 0,
                total: 0,
                bytes: 0,
                total_bytes: 0,
                failed: Vec::new(),
                failures: 0,
                problem: None,
            });
            self.hub.set_explorer(inner.state.clone());
            inner.stop.clone()
        };
        let explorer = self.clone();
        tokio::task::spawn_blocking(move || {
            // A bug in one copy must not keep every later one from starting.
            let work = std::panic::AssertUnwindSafe(|| {
                explorer.work_through(&from, &sources, &to, &target, &stop)
            });
            let result = std::panic::catch_unwind(work)
                .unwrap_or_else(|_| Err("Something went wrong inside the service.".into()));
            let mut inner = lock(&explorer.inner);
            if let Some(copy) = &mut inner.state.copy {
                copy.running = false;
                copy.problem = result.err();
            }
            inner.state.changes = inner.state.changes.wrapping_add(1);
            explorer.hub.set_explorer(inner.state.clone());
        });
        Ok(())
    }

    fn work_through(
        &self,
        from: &FilePlace,
        sources: &[String],
        to: &FilePlace,
        target: &str,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        let stopped = || "Stopped. Files that were copied stay.".to_owned();
        let ended = |place: &FilePlace, error: &SourceError| failure(place, error).message;
        let mut access = self.open(from).map_err(|e| ended(from, &e))?;
        let reader = access.files();
        let Access::Writable(mut writer) = self.open(to).map_err(|e| ended(to, &e))? else {
            return Err(photos_stay().message);
        };
        let mut taken = HashSet::new();
        for name in writer.list(target).map_err(|e| ended(to, &e))? {
            let id = name.strip_prefix(PARTIAL).map(uuid::Uuid::parse_str);
            let path = join(target, &name);
            if matches!(id, Some(Ok(_))) && writer.stat(&path).is_ok_and(|m| !m.is_dir) {
                let _ = writer.remove(&path);
                continue;
            }
            // Some file systems treat upper and lower case as the same.
            taken.insert(name.to_lowercase());
        }

        let mut items: Vec<Item> = Vec::new();
        for source in sources {
            if stop.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let meta = match reader.stat(source) {
                Err(error) if error.ends_session() => return Err(ended(from, &error)),
                Err(error) => {
                    self.not_copied(from, source, &error);
                    continue;
                }
                Ok(meta) => meta,
            };
            let name = source.rsplit('/').next().unwrap_or(source);
            let mut free = name.to_owned();
            for number in 2.. {
                if taken.insert(free.to_lowercase()) {
                    break;
                }
                free = if meta.is_dir {
                    format!("{name} ({number})")
                } else {
                    numbered(name, number)
                };
            }
            let top = join(target, &free);
            items.push(Item {
                from: source.clone(),
                to: top.clone(),
                meta,
            });
            if !meta.is_dir {
                continue;
            }
            let walked = walk(reader, source, &mut |path, meta| {
                match meta {
                    Ok(meta) => items.push(Item {
                        from: path.into(),
                        to: format!("{top}{}", &path[source.len()..]),
                        meta,
                    }),
                    Err(error) => self.not_copied(from, path, &error),
                }
                if stop.load(Ordering::Relaxed) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            walked.map_err(|e| ended(from, &e))?;
        }
        let files = items.iter().filter(|item| !item.meta.is_dir);
        let (total, total_bytes) = files.fold((0, 0), |(n, b), item| (n + 1, b + item.meta.size));
        self.progress(|copy| (copy.total, copy.total_bytes) = (total, total_bytes));

        let mut bytes = 0;
        let mut told = Instant::now();
        // Files of a folder that could not be made cannot be copied either.
        let mut missing: Vec<String> = Vec::new();
        for item in &items {
            if stop.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            if missing.iter().any(|at| Path::new(&item.to).starts_with(at)) {
                self.not_copied(to, &item.from, &SourceError::NotFound);
                continue;
            }
            if item.meta.is_dir {
                match writer.make_folder(&item.to) {
                    Err(error) if error.ends_session() => return Err(ended(to, &error)),
                    Err(SourceError::Full) => return Err(ended(to, &SourceError::Full)),
                    Err(error) => {
                        self.not_copied(to, &item.from, &error);
                        missing.push(item.to.clone());
                    }
                    Ok(()) => {}
                }
                continue;
            }
            let partial = join(target, &format!("{PARTIAL}{}", uuid::Uuid::new_v4()));
            let before = bytes;
            let copied = copy_file(reader, writer.as_mut(), item, &partial, stop, &mut |more| {
                bytes += more;
                if told.elapsed() >= PROGRESS {
                    told = Instant::now();
                    self.progress(|copy| copy.bytes = bytes);
                }
            });
            if copied.is_err() {
                let _ = writer.finish(0);
                let _ = writer.remove(&partial);
                bytes = before;
            }
            match copied {
                Ok(()) => self.progress(|copy| {
                    copy.files += 1;
                    copy.bytes = bytes;
                }),
                Err(NotDone::Stopped) => return Err(stopped()),
                Err(NotDone::Reading(error)) if error.ends_session() => {
                    return Err(ended(from, &error));
                }
                Err(NotDone::Writing(error))
                    if error.ends_session() || matches!(error, SourceError::Full) =>
                {
                    return Err(ended(to, &error));
                }
                Err(NotDone::Reading(error)) => self.not_copied(from, &item.from, &error),
                Err(NotDone::Writing(error)) => self.not_copied(to, &item.from, &error),
                Err(NotDone::Changed) => {
                    self.not_reached(&item.from, "it changed while it was copied".into());
                }
            }
        }
        Ok(())
    }

    fn not_copied(&self, place: &FilePlace, path: &str, error: &SourceError) {
        let reason = match (place, error) {
            (FilePlace::Computer, SourceError::Denied) => {
                "it is a link or something else that is not a file, or you may not use it".into()
            }
            (FilePlace::Computer, SourceError::NotFound) => "it is not there".into(),
            _ => error.to_string(),
        };
        self.not_reached(path, reason);
    }

    fn not_reached(&self, path: &str, reason: String) {
        self.progress(|copy| {
            copy.failures += 1;
            if copy.failed.len() < FAILED {
                copy.failed.push(NotCopied {
                    path: format!("/{path}").chars().take(LONGEST_REPORTED).collect(),
                    reason,
                });
            }
        });
    }

    fn progress(&self, change: impl FnOnce(&mut FileCopy)) {
        let mut inner = lock(&self.inner);
        if let Some(copy) = &mut inner.state.copy {
            change(copy);
        }
        self.hub.set_explorer(inner.state.clone());
    }

    pub fn stop_copy(&self) {
        lock(&self.inner).stop.store(true, Ordering::Relaxed);
    }

    pub fn dismiss_copy(&self) {
        let mut inner = lock(&self.inner);
        if inner.state.copy.as_ref().is_some_and(|copy| !copy.running) {
            inner.state.copy = None;
            self.hub.set_explorer(inner.state.clone());
        }
    }

    pub fn add_bookmark(&self, mut bookmark: Bookmark) -> Result<(), Failure> {
        let app = match &bookmark.place {
            FilePlace::App { app, .. } => app.len(),
            _ => 0,
        };
        if inside(&bookmark.path)?.len() + app > LONGEST_PATH {
            return Err(refused("This path is too long for a bookmark."));
        }
        bookmark.label = bookmark.label.chars().take(LONGEST_LABEL).collect();
        self.change_bookmarks(|bookmarks| {
            bookmarks.retain(|b| (&b.place, &b.path) != (&bookmark.place, &bookmark.path));
            if bookmarks.len() >= BOOKMARKS {
                return Err(refused("Remove a bookmark first. There are 100 already."));
            }
            bookmarks.push(bookmark);
            Ok(())
        })
    }

    pub fn remove_bookmark(&self, place: &FilePlace, path: &str) -> Result<(), Failure> {
        self.change_bookmarks(|bookmarks| {
            bookmarks.retain(|b| b.place != *place || b.path != path);
            Ok(())
        })
    }

    fn change_bookmarks(
        &self,
        change: impl FnOnce(&mut Vec<Bookmark>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let mut inner = lock(&self.inner);
        let mut bookmarks = inner.state.bookmarks.clone();
        change(&mut bookmarks)?;
        let saved = lock(&self.store).set_value(BOOKMARK_KEY, &bookmarks);
        saved.map_err(storage)?;
        inner.state.bookmarks = bookmarks;
        self.hub.set_explorer(inner.state.clone());
        Ok(())
    }

    pub fn mount(&self, place: &FilePlace) -> Result<Reply, Failure> {
        let Some(udid) = place.device() else {
            return Err(refused("Only a device can be mounted."));
        };
        let _turn = lock(&self.mounting);
        // Somebody else may have ended one, for example the file manager.
        let there = self.mounted();
        lock(&self.inner)
            .state
            .mounts
            .retain(|m| there.contains(&PathBuf::from(&m.path)));
        let known = {
            let inner = lock(&self.inner);
            let mut mounts = inner.state.mounts.iter();
            mounts.find(|m| m.place == *place).map(|m| m.path.clone())
        };
        if let Some(path) = known {
            return Ok(Reply::File { path });
        }
        // Tells first and in words what is wrong with the device or the app.
        self.reach(place)?;
        let at = self.mount_folder(place, udid, &self.hub.snapshot());
        let could_not = |what: &str| Failure {
            code: ErrorCode::Internal,
            message: what.into(),
        };
        std::fs::create_dir_all(&at).map_err(|error| {
            could_not(&format!("The folder for it could not be made: {error}."))
        })?;
        let mut command = Command::new(&self.tools.ifuse);
        command.arg(&at).args(["--udid", udid, "-o", "ro"]);
        if let FilePlace::App { app, .. } = place {
            command.args(["--documents", app]);
        }
        let started = finish_soon(command, MOUNTING);
        let mounts = std::fs::read_to_string(&self.tools.mountinfo).unwrap_or_default();
        let is_read_only = mounts.lines().any(|line| {
            let mut words = line.split(' ');
            words.nth(4).map(unescape).as_deref() == Some(&at)
                && (words.next()).is_some_and(|o| o.split(',').any(|o| o == "ro"))
        });
        if !is_read_only {
            self.let_go(&at);
            return Err(could_not(match started {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    "Mounting needs the program ifuse. Install the package ifuse."
                }
                _ => "The device could not be mounted. Unlock it and try again.",
            }));
        }
        let mut inner = lock(&self.inner);
        let path = at.to_string_lossy().into_owned();
        inner.state.mounts.push(Mount {
            place: place.clone(),
            path: path.clone(),
        });
        self.hub.set_explorer(inner.state.clone());
        Ok(Reply::File { path })
    }

    /// File managers show its name.
    fn mount_folder(&self, place: &FilePlace, udid: &str, snapshot: &Snapshot) -> PathBuf {
        let device = snapshot.connected.iter().find(|d| d.udid == udid);
        let name = device.and_then(|d| d.facts.as_ref()).map(|f| &*f.name);
        let app = match place {
            FilePlace::App { app, .. } => format!(" {app}"),
            _ => String::new(),
        };
        let text = format!("{}{app}", name.unwrap_or("Device"));
        let kept: String = text
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '.' | '’' | '\''))
            .take(60)
            .collect();
        let name = Some(kept.trim_matches(['.', ' '])).filter(|name| !name.is_empty());
        let name = name.unwrap_or("Device");
        let first = self.tools.mounts.join(name);
        let mut at = first.clone();
        for number in 2.. {
            // Only an empty folder can be left over, and that one is used again.
            if std::fs::read_dir(&at).map_or(!at.exists(), |mut inside| inside.next().is_none()) {
                break;
            }
            at = PathBuf::from(format!("{} ({number})", first.display()));
        }
        at
    }

    pub fn unmount(&self, path: &str) -> Result<(), Failure> {
        let _turn = lock(&self.mounting);
        // Never a folder that somebody else mounted.
        if !lock(&self.inner)
            .state
            .mounts
            .iter()
            .any(|m| m.path == path)
        {
            return Err(refused("Orchard did not mount this."));
        }
        let mut command = Command::new(&self.tools.fusermount);
        command.arg("-u").arg(path);
        let _ = finish_soon(command, MOUNTING);
        if self.mounted().iter().any(|at| at == Path::new(path)) {
            return Err(Failure {
                code: ErrorCode::Busy,
                message: "A program still uses this folder. Close it and try again.".into(),
            });
        }
        let _ = std::fs::remove_dir(path);
        self.forget_mount(path);
        Ok(())
    }

    /// Also when programs still use it.
    fn let_go(&self, at: &Path) {
        let mut command = Command::new(&self.tools.fusermount);
        command.args(["-u", "-z"]).arg(at);
        let _ = finish_soon(command, MOUNTING);
        let _ = std::fs::remove_dir(at);
    }

    fn forget_mount(&self, path: &str) {
        let mut inner = lock(&self.inner);
        inner.state.mounts.retain(|m| m.path != path);
        self.hub.set_explorer(inner.state.clone());
    }

    /// What is mounted in Orchard's own folder right now.
    fn mounted(&self) -> Vec<PathBuf> {
        let mounts = std::fs::read_to_string(&self.tools.mountinfo).unwrap_or_default();
        mounts_in(&mounts)
            .map(|(at, _)| at)
            .filter(|at| at.parent() == Some(&self.tools.mounts))
            .collect()
    }

    fn changed(&self) {
        let mut inner = lock(&self.inner);
        inner.state.changes = inner.state.changes.wrapping_add(1);
        self.hub.set_explorer(inner.state.clone());
    }

    fn publish(&self) {
        self.hub.set_explorer(lock(&self.inner).state.clone());
    }
}

enum NotDone {
    Stopped,
    Changed,
    Reading(SourceError),
    Writing(SourceError),
}

/// The new file gets its name only once it is whole.
fn copy_file(
    reader: &mut dyn Source,
    writer: &mut dyn Folder,
    item: &Item,
    partial: &str,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), NotDone> {
    writer.create(partial).map_err(NotDone::Writing)?;
    let mut size = 0;
    let mut cut = None;
    let read = reader.read(&item.from, 0, &mut |bytes| {
        if stop.load(Ordering::Relaxed) {
            cut = Some(NotDone::Stopped);
            return ControlFlow::Break(());
        }
        if let Err(error) = writer.append(bytes) {
            cut = Some(NotDone::Writing(error));
            return ControlFlow::Break(());
        }
        size += bytes.len() as u64;
        progress(bytes.len() as u64);
        ControlFlow::Continue(())
    });
    if let Some(reason) = cut {
        return Err(reason);
    }
    read.map_err(NotDone::Reading)?;
    let modified = item.meta.modified_ns;
    writer.finish(modified).map_err(NotDone::Writing)?;
    let stored = writer.stat(partial).map_err(NotDone::Writing)?.size;
    if size != item.meta.size {
        return Err(NotDone::Changed);
    }
    if stored != size {
        let short = "not everything arrived".into();
        return Err(NotDone::Writing(SourceError::Failed(short)));
    }
    writer.rename(partial, &item.to).map_err(NotDone::Writing)
}

/// The path without its first `/`.
fn inside(path: &str) -> Result<&str, Failure> {
    path.strip_prefix('/')
        .map(|path| path.trim_end_matches('/'))
        .filter(|path| is_safe(path) && !path.contains("//"))
        .ok_or_else(|| refused("This path is not valid."))
}

/// Refuses the place itself, which has no name.
fn name_of(path: &str) -> Result<&str, Failure> {
    path.rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && *name != "." && name.len() <= 255)
        .ok_or_else(|| refused("This name cannot be used."))
}

/// Marks an archive, and everything around such a folder would be left alone from then on.
fn may_be_called(place: &FilePlace, name: &str) -> Result<(), Failure> {
    if *place == FilePlace::Computer && name == PRIVATE {
        return Err(refused("Orchard uses this name for its archives."));
    }
    Ok(())
}

/// Its length in a line of the protocol, where some characters take six.
fn written(text: &str) -> usize {
    serde_json::to_string(text).map_or(0, |text| text.len())
}

fn look(files: &mut dyn Source, place: &FilePlace, path: &str) -> Result<Entry, SourceError> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if *place == FilePlace::Computer {
        return Ok(local_entry(&Path::new("/").join(path), name.into()));
    }
    match files.stat(path) {
        Err(error) if error.ends_session() => Err(error),
        meta => Ok(entry(name, meta.as_ref().ok())),
    }
}

fn entry(name: &str, meta: Option<&Meta>) -> Entry {
    Entry {
        name: name.into(),
        kind: match meta {
            Some(meta) if meta.is_dir => EntryKind::Folder,
            Some(_) => EntryKind::File,
            None => EntryKind::Other,
        },
        size: meta.map_or(0, |m| m.size),
        modified: meta.map(|m| m.modified_ns / 1_000_000).filter(|at| *at > 0),
        link: false,
    }
}

fn count(files: &mut dyn Source, folder: &str) -> Contents {
    let until = Instant::now() + COUNTING;
    let mut found = Contents {
        files: 0,
        bytes: 0,
        complete: true,
    };
    let walked = walk(files, folder, &mut |_, meta| {
        match meta {
            Ok(meta) if !meta.is_dir => {
                found.files += 1;
                found.bytes += meta.size;
            }
            Ok(_) => {}
            Err(_) => found.complete = false,
        }
        if Instant::now() > until {
            found.complete = false;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found.complete &= walked.is_ok();
    found
}

fn read_up_to(files: &mut dyn Source, path: &str, limit: usize) -> Result<Vec<u8>, SourceError> {
    let mut bytes = Vec::new();
    files.read(path, 0, &mut |chunk| {
        let room = limit - bytes.len();
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if bytes.len() == limit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })?;
    Ok(bytes)
}

/// The end may be in the middle of a character.
fn as_text(mut bytes: Vec<u8>) -> Option<String> {
    if let Err(error) = std::str::from_utf8(&bytes) {
        if error.error_len().is_some() {
            return None;
        }
        bytes.truncate(error.valid_up_to());
    }
    let text = String::from_utf8(bytes).ok()?;
    let is_plain = |c: char| !c.is_control() || matches!(c, '\n' | '\r' | '\t' | '\x0c');
    (!text.is_empty() && text.chars().all(is_plain)).then_some(text)
}

fn opens_safely(name: &str, head: &[u8]) -> bool {
    if matches!(format(name), Format::Image | Format::Video) {
        return starts_like_media(head);
    }
    let extension = name.rsplit_once('.').map(|(_, e)| e.to_lowercase());
    match extension.as_deref() {
        Some("pdf") => head.starts_with(b"%PDF-"),
        Some("txt" | "md" | "csv" | "log" | "json") => {
            head.is_empty() || (!head.starts_with(b"#!") && as_text(head.to_vec()).is_some())
        }
        Some("mp3") => {
            head.starts_with(b"ID3") || matches!(head, [0xff, second, ..] if second & 0xe0 == 0xe0)
        }
        Some("m4a" | "wav") => starts_like_media(head),
        _ => false,
    }
}

type Reading<'a> =
    &'a mut dyn FnMut(&mut dyn FnMut(&[u8]) -> ControlFlow<()>) -> Result<(), SourceError>;

/// In a folder of its own, so that the name stays as it is.
fn private_copy(folder: &Path, name: &str, read: Reading<'_>) -> Result<PathBuf, SourceError> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let own = folder.join(uuid::Uuid::new_v4().to_string());
    let failed = |error: std::io::Error| SourceError::Failed(error.to_string());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&own).map_err(failed)?;
    let path = own.join(name);
    let mut options = std::fs::OpenOptions::new();
    // Read-only, so that nobody edits a copy and believes that the device has it.
    let made = options.write(true).create_new(true).mode(0o400).open(&path);
    let written = made.map_err(failed).and_then(|mut file| {
        let mut problem = None;
        read(&mut |bytes| match file.write_all(bytes) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                problem = Some(failed(error));
                ControlFlow::Break(())
            }
        })?;
        problem.map_or(Ok(()), Err)
    });
    if let Err(error) = written {
        let _ = std::fs::remove_dir_all(&own);
        return Err(error);
    }
    Ok(path)
}

fn trash(path: &str) -> Result<(), Failure> {
    let result = Command::new("gio")
        .args(["trash", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .output();
    match result {
        Ok(output) if output.status.success() => Ok(()),
        Ok(_) => Err(refused(
            "it could not be moved to the trash. Not every drive has one.",
        )),
        Err(_) => Err(refused(
            "moving files to the trash needs the program gio, from the package libglib2.0-bin.",
        )),
    }
}

/// Runs a program whose output does not matter, and does not wait for it forever.
fn finish_soon(mut command: Command, limit: Duration) -> std::io::Result<bool> {
    let null = Stdio::null;
    let mut child = command
        .stdin(null())
        .stdout(null())
        .stderr(null())
        .spawn()?;
    let until = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() > until {
            child.kill()?;
            child.wait()?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Mount points with the kind of their file system.
fn mounts_in(mountinfo: &str) -> impl Iterator<Item = (PathBuf, String)> {
    mountinfo.lines().filter_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let at = left.split(' ').nth(4).map(unescape)?;
        Some((at, right.split(' ').next()?.to_owned()))
    })
}

fn photos_stay() -> Failure {
    refused("Orchard never changes the photos on a device. Delete them in the Photos app.")
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

fn device_failure(error: &SourceError) -> Failure {
    let (code, message) = match error {
        SourceError::Gone => (
            ErrorCode::DeviceGone,
            "The device is not connected any more.",
        ),
        SourceError::Locked => (
            ErrorCode::DeviceGone,
            "Unlock the device and let it trust this computer.",
        ),
        SourceError::NotFound => (ErrorCode::BadRequest, "It is no longer on the device."),
        SourceError::Denied => (ErrorCode::BadRequest, "The device does not allow this."),
        SourceError::Exists => (ErrorCode::BadRequest, "This name is taken."),
        SourceError::Full => (ErrorCode::BadRequest, "The device is full."),
        SourceError::Failed(reason) => {
            return Failure {
                code: ErrorCode::Internal,
                message: format!("The device reported a problem: {reason}."),
            };
        }
    };
    Failure {
        code,
        message: message.into(),
    }
}

fn failure(place: &FilePlace, error: &SourceError) -> Failure {
    if *place != FilePlace::Computer {
        return device_failure(error);
    }
    match error {
        SourceError::Gone => refused("The drive with this folder stopped answering."),
        SourceError::NotFound => refused("It is no longer there."),
        SourceError::Denied => refused("You may not do this here."),
        SourceError::Full => refused("The drive is full."),
        SourceError::Failed(reason) => refused(&format!("This did not work: {reason}.")),
        SourceError::Exists | SourceError::Locked => device_failure(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_their_place() {
        assert_eq!(inside("/").unwrap(), "");
        assert_eq!(inside("/a/b/").unwrap(), "a/b");
        for bad in ["", "a", "/../a", "/a/../b", "//a", "/a//b", "/a\0"] {
            assert!(inside(bad).is_err(), "{bad:?}");
        }
        assert!(name_of("").is_err());
    }

    #[test]
    fn only_harmless_files_are_opened() {
        assert!(opens_safely("a.txt", b"hello"));
        assert!(opens_safely("a.PDF", b"%PDF-1.7"));
        assert!(opens_safely("a.jpg", b"\xff\xd8\xff\xe0"));
        for (name, head) in [
            ("a.desktop", &b"[Desktop Entry]"[..]),
            ("a.jpg", b"#!/bin/sh"),
            ("a.txt", b"#!/bin/sh"),
            ("a.txt", b"\x7fELF"),
            ("a.pdf", b"<html>"),
            ("a.html", b"<html>"),
            ("a", b"hello"),
        ] {
            assert!(!opens_safely(name, head), "{name}");
        }
    }

    #[test]
    fn a_text_may_end_inside_a_character() {
        assert_eq!(as_text(b"a\xc3".to_vec()).unwrap(), "a");
        assert_eq!(as_text(b"\xff\xfe".to_vec()), None);
        assert_eq!(as_text(b"a\0b".to_vec()), None);
        assert_eq!(as_text(b"\x1b[2J".to_vec()), None);
    }
}
