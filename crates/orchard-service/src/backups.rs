//! Makes and looks after device backups, one task at a time.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orchard_core::archive::PRIVATE;
use orchard_core::backup::{
    About, Attempt, Backup, BackupDifference, BackupError, MARKER, Vault, free_bytes,
};
use orchard_core::claim::Computer;
use orchard_core::contents::{Contents, ContentsError};
use orchard_core::device::{DeviceBus, Facts, Link, Trust, mask};
use orchard_core::extract::{ExtractError, Extraction, Wanted};
use orchard_core::personal::{self, Messages, PersonalKind};
use orchard_core::protocol::{
    BackupContents, BackupEnd, BackupFolder, BackupItems, BackupPage, BackupStep, BackupTask,
    BackupWork, BackupsState, ErrorCode, Failure, ItemsOf, StoredFile,
};
use orchard_core::restore::{self, RestorePlan};
use orchard_core::store::{Store, StoreError};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;

use crate::hub::{Hub, lock, now, space_of, storage};
use crate::importer::usable_folder;
use crate::keeper::page;

/// Between looks at the folder and at what is due.
const PAUSE: Duration = Duration::from_secs(60);
/// A backup that failed by itself is not tried again before this, because every attempt can
/// make the device ask for its passcode.
const AGAIN: Duration = Duration::from_secs(6 * 60 * 60);
const PROGRESS: Duration = Duration::from_millis(250);
/// An open backup keeps decrypted data in memory.
const UNUSED: Duration = Duration::from_secs(10 * 60);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Where the chosen folder is kept in the store.
const PLACE: &str = "backup_folder";
/// How the last tasks ended, and what this computer is called in shared folders.
const ENDED: &str = "backup_ended";
const COMPUTER: &str = "computer";
/// How long the end of a task is remembered.
const REMEMBERED: i64 = 30 * DAY_MS;
/// Made inside a folder that holds other things already.
const OWN_FOLDER: &str = "Device backups";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Place {
    path: PathBuf,
    /// What the marker in the folder says.
    id: String,
}

#[derive(Default)]
struct Inner {
    place: Option<Place>,
    free: u64,
    problem: Option<String>,
    made: Vec<Backup>,
    task: Option<(BackupTask, Arc<AtomicBool>)>,
    /// Counts looks at the folder, so that an early one that took long does not replace what
    /// a later one found.
    looks: u64,
    seen: u64,
    ended: BTreeMap<String, BackupEnd>,
    /// What the next start finds if this one does not get to the end of the task.
    cut: Option<(String, BackupEnd)>,
    /// When a backup of a device was last begun, however it ended.
    tried: HashMap<String, Instant>,
}

pub struct Backups {
    hub: Arc<Hub>,
    bus: Arc<dyn DeviceBus>,
    store: Arc<Mutex<Store>>,
    scratch: PathBuf,
    inner: Mutex<Inner>,
    open: Mutex<Option<Open>>,
    /// Counts how often it was closed, also while it was being opened.
    closed: AtomicU64,
    planned: Mutex<Option<Planned>>,
    computer: Computer,
    /// The service ends, which is not the wish of a person to stop the task.
    leaving: AtomicBool,
}

/// Tells how far a task is.
type Tell<'a> = &'a (dyn Fn(BackupStep, u64, Option<u8>) + Send + Sync);

/// The number of a look, the folder, the backups in it and what is free on its drive.
type Found = (u64, Place, Result<(Vec<Backup>, u64), BackupError>);

/// A task that worked can still have found a problem.
#[derive(Default)]
struct Outcome {
    problem: Option<String>,
    folder: Option<String>,
}

type Done = Result<Outcome, BackupError>;

impl Backups {
    /// `scratch` is a folder that nothing else uses.
    pub fn new(
        hub: Arc<Hub>,
        bus: Arc<dyn DeviceBus>,
        store: Arc<Mutex<Store>>,
        scratch: PathBuf,
    ) -> Result<Arc<Self>, StoreError> {
        let (place, ended, computer) = {
            let store = lock(&store);
            let mut ended: BTreeMap<String, BackupEnd> = store.value(ENDED)?.unwrap_or_default();
            ended.retain(|_, end| end.at > now() - REMEMBERED);
            (store.value(PLACE)?, ended, this_computer(&store)?)
        };
        // Whoever starts after this takes them for old and tells nobody again.
        hub.set_backups(BackupsState {
            ended: ended.clone(),
            ..BackupsState::default()
        });
        let inner = Inner {
            place,
            ended,
            ..Inner::default()
        };
        Ok(Arc::new(Self {
            hub,
            bus,
            store,
            scratch,
            inner: Mutex::new(inner),
            open: Mutex::default(),
            closed: AtomicU64::new(0),
            planned: Mutex::default(),
            computer,
            leaving: AtomicBool::new(false),
        }))
    }

    /// Follows the folder and begins what is due, until the service ends.
    pub async fn run(self: Arc<Self>) {
        let mut settings = self.hub.settings_changes();
        loop {
            let backups = self.clone();
            // A drive in the network can take its time.
            let _ = tokio::task::spawn_blocking(move || {
                backups.close_unused();
                backups.look();
                backups.begin_due();
            })
            .await;
            tokio::select! {
                () = tokio::time::sleep(PAUSE) => {}
                Ok(()) = settings.changed() => {}
            }
        }
    }

