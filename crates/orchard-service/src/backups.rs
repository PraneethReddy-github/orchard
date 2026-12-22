//! Makes and looks after device backups, one task at a time.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orchard_core::archive::PRIVATE;
use orchard_core::backup::{
    About, Attempt, Backup, BackupDifference, BackupError, MARKER, Vault, free_bytes,
};
use orchard_core::device::{DeviceBus, Facts, Trust};
use orchard_core::protocol::{
    BackupEnd, BackupFolder, BackupStep, BackupTask, BackupWork, BackupsState, ErrorCode, Failure,
};
use orchard_core::store::{Store, StoreError};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;

use crate::hub::{Hub, lock, now, space_of, storage};
use crate::importer::usable_folder;

/// Between looks at the folder and at what is due.
const PAUSE: Duration = Duration::from_secs(60);
/// A backup that failed by itself is not tried again before this, because every attempt can
/// make the device ask for its passcode.
const AGAIN: Duration = Duration::from_secs(6 * 60 * 60);
const PROGRESS: Duration = Duration::from_millis(250);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Where the chosen folder is kept in the store.
const PLACE: &str = "backup_folder";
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
    /// When a backup of a device was last begun, however it ended.
    tried: HashMap<String, Instant>,
}

pub struct Backups {
    hub: Arc<Hub>,
    bus: Arc<dyn DeviceBus>,
    store: Arc<Mutex<Store>>,
    scratch: PathBuf,
    inner: Mutex<Inner>,
}

/// Tells how far a task is.
type Tell<'a> = &'a (dyn Fn(BackupStep, u64, Option<u8>) + Send + Sync);

/// The number of a look, the folder, the backups in it and what is free on its drive.
type Found = (u64, Place, Result<(Vec<Backup>, u64), BackupError>);

/// A task that worked can still have found a problem.
type Done = Result<Option<String>, BackupError>;

impl Backups {
    /// `scratch` is a folder that nothing else uses.
    pub fn new(
        hub: Arc<Hub>,
        bus: Arc<dyn DeviceBus>,
        store: Arc<Mutex<Store>>,
        scratch: PathBuf,
    ) -> Result<Arc<Self>, StoreError> {
        let place = lock(&store).value(PLACE)?;
        let inner = Inner {
            place,
            ..Inner::default()
        };
        Ok(Arc::new(Self {
            hub,
            bus,
            store,
            scratch,
            inner: Mutex::new(inner),
        }))
    }

    /// Follows the folder and begins what is due, until the service ends.
    pub async fn run(self: Arc<Self>) {
        let mut settings = self.hub.settings_changes();
        loop {
            let backups = self.clone();
            // A drive in the network can take its time.
            let _ = tokio::task::spawn_blocking(move || {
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

    pub fn stop(&self) {
        if let Some((_, stop)) = &lock(&self.inner).task {
            stop.store(true, Ordering::Relaxed);
        }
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
            && let Err(error) = vault.keep(udid, keep.into())
        {
            tracing::warn!(%error, "old backups could not be removed");
        }
        Ok(None)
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
            Ok(match damaged {
                0 => None,
                1 => Some("One file is missing or damaged.".into()),
                damaged => Some(format!("{damaged} files are missing or damaged.")),
            })
        })
    }

    pub fn remove(self: &Arc<Self>, udid: &str, id: &str) -> Result<(), Failure> {
        let vault = self.vault()?;
        let backup = self.known(udid, id)?;
        let task = task(udid, BackupWork::Remove, Some(id));
        self.spawn(task, backup.device, move |_, _| {
            vault.remove(&backup.udid, &backup.id).map(|()| None)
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
            done.map(|()| None)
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
            let problem = match std::panic::catch_unwind(run) {
                Ok(Ok(problem)) => Some(problem),
                Ok(Err(BackupError::Stopped)) => None,
                Ok(Err(error)) => {
                    tracing::warn!(%error, ?kind, "a task for backups failed");
                    Some(Some(sentence(&error)))
                }
                Err(_) => Some(Some("Something went wrong inside the service.".into())),
            };
            // Before the task ends, so that nobody sees an end without its backup.
            let found = backups.read();
            let mut inner = lock(&backups.inner);
            inner.take(found);
            inner.task = None;
            if let Some(problem) = problem {
                let end = BackupEnd {
                    work: kind,
                    at: now(),
                    device,
                    problem,
                };
                inner.ended.insert(udid, end);
            }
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
            };
            let mut inner = lock(&self.inner);
            inner.ended.insert(due.udid.clone(), end);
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
        Vault::open(&place.path, &place.id).map_err(|error| refused(&error))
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

fn refused(error: &BackupError) -> Failure {
    Failure {
        code: ErrorCode::ArchiveUnavailable,
        message: sentence(error),
    }
}

fn sentence(error: &BackupError) -> String {
    let text = error.to_string();
    let mut letters = text.chars();
    let first = letters.next().map(|c| c.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), letters.as_str())
}