    /// `false` if a device gets a backup, which may have to be set up anew with only half of it.
    pub fn stop(&self) -> bool {
        match &lock(&self.inner).task {
            Some((task, _)) if task.step == BackupStep::Sending => false,
            Some((_, stop)) => {
                stop.store(true, Ordering::Relaxed);
                true
            }
            None => true,
        }
    }

    /// For the end of the service.
    /// shortcut: a session that ends kills the service after its own time limit, usually 90
    /// seconds. Hold a sleep and shutdown inhibitor if that ever cuts a restore.
    pub async fn stop_and_wait(&self) {
        self.leaving.store(true, Ordering::Relaxed);
        while !self.stop() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// From here on `stop` does nothing. Both look and change under one lock.
    fn begin_sending(&self, stop: &AtomicBool) -> Result<(), BackupError> {
        let mut inner = lock(&self.inner);
        if stop.load(Ordering::Relaxed) {
            return Err(BackupError::Stopped);
        }
        if let Some((task, _)) = &mut inner.task {
            (task.step, task.bytes, task.percent) = (BackupStep::Sending, 0, None);
        }
        self.publish(&inner);
        Ok(())
    }

    pub fn stop_asked(&self) -> Result<(), Failure> {
        self.stop().then_some(()).ok_or_else(|| Failure {
            code: ErrorCode::Busy,
            message: "A restore cannot be stopped. Leave the device connected.".into(),
        })
    }

    /// Uses the folder, or a new one inside if it already holds something else.
    pub fn choose(&self, path: &str) -> Result<(), Failure> {
        let unusable = |reason: String| Failure {
            code: ErrorCode::ArchiveUnavailable,
            message: format!("This folder cannot be used: {reason}."),
        };
        let folder = usable_folder(path).map_err(unusable)?;
        let holds = |at: &Path, name| at.join(name).symlink_metadata().is_ok();
        let allowed = |folder: &Path| {
            if folder.ancestors().any(|at| holds(at, PRIVATE)) {
                return Err(unusable("it belongs to an archive".into()));
            }
            if folder.ancestors().skip(1).any(|at| holds(at, MARKER)) {
                return Err(unusable("it lies inside a folder with backups".into()));
            }
            Ok(())
        };
        allowed(&folder)?;
        let mut entries = std::fs::read_dir(&folder).map_err(|e| unusable(e.to_string()))?;
        let folder = if holds(&folder, MARKER) || entries.next().is_none() {
            folder
        } else {
            let own = folder.join(OWN_FOLDER);
            match std::fs::create_dir(&own) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(unusable(error.to_string()));
                }
                // It can be a link that leads elsewhere.
                _ => usable_folder(&own.to_string_lossy()).map_err(unusable)?,
            }
        };
        allowed(&folder)?;
        let (_, id) = Vault::choose(&folder).map_err(|e| unusable(e.to_string()))?;
        {
            let mut inner = lock(&self.inner);
            if inner.task.is_some() {
                return Err(busy());
            }
            let place = Place { path: folder, id };
            lock(&self.store)
                .set_value(PLACE, &place)
                .map_err(storage)?;
            inner.place = Some(place);
            inner.made = Vec::new();
        }
        self.close();
        self.look();
        Ok(())
    }

    /// Makes a backup of a connected device. It goes on after this returns.
    pub fn start(self: &Arc<Self>, udid: &str, confirmed: bool) -> Result<(), Failure> {
        let facts = self.trusted(udid)?;
        let vault = self.vault()?;
        if !confirmed && let Some(warning) = self.too_small(udid, &facts) {
            return Err(Failure {
                code: ErrorCode::NeedsConfirmation,
                message: warning,
            });
        }
        let about = About {
            device: facts.name.clone(),
            os_version: facts.os_version,
            started: now(),
        };
        let task = task(udid, BackupWork::Make, None);
        let (backups, udid) = (self.clone(), udid.to_owned());
        self.spawn(task, facts.name, move |stop, tell| {
            backups.make(&vault, &udid, &about, stop, tell)
        })
    }

    fn make(
        &self,
        vault: &Vault,
        udid: &str,
        about: &About,
        stop: &AtomicBool,
        tell: Tell,
    ) -> Done {
        let attempt = vault.begin(udid, stop)?;
        let made = self.receive(vault, &attempt, udid, about, stop, tell);
        if made.is_err()
            && let Err(error) = vault.abandon(&attempt)
        {
            // The next one clears it away.
            tracing::warn!(%error, "an unfinished backup could not be removed");
        }
        made?;
        // Only now, so that the last good one stays until there is another.
        let settings = self.hub.settings_changes().borrow().backups;
        if let Some(keep) = settings.keep
            && let Err(error) = vault.keep(&attempt, keep.into())
        {
            tracing::warn!(%error, "old backups could not be removed");
        }
        Ok(Outcome::default())
    }

    fn receive(
        &self,
        vault: &Vault,
        attempt: &Attempt,
        udid: &str,
        about: &About,
        stop: &AtomicBool,
        tell: Tell,
    ) -> Result<Backup, BackupError> {
        tell(BackupStep::Waiting, 0, None);
        let received = |bytes: u64, share: Option<f64>| {
            let percent = share.map(|share| (share * 100.0).clamp(0.0, 100.0) as u8);
            tell(BackupStep::Receiving, bytes, percent);
        };
        let transfer = self.bus.back_up(udid, attempt.root(), &received, stop);
        Handle::current().block_on(transfer)?;
        tell(BackupStep::Checking, 0, None);
        vault.finish(
            attempt,
            about,
            &mut |bytes| tell(BackupStep::Checking, bytes, None),
            stop,
        )
    }

    pub fn check(self: &Arc<Self>, udid: &str, id: &str) -> Result<(), Failure> {
        let vault = self.vault()?;
        let backup = self.known(udid, id)?;
        let mut task = task(udid, BackupWork::Check, Some(id));
        task.step = BackupStep::Checking;
        self.spawn(task, backup.device, move |stop, tell| {
            let mut read = 0_u64;
            let mut progress = |bytes| {
                read += bytes;
                let percent = (read * 100).checked_div(backup.bytes).unwrap_or(100);
                let percent = u8::try_from(percent.min(100)).ok();
                tell(BackupStep::Checking, read, percent);
            };
            let found = vault.check(&backup.udid, &backup.id, &mut progress, stop)?;
            let damaged = found.changed.len() + found.missing.len() + found.unreadable.len();
            Ok(Outcome {
                problem: match damaged {
                    0 => None,
                    1 => Some("One file is missing or damaged.".into()),
                    damaged => Some(format!("{damaged} files are missing or damaged.")),
                },
                folder: None,
            })
        })
    }

    pub fn remove(self: &Arc<Self>, udid: &str, id: &str) -> Result<(), Failure> {
        let vault = self.vault()?;
        let backup = self.known(udid, id)?;
        let task = task(udid, BackupWork::Remove, Some(id));
        self.spawn(task, backup.device, move |stop, _| {
            vault
                .remove(&backup.udid, &backup.id, stop)
                .map(|()| Outcome::default())
        })
    }

    pub fn compare(&self, udid: &str, old: &str, new: &str) -> Result<BackupDifference, Failure> {
        let vault = self.vault()?;
        vault.compare(udid, old, new).map_err(|e| refused(&e))
    }

    pub fn is_encrypted(&self, udid: &str) -> Result<bool, Failure> {
        self.trusted(udid)?;
        let asked = self.bus.encrypts_backups(udid);
        Handle::current().block_on(asked).map_err(|error| Failure {
            code: ErrorCode::DeviceGone,
            message: format!("The device did not say whether it encrypts backups: {error}."),
        })
    }

    /// The password goes to the device and is kept nowhere.
    pub fn protect(
        self: &Arc<Self>,
        udid: &str,
        password: String,
        on: bool,
    ) -> Result<(), Failure> {
        let facts = self.trusted(udid)?;
        if password.is_empty() {
            return Err(Failure {
                code: ErrorCode::BadRequest,
                message: "Enter a password.".into(),
            });
        }
        if self.is_encrypted(udid)? == on {
            return Err(Failure {
                code: ErrorCode::BadRequest,
                message: if on {
                    "Backups of this device already have a password. Remove it first to choose another.".into()
                } else {
                    "Backups of this device have no password.".into()
                },
            });
        }
        let work = if on {
            BackupWork::Protect
        } else {
            BackupWork::Unprotect
        };
        let mut task = task(udid, work, None);
        task.step = BackupStep::Waiting;
        let (backups, udid) = (self.clone(), udid.to_owned());
        self.spawn(task, facts.name, move |_, _| {
            let _ = std::fs::remove_dir_all(&backups.scratch);
            std::fs::create_dir_all(&backups.scratch)?;
            let asked = backups
                .bus
                .protect_backups(&udid, &password, on, &backups.scratch);
            let done = Handle::current().block_on(asked);
            let _ = std::fs::remove_dir_all(&backups.scratch);
            done.map(|()| Outcome::default())
        })
    }

    /// Runs a task on a thread of its own unless another one runs.
    fn spawn(
        self: &Arc<Self>,
        task: BackupTask,
        device: String,
        work: impl FnOnce(&AtomicBool, Tell) -> Done + Send + 'static,
    ) -> Result<(), Failure> {
        let stop = Arc::new(AtomicBool::new(false));
        let (udid, kind) = (task.udid.clone(), task.work);
        {
            let mut inner = lock(&self.inner);
            if inner.task.is_some() {
                return Err(busy());
            }
            inner.ended.remove(&udid);
            if kind == BackupWork::Make {
                inner.tried.insert(udid.clone(), Instant::now());
            }
            inner.task = Some((task, stop.clone()));
            let end = BackupEnd {
                work: kind,
                at: now(),
                device: device.clone(),
                problem: Some(if kind == BackupWork::Restore {
                    UNFINISHED.into()
                } else {
                    "Orchard ended while this was going on.".into()
                }),
                folder: None,
            };
            inner.cut = Some((udid.clone(), end));
            self.remember(&inner);
            self.publish(&inner);
        }
        let backups = self.clone();
        tokio::task::spawn_blocking(move || {
            let told = Mutex::new((None, Instant::now()));
            let tell = |step, bytes, percent| {
                {
                    let mut told = lock(&told);
                    if told.0 == Some(step) && told.1.elapsed() < PROGRESS {
                        return;
                    }
                    *told = (Some(step), Instant::now());
                }
                let mut inner = lock(&backups.inner);
                if let Some((task, _)) = &mut inner.task {
                    (task.step, task.bytes, task.percent) = (step, bytes, percent);
                }
                backups.publish(&inner);
            };
            // A bug in one task must not keep all others from running.
            let run = std::panic::AssertUnwindSafe(|| work(&stop, &tell));
            let problem = |text| Outcome {
                problem: Some(text),
                folder: None,
            };
            let outcome = match std::panic::catch_unwind(run) {
                Ok(Ok(outcome)) => Some(outcome),
                Ok(Err(BackupError::Stopped)) => None,
                Ok(Err(error)) => {
                    tracing::warn!(%error, ?kind, "a task for backups failed");
                    Some(problem(sentence(&error)))
                }
                Err(_) if kind == BackupWork::Restore => Some(problem(format!(
                    "Something went wrong inside the service. {UNFINISHED}"
                ))),
                Err(_) => Some(problem("Something went wrong inside the service.".into())),
            };
            // Before the task ends, so that nobody sees an end without its backup.
            let found = backups.read();
            let mut inner = lock(&backups.inner);
            inner.take(found);
            inner.task = None;
            if let Some(Outcome { problem, folder }) = outcome {
                let end = BackupEnd {
                    work: kind,
                    at: now(),
                    device,
                    problem,
                    folder,
                };
                inner.ended.insert(udid, end);
                inner.cut = None;
            } else if !backups.leaving.load(Ordering::Relaxed) {
                inner.cut = None;
            }
            backups.remember(&inner);
            backups.publish(&inner);
        });
        Ok(())
    }

    /// Begins a backup of the first connected device whose last one is too old.
    fn begin_due(self: &Arc<Self>) {
        let settings = self.hub.settings_changes().borrow().backups;
        let Some(days) = settings.every_days else {
            return;
        };
        let snapshot = self.hub.snapshot();
        let due = {
            let mut inner = lock(&self.inner);
            if inner.task.is_some() || inner.place.is_none() || inner.problem.is_some() {
                return;
            }
            let due = snapshot.connected.iter().find(|device| {
                // The first one is always asked for.
                let last = inner.made.iter().find(|b| b.udid == device.udid);
                let is_old = last.is_some_and(|b| now() - b.started >= i64::from(days) * DAY_MS);
                let waits = inner.tried.get(&device.udid);
                is_old
                    && device.trust == Trust::Trusted
                    && device.facts.is_some()
                    && waits.is_none_or(|at| at.elapsed() >= AGAIN)
            });
            let Some(due) = due else { return };
            inner.tried.insert(due.udid.clone(), Instant::now());
            due
        };
        if let Err(failure) = self.start(&due.udid, false) {
            let device = due.facts.as_ref().map(|f| f.name.clone());
            let end = BackupEnd {
                work: BackupWork::Make,
                at: now(),
                device: device.unwrap_or_default(),
                problem: Some(failure.message),
                folder: None,
            };
            let mut inner = lock(&self.inner);
            inner.ended.insert(due.udid.clone(), end);
            self.remember(&inner);
            self.publish(&inner);
        }
    }

    fn remember(&self, inner: &Inner) {
        let mut ended = inner.ended.clone();
        ended.extend(inner.cut.clone());
        if let Err(error) = lock(&self.store).set_value(ENDED, &ended) {
            tracing::warn!(%error, "how a task for backups ended could not be saved");
        }
    }

    /// For a device that somebody removed from the list. Its backups stay.
    pub fn forget(&self, udid: &str) {
        let mut inner = lock(&self.inner);
        if inner.ended.remove(udid).is_some() {
            self.remember(&inner);
            self.publish(&inner);
        }
    }

    /// Reads the folder again, for example after its drive came back.
    fn look(&self) {
        let found = self.read();
        let mut inner = lock(&self.inner);
        inner.take(found);
        self.publish(&inner);
    }

    /// Without holding the lock, because the drive may not answer.
    fn read(&self) -> Option<Found> {
        let (look, place) = {
            let mut inner = lock(&self.inner);
            inner.looks += 1;
            (inner.looks, inner.place.clone()?)
        };
        let read = || {
            let made = Vault::open(&place.path, &place.id)?.list()?;
            Ok((made, free_bytes(&place.path)?))
        };
        let found = read();
        Some((look, place, found))
    }

    fn publish(&self, inner: &Inner) {
        self.hub.set_backups(BackupsState {
            folder: inner.place.as_ref().map(|place| BackupFolder {
                path: place.path.to_string_lossy().into_owned(),
                free: inner.free,
                problem: inner.problem.clone(),
            }),
            made: inner.made.clone(),
            task: inner.task.as_ref().map(|(task, _)| task.clone()),
            ended: inner.ended.clone(),
        });
    }

    fn vault(&self) -> Result<Vault, Failure> {
        let place = lock(&self.inner).place.clone();
        let place = place.ok_or_else(|| Failure {
            code: ErrorCode::ArchiveUnavailable,
            message: "Choose a folder for backups first.".into(),
        })?;
        let vault = Vault::open(&place.path, &place.id).map_err(|error| refused(&error))?;
        Ok(vault.on(self.computer.clone()))
    }

    fn known(&self, udid: &str, id: &str) -> Result<Backup, Failure> {
        let inner = lock(&self.inner);
        let found = inner.made.iter().find(|b| b.udid == udid && b.id == id);
        found.cloned().ok_or_else(|| refused(&BackupError::Unknown))
    }

    fn trusted(&self, udid: &str) -> Result<Facts, Failure> {
        let snapshot = self.hub.snapshot();
        let device = snapshot.connected.into_iter().find(|d| d.udid == udid);
        let device = device.ok_or_else(|| Failure {
            code: ErrorCode::UnknownDevice,
            message: "That device is not connected.".into(),
        })?;
        let is_trusted = device.trust == Trust::Trusted;
        device.facts.filter(|_| is_trusted).ok_or_else(|| Failure {
            code: ErrorCode::DeviceGone,
            message: "The device has to trust this computer and be unlocked first.".into(),
        })
    }

    /// Only the first backup needs room for everything. How much that is cannot be known
    /// before, but it is never more than what is used on the device.
    fn too_small(&self, udid: &str, facts: &Facts) -> Option<String> {
        let inner = lock(&self.inner);
        if inner.made.iter().any(|b| b.udid == udid) {
            return None;
        }
        let space = space_of(facts)?;
        let used = space.total.saturating_sub(space.free);
        let gb = |bytes: u64| format!("{:.1} GB", bytes as f64 / 1e9);
        (inner.free < used).then(|| {
            format!(
                "Up to {} can be needed, and the drive has {} left. Apps and photos that are in iCloud take less.",
                gb(used),
                gb(inner.free)
            )
        })
    }
}

impl Inner {
    fn take(&mut self, found: Option<Found>) {
        // Another folder may have been chosen meanwhile.
        let is_current =
            |(look, place, _): &Found| Some(place) == self.place.as_ref() && *look > self.seen;
        let Some((look, _, result)) = found.filter(is_current) else {
            return;
        };
        self.seen = look;
        match result {
            Ok((made, free)) => {
                (self.made, self.free, self.problem) = (made, free, None);
            }
            Err(error) => self.problem = Some(sentence(&error)),
        }
    }
}

/// The one backup that somebody looks into.
struct Open {
    udid: String,
    id: String,
    contents: Arc<Contents>,
    about: BackupContents,
    /// What was read of it already, because every page would need it again.
    read: HashMap<PersonalKind, Arc<BackupItems>>,
    messages: Option<Arc<Mutex<Messages>>>,
    used: Instant,
}

/// Longer texts are cut before they are shown.
const LONGEST: usize = 20_000;
/// shortcut: more domains than this are not shown, read them in pages if a device has more.
const DOMAINS: usize = 2_000;

impl Backups {
    /// Opens a backup, or tells about the one that is open already.
    pub fn open(
        &self,
        udid: &str,
        id: &str,
        password: Option<&str>,
    ) -> Result<BackupContents, Failure> {
        let backup = self.known(udid, id)?;
        if password.is_none()
            && let Ok(about) = self.with_open(udid, id, |open| open.about.clone())
        {
            return Ok(about);
        }
        let closed = self.closed.load(Ordering::SeqCst);
        let folder = self.vault()?.folder(udid, id).map_err(|e| refused(&e))?;
        let contents = Contents::open(&folder.join(&backup.udid), password).map_err(unreadable)?;
        let mut domains = contents.domains().map_err(unreadable)?;
        domains.truncate(DOMAINS);
        let mut apps = contents.apps.clone();
        apps.sort_unstable();
        apps.truncate(DOMAINS);
        let about = BackupContents {
            kinds: personal::kinds(&contents).map_err(unreadable)?,
            apps,
            domains,
        };
        let mut open = lock(&self.open);
        // Nobody waits for it any more.
        if self.closed.load(Ordering::SeqCst) != closed {
            return Err(was_closed());
        }
        *open = Some(Open {
            udid: udid.into(),
            id: id.into(),
            contents: Arc::new(contents),
            about: about.clone(),
            read: HashMap::new(),
            messages: None,
            used: Instant::now(),
        });
        Ok(about)
    }

    pub fn close(&self) {
        let mut open = lock(&self.open);
        self.closed.fetch_add(1, Ordering::SeqCst);
        *open = None;
        drop(open);
        *lock(&self.planned) = None;
    }

    fn close_unused(&self) {
        lock(&self.open).take_if(|open| open.used.elapsed() >= UNUSED);
        lock(&self.planned).take_if(|plan| plan.at.elapsed() >= UNUSED);
    }

    fn with_open<T>(
        &self,
        udid: &str,
        id: &str,
        use_it: impl FnOnce(&mut Open) -> T,
    ) -> Result<T, Failure> {
        let mut open = lock(&self.open);
        let wanted = open.as_mut().filter(|o| o.udid == udid && o.id == id);
        let open = wanted.ok_or_else(was_closed)?;
        open.used = Instant::now();
        Ok(use_it(open))
    }

    pub fn items(
        &self,
        udid: &str,
        id: &str,
        of: &ItemsOf,
        offset: usize,
        limit: usize,
    ) -> Result<BackupPage, Failure> {
        self.known(udid, id)?;
        let contents = self.with_open(udid, id, |open| open.contents.clone())?;
        let (items, more) = match of {
            ItemsOf::Personal { kind } => {
                let all = self.read_kind(udid, id, &contents, *kind)?;
                part(&all, offset, limit)
            }
            ItemsOf::Chat { chat } => {
                let messages = self.messages(udid, id, &contents)?;
                let limit = limit.min(500);
                let found = lock(&messages).messages(*chat, offset, limit + 1);
                let (found, more) = page(found.map_err(unreadable)?.into_iter().map(cut), limit);
                (BackupItems::Messages(found), more)
            }
            ItemsOf::Folder { domain, path } => {
                let limit = limit.min(500);
                let found = contents.folder(domain, path, offset, limit);
                let (found, more) = found.map_err(unreadable)?;
                let count = found.len();
                let files = found.into_iter().map(|stored| StoredFile {
                    name: stored.path.rsplit('/').next().unwrap_or_default().into(),
                    kind: stored.kind,
                    size: stored.size,
                    modified: stored.modified,
                });
                let (files, left) = page(files, count);
                (BackupItems::Files(files), more || left)
            }
        };
        Ok(BackupPage { items, more })
    }

    /// Without holding the lock while it reads, because a large list takes a while.
    fn read_kind(
        &self,
        udid: &str,
        id: &str,
        contents: &Contents,
        kind: PersonalKind,
    ) -> Result<Arc<BackupItems>, Failure> {
        if let Some(known) = self.with_open(udid, id, |open| open.read.get(&kind).cloned())? {
            return Ok(known);
        }
        let read = match kind {
            PersonalKind::Contacts => personal::contacts(contents).map(BackupItems::Contacts),
            PersonalKind::Events => personal::events(contents).map(BackupItems::Events),
            PersonalKind::Calls => personal::calls(contents).map(BackupItems::Calls),
            PersonalKind::Memos => personal::memos(contents).map(BackupItems::Memos),
            PersonalKind::Notes => personal::notes(contents).map(BackupItems::Notes),
            PersonalKind::Messages => {
                let messages = self.messages(udid, id, contents)?;
                let chats = lock(&messages).chats();
                chats.map(BackupItems::Chats)
            }
        };
        let read = Arc::new(read.map_err(unreadable)?);
        self.with_open(udid, id, |open| open.read.insert(kind, read.clone()))?;
        Ok(read)
    }

    fn messages(
        &self,
        udid: &str,
        id: &str,
        contents: &Contents,
    ) -> Result<Arc<Mutex<Messages>>, Failure> {
        if let Some(open) = self.with_open(udid, id, |open| open.messages.clone())? {
            return Ok(open);
        }
        let messages = Messages::open(contents).map_err(unreadable)?;
        let messages = Arc::new(Mutex::new(messages));
        self.with_open(udid, id, |open| open.messages = Some(messages.clone()))?;
        Ok(messages)
    }

    /// Copies something into a new folder. It goes on after this returns.
    pub fn extract(
        self: &Arc<Self>,
        udid: &str,
        id: &str,
        wanted: Wanted,
        folder: &str,
    ) -> Result<(), Failure> {
        let backup = self.known(udid, id)?;
        let contents = self.with_open(udid, id, |open| open.contents.clone())?;
        let to = usable_folder(folder).map_err(|reason| Failure {
            code: ErrorCode::ArchiveUnavailable,
            message: format!("This folder cannot be used: {reason}."),
        })?;
        let made = chrono::DateTime::from_timestamp_millis(backup.started).unwrap_or_default();
        let made = made.with_timezone(&chrono::Local).format("%Y-%m-%d");
        let name = format!("{} {made}", backup.device);
        let task = task(udid, BackupWork::Extract, Some(id));
        self.spawn(task, backup.device, move |stop, tell| {
            let extraction = match Extraction::begin(&contents, &wanted, &to, &name) {
                Ok(extraction) => extraction,
                Err(error) => return failed(&error, None),
            };
            let folder = extraction.folder().to_string_lossy().into_owned();
            let (bytes, mut read) = (extraction.bytes, 0_u64);
            let mut progress = |more| {
                read += more;
                let percent = (read * 100).checked_div(bytes).unwrap_or(100).min(100);
                tell(BackupStep::Receiving, read, u8::try_from(percent).ok());
            };
            match extraction.run(&contents, &mut progress, stop) {
                Ok(done) => Ok(Outcome {
                    problem: match done.missing {
                        0 => None,
                        1 => Some("One item could not be read and was left out.".into()),
                        n => Some(format!("{n} items could not be read and were left out.")),
                    },
                    folder: Some(folder),
                }),
                Err(error) => failed(&error, Some(folder)),
            }
        })
    }
}

const UNFINISHED: &str = "The restore did not finish. Look at the device before you try again.";

/// What a device reads. It goes away however the restore ends.
struct Copy<'a>(&'a Vault, Attempt);

impl Drop for Copy<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.0.abandon(&self.1) {
            // The next backup clears it away.
            tracing::warn!(%error, "the copy for a restore could not be removed");
        }
    }
}

/// A restore that somebody looked at and has not confirmed yet. Nothing else can begin one.
struct Planned {
    token: String,
    target: String,
    backup: Backup,
    model: Option<String>,
    password: Option<String>,
    at: Instant,
}

impl Backups {
    /// Changes nothing. Takes seconds if there is a password.
    pub fn plan_restore(
        &self,
        target: &str,
        udid: &str,
        id: &str,
        password: Option<String>,
    ) -> Result<RestorePlan, Failure> {
        let closed = self.closed.load(Ordering::SeqCst);
        let backup = self.known(udid, id)?;
        let (link, facts) = self.ready(target)?;
        let folder = self.vault()?.folder(udid, id).map_err(|e| refused(&e))?;
        let folder = folder.join(udid);
        // Also finds out whether the password is right, before the device is asked anything.
        drop(Contents::open(&folder, password.as_deref()).map_err(unreadable)?);
        let model = std::fs::read(folder.join("Info.plist")).ok();
        let model = model.and_then(|text| restore::model_in(&text));
        let (problems, warnings) = restore::judge(&backup, model.as_deref(), target, link, &facts);
        let token = problems
            .is_empty()
            .then(|| uuid::Uuid::new_v4().to_string());
        let mut planned = lock(&self.planned);
        // The folder can be another one now, or nobody waits for this any more.
        if self.closed.load(Ordering::SeqCst) != closed {
            return Err(was_closed());
        }
        *planned = token.clone().map(|token| Planned {
            token,
            target: target.into(),
            backup: backup.clone(),
            model,
            password: password.filter(|_| backup.encrypted),
            at: Instant::now(),
        });
        Ok(RestorePlan {
            token,
            device: facts.name,
            model: facts.product_type,
            masked_id: mask(target),
            backup,
            problems,
            warnings,
        })
    }

    /// Every plan is good for one attempt only.
    pub fn restore(self: &Arc<Self>, token: &str, name: &str) -> Result<(), Failure> {
        let refuse = |message: String| Failure {
            code: ErrorCode::NeedsConfirmation,
            message,
        };
        let planned = lock(&self.planned).take();
        let planned = planned
            .filter(|plan| plan.token == token && plan.at.elapsed() < UNUSED)
            .ok_or_else(|| refuse("Look at the restore again before you begin it.".into()))?;
        let (link, facts) = self.ready(&planned.target)?;
        if name.trim() != facts.name.trim() {
            return Err(refuse("That is not the name of the device.".into()));
        }
        // It can have been changed or unplugged since.
        let Planned {
            target,
            backup,
            model,
            password,
            ..
        } = planned;
        let (problems, _) = restore::judge(&backup, model.as_deref(), &target, link, &facts);
        if let Some(problem) = problems.into_iter().next() {
            return Err(refuse(problem));
        }
        let vault = self.vault()?;
        let mut task = task(&target, BackupWork::Restore, Some(&backup.id));
        task.step = BackupStep::Checking;
        let backups = self.clone();
        self.spawn(task, facts.name, move |stop, tell| {
            let mut read = 0_u64;
            let mut progress = |bytes| {
                read += bytes;
                let percent = (read * 100).checked_div(backup.bytes).unwrap_or(100);
                tell(
                    BackupStep::Checking,
                    read,
                    u8::try_from(percent.min(100)).ok(),
                );
            };
            let found = vault.check(&backup.udid, &backup.id, &mut progress, stop)?;
            let damaged = found.changed.len() + found.missing.len() + found.unreadable.len();
            // The list of its files can be cut short as well.
            if damaged > 0 || found.checked != backup.files {
                return Err(BackupError::Incomplete(
                    "files are missing or damaged, so nothing was sent to the device",
                ));
            }
            let copy = Copy(&vault, vault.stage(&backup.udid, &backup.id, stop)?);
            // Reading everything took a while.
            let problem = match backups.ready(&target) {
                Ok((link, facts)) => {
                    let judged = restore::judge(&backup, model.as_deref(), &target, link, &facts);
                    judged.0.into_iter().next()
                }
                Err(failure) => Some(failure.message),
            };
            if let Some(problem) = problem {
                return Ok(Outcome {
                    problem: Some(format!("{problem} Nothing was sent to the device.")),
                    folder: None,
                });
            }
            backups.begin_sending(stop)?;
            let sent = |bytes: u64, share: Option<f64>| {
                let percent = share.map(|share| (share * 100.0).clamp(0.0, 100.0) as u8);
                tell(BackupStep::Sending, bytes, percent);
            };
            let password = password.as_deref();
            let bus = &backups.bus;
            let sending = bus.restore(&target, copy.1.root(), &backup.udid, password, &sent, stop);
            let done = Handle::current().block_on(sending);
            Ok(Outcome {
                problem: done
                    .err()
                    .map(|error| format!("{} {UNFINISHED}", sentence(&error))),
                folder: None,
            })
        })
    }

    /// How a device is connected and what it says about itself.
    fn ready(&self, udid: &str) -> Result<(Link, Facts), Failure> {
        let facts = self.trusted(udid)?;
        let connected = self.hub.snapshot().connected;
        let link = connected.iter().find(|d| d.udid == udid).map(|d| d.link);
        // Gone since the line above.
        Ok((link.unwrap_or(Link::Network), facts))
    }
}

fn failed(error: &ExtractError, folder: Option<String>) -> Done {
    if matches!(error, ExtractError::Contents(ContentsError::Stopped)) {
        return Err(BackupError::Stopped);
    }
    Ok(Outcome {
        problem: Some(sentence(error)),
        folder,
    })
}

fn was_closed() -> Failure {
    Failure {
        code: ErrorCode::NeedsPassword,
        message: "The backup was closed. Open it again.".into(),
    }
}

fn unreadable(error: ContentsError) -> Failure {
    Failure {
        code: match error {
            ContentsError::NeedsPassword => ErrorCode::NeedsPassword,
            ContentsError::WrongPassword => ErrorCode::WrongPassword,
            _ => ErrorCode::ArchiveUnavailable,
        },
        message: sentence(&error),
    }
}

/// Makes one item short enough to be shown.
trait Cut {
    fn texts(&mut self) -> Vec<&mut String>;
}

fn cut<T: Cut>(mut item: T) -> T {
    for text in item.texts() {
        if let Some((end, _)) = text.char_indices().nth(LONGEST) {
            text.truncate(end);
            text.push('…');
        }
    }
    item
}

impl Cut for personal::Contact {
    fn texts(&mut self) -> Vec<&mut String> {
        vec![&mut self.note]
    }
}

impl Cut for personal::Event {
    fn texts(&mut self) -> Vec<&mut String> {
        vec![&mut self.note]
    }
}

impl Cut for personal::Message {
    fn texts(&mut self) -> Vec<&mut String> {
        vec![&mut self.text]
    }
}

impl Cut for personal::Note {
    fn texts(&mut self) -> Vec<&mut String> {
        self.text.iter_mut().collect()
    }
}

impl Cut for personal::Call {
    fn texts(&mut self) -> Vec<&mut String> {
        Vec::new()
    }
}

impl Cut for personal::Chat {
    fn texts(&mut self) -> Vec<&mut String> {
        Vec::new()
    }
}

impl Cut for personal::Memo {
    fn texts(&mut self) -> Vec<&mut String> {
        Vec::new()
    }
}

fn part(all: &BackupItems, offset: usize, limit: usize) -> (BackupItems, bool) {
    fn of<T: Cut + Clone + Serialize>(all: &[T], offset: usize, limit: usize) -> (Vec<T>, bool) {
        page(all.iter().skip(offset).cloned().map(cut), limit)
    }
    macro_rules! parts {
        ($($kind:ident),*) => {
            match all {
                $(BackupItems::$kind(all) => {
                    let (found, more) = of(all, offset, limit);
                    (BackupItems::$kind(found), more)
                })*
                // Read from the backup in pages instead.
                BackupItems::Messages(_) | BackupItems::Files(_) => {
                    (BackupItems::Files(Vec::new()), false)
                }
            }
        };
    }
    parts!(Contacts, Events, Calls, Chats, Memos, Notes)
}

fn task(udid: &str, work: BackupWork, backup: Option<&str>) -> BackupTask {
    BackupTask {
        udid: udid.into(),
        work,
        backup: backup.map(str::to_owned),
        step: BackupStep::Preparing,
        bytes: 0,
        percent: None,
    }
}

fn busy() -> Failure {
    Failure {
        code: ErrorCode::Busy,
        message: "Something else is being done with backups. Wait for it, or stop it.".into(),
    }
}

/// The number stays, also if the computer gets another name.
fn this_computer(store: &Store) -> Result<Computer, StoreError> {
    let id = match store.value(COMPUTER)? {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().simple().to_string();
            store.set_value(COMPUTER, &id)?;
            id
        }
    };
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    Ok(Computer {
        id,
        name: name.trim().into(),
    })
}

fn refused(error: &BackupError) -> Failure {
    Failure {
        code: ErrorCode::ArchiveUnavailable,
        message: sentence(error),
    }
}

fn sentence(error: &dyn std::fmt::Display) -> String {
    let text = error.to_string();
    let mut letters = text.chars();
    let first = letters.next().map(|c| c.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), letters.as_str())
}
