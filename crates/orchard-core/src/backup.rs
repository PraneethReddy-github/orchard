//! Device backups on a drive. Every finished backup is a folder of its own that is never
//! changed again, in the layout that other backup programs read:
//!
//! ```text
//! <vault>/<device>/<time>/<device>/Manifest.plist …   what the device sent
//! <vault>/<device>/<time>/backup.json                 what is known about it
//! <vault>/<device>/<time>/files.jsonl                 size and SHA-256 of every file
//! ```
//!
//! A new one begins as hard links to the files of the last one, so the device only sends what
//! changed. Whoever writes into it must replace files and never write into an existing one.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, DirBuilder, DirBuilderExt, File, MetadataExt, OpenOptions};
use chrono::{DateTime, Local, TimeZone};
use rusqlite::{Connection, OpenFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::claim::{Claim, Computer, Pace};
use crate::contents::property_list;
use crate::copy::{CopyError, hash_in};
use crate::replica::sync_dir;

/// Says that a folder is for backups, and which one it is. Without it, the empty place of a
/// drive that is not connected would look like a folder without backups.
pub const MARKER: &str = ".orchard-backups";
const INFO: &str = "backup.json";
const FILES: &str = "files.jsonl";
/// What is not finished. Never listed and never the base of another one.
const PARTIAL: &str = ".partial-";
/// What is being removed, so that half of a backup never looks like one.
const REMOVING: &str = ".removing-";
const STAMP: &str = "%Y-%m-%d %H.%M.%S";

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("the backup folder cannot be used: {0}")]
    Io(#[from] io::Error),
    #[error("its drive may not be connected, because the folder is not the one that was chosen")]
    OtherFolder,
    #[error("this device has an identifier that cannot be a folder name")]
    Device,
    #[error("the backup is incomplete: {0}")]
    Incomplete(&'static str),
    #[error("this backup is not in the folder any more")]
    Unknown,
    #[error("the newest good backup of a device is never removed")]
    Newest,
    #[error("the device is no longer connected")]
    Gone,
    #[error("the device did not send anything for a long time")]
    Silent,
    #[error("the device refused: {0}")]
    Refused(String),
    #[error("the computer “{0}” is changing the backups of this device right now")]
    InUse(String),
    #[error("another computer took over the backups of this device meanwhile")]
    TakenOver,
    #[error("stopped")]
    Stopped,
}

impl From<Errno> for BackupError {
    fn from(error: Errno) -> Self {
        Self::Io(error.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Backup {
    /// The name of its folder, unique for the device.
    pub id: String,
    pub udid: String,
    pub device: String,
    pub os_version: String,
    /// Unix milliseconds.
    pub started: i64,
    pub finished: i64,
    pub encrypted: bool,
    pub files: u64,
    pub bytes: u64,
    /// What this one needs on the drive beyond the one before it.
    pub new_bytes: u64,
    /// Files that the device lists and did not send. Absent when the list is encrypted.
    pub absent: Option<u64>,
    /// What the last check of all its files found.
    #[serde(default)]
    pub checked: Option<Checked>,
    /// The one that made it. Older ones do not say.
    #[serde(default)]
    pub computer: Option<Computer>,
}

impl Backup {
    fn is_damaged(&self) -> bool {
        self.checked.is_some_and(|checked| checked.damaged > 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export, rename = "BackupChecked"))]
pub struct Checked {
    /// Unix milliseconds.
    pub at: i64,
    /// Files that are missing, unreadable or not what the device sent.
    pub damaged: u64,
}

/// How a later backup differs from an earlier one, by the files as they are stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupDifference {
    pub added: u64,
    pub added_bytes: u64,
    pub changed: u64,
    /// Size of the changed files in the later one.
    pub changed_bytes: u64,
    pub removed: u64,
    pub removed_bytes: u64,
    pub same: u64,
}

/// What the device said about itself when the backup began.
#[derive(Debug, Clone)]
pub struct About {
    pub device: String,
    pub os_version: String,
    pub started: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupCheck {
    pub checked: u64,
    pub changed: Vec<String>,
    pub missing: Vec<String>,
    pub unreadable: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Known {
    path: String,
    size: u64,
    sha256: String,
}

/// A folder with the backups of any number of devices.
pub struct Vault {
    root: Dir,
    path: PathBuf,
    computer: Computer,
    pace: Pace,
}

/// A backup that is being made. Dropping it leaves its folder, which `begin` removes later.
pub struct Attempt {
    udid: String,
    name: String,
    root: PathBuf,
    base: Option<String>,
    /// Until this is dropped, no other computer changes the backups of the device.
    claim: Claim,
}

impl Attempt {
    /// The folder that holds the folder of the device.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the device only has to send what changed.
    pub fn is_incremental(&self) -> bool {
        self.base.is_some()
    }
}

impl Vault {
    /// Uses a folder for backups from now on, and tells how to recognize it.
    pub fn choose(path: &Path) -> Result<(Self, String), BackupError> {
        let vault = Self::at(path)?;
        if let Some(id) = vault.id()? {
            return Ok((vault, id));
        }
        let id = format!("{:016x}{:016x}", unique(), unique());
        let mut options = OpenOptions::new();
        let mut file = vault
            .root
            .open_with(MARKER, options.write(true).create_new(true))?;
        file.write_all(id.as_bytes())?;
        file.sync_all()?;
        sync_dir(&vault.root)?;
        Ok((vault, id))
    }

    /// Opens a folder only if it is still the one that was chosen.
    pub fn open(path: &Path, id: &str) -> Result<Self, BackupError> {
        let vault = Self::at(path)?;
        if vault.id()?.as_deref() == Some(id) {
            Ok(vault)
        } else {
            Err(BackupError::OtherFolder)
        }
    }

    fn at(path: &Path) -> Result<Self, BackupError> {
        Ok(Self {
            root: Dir::open_ambient_dir(path, ambient_authority())?,
            path: path.to_owned(),
            computer: Computer::default(),
            pace: Pace::default(),
        })
    }

    /// Several computers can share a folder. Each of them says who it is.
    #[must_use]
    pub fn on(self, computer: Computer) -> Self {
        Self { computer, ..self }
    }

    fn claim(&self, device: &Dir, stop: &AtomicBool) -> Result<Claim, BackupError> {
        Claim::take(device, &self.computer, self.pace, stop)
    }

    fn id(&self) -> Result<Option<String>, BackupError> {
        match self.root.read_to_string(MARKER) {
            Ok(id) if id.len() == 32 => Ok(Some(id)),
            Ok(_) => Err(BackupError::OtherFolder),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Finished backups, newest first.
    pub fn list(&self) -> Result<Vec<Backup>, BackupError> {
        let mut found = Vec::new();
        for entry in self.root.entries()? {
            let entry = entry?;
            let Some(udid) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if is_device(&udid) && entry.file_type()?.is_dir() {
                found.extend(backups_in(&entry.open_dir()?, &udid)?);
            }
        }
        found.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| b.id.cmp(&a.id)));
        Ok(found)
    }

    /// Prepares the next backup of a device from its last one, and removes what earlier
    /// attempts left. The last one stays as it is, whatever happens to the new one.
    pub fn begin(&self, udid: &str, stop: &AtomicBool) -> Result<Attempt, BackupError> {
        if !is_device(udid) {
            return Err(BackupError::Device);
        }
        private_dir(&self.root, udid)?;
        let device = self.root.open_dir(udid)?;
        let claim = self.claim(&device, stop)?;
        sweep(&device)?;
        let name = format!("{PARTIAL}{:016x}", unique());
        let base = match prepare(&device, &name, udid, stop) {
            Ok(base) => base,
            Err(error) => {
                // Without links it can hold a lot already.
                let _ = device.remove_dir_all(&name);
                return Err(error);
            }
        };
        Ok(Attempt {
            root: self.path.join(udid).join(&name),
            udid: udid.into(),
            name,
            base,
            claim,
        })
    }

    /// A copy of a backup that a device may read and even change while it is restored. The
    /// backup itself stays as it is. Remove it with `abandon`.
    pub fn stage(&self, udid: &str, id: &str, stop: &AtomicBool) -> Result<Attempt, BackupError> {
        let folder = self.backup(udid, id)?;
        let device = self.root.open_dir(udid)?;
        let claim = self.claim(&device, stop)?;
        sweep(&device)?;
        let name = format!("{PARTIAL}{:016x}", unique());
        private_dir(&device, &name)?;
        let linked = || {
            let new = device.open_dir(&name)?;
            private_dir(&new, udid)?;
            let known = records(&folder)?;
            let (from, to) = (folder.open_dir(udid)?, new.open_dir(udid)?);
            match from.hard_link("Manifest.plist", &to, "Manifest.plist") {
                Ok(()) => to.remove_file("Manifest.plist")?,
                Err(error) if cannot_link(&error) => {
                    // All of it is copied then.
                    let needed: u64 = known.values().map(|known| known.size).sum();
                    if free_bytes(&self.path)? < needed {
                        return Err(BackupError::Io(io::ErrorKind::StorageFull.into()));
                    }
                }
                Err(error) => return Err(error.into()),
            }
            link_all(&from, &to, &known, stop)
        };
        let failed = match linked() {
            Ok(true) => {
                return Ok(Attempt {
                    root: self.path.join(udid).join(&name),
                    udid: udid.into(),
                    name,
                    base: None,
                    claim,
                });
            }
            Ok(false) => BackupError::Incomplete("one of its files is missing or damaged"),
            Err(error) => error,
        };
        let _ = device.remove_dir_all(&name);
        Err(failed)
    }

    /// Checks what arrived, records it, and only then gives it its name.
    pub fn finish(
        &self,
        attempt: &Attempt,
        about: &About,
        progress: &mut dyn FnMut(u64),
        stop: &AtomicBool,
    ) -> Result<Backup, BackupError> {
        let Attempt { udid, name, .. } = attempt;
        let device = self.root.open_dir(udid)?;
        let new = device.open_dir(name)?;
        let data = new.open_dir(udid)?;
        let encrypted = structure(&data)?;
        let base = match &attempt.base {
            Some(base) => {
                let folder = device.open_dir(base)?;
                Some((records(&folder)?, folder.open_dir(udid)?))
            }
            None => None,
        };
        // It began with the status of the last one, which says that that one is finished.
        if let Some((_, old)) = &base
            && old.read("Status.plist").ok() == Some(data.read("Status.plist")?)
        {
            return Err(BackupError::Incomplete("the device did not finish it"));
        }
        let list = fresh(&new, FILES)?;
        // Only what is on the drive already can be read back from it.
        rustix::fs::syncfs(&list)?;
        let mut list = BufWriter::new(list);
        let (mut files, mut bytes, mut new_bytes) = (0, 0, 0);
        for path in all_files(&data)? {
            let meta = data.metadata(&path)?;
            // The same file as in the last backup was read when that one was made.
            let before = base.as_ref().and_then(|(known, folder)| {
                let old = folder.metadata(&path).ok()?;
                let is_same = (old.dev(), old.ino()) == (meta.dev(), meta.ino());
                is_same.then(|| known.get(&path)).flatten()
            });
            let sha256 = if let Some(before) = before {
                before.sha256.clone()
            } else {
                new_bytes += meta.len();
                let hash = hash(&data, &path, meta.len(), stop)?;
                hash.ok_or(BackupError::Incomplete("a file changed after it arrived"))?
            };
            files += 1;
            bytes += meta.len();
            progress(bytes);
            let known = Known {
                path,
                size: meta.len(),
                sha256,
            };
            serde_json::to_writer(&mut list, &known).map_err(io::Error::from)?;
            list.write_all(b"\n")?;
        }
        let list = list.into_inner().map_err(io::IntoInnerError::into_error)?;
        list.sync_all()?;
        let absent = if encrypted {
            None
        } else {
            Some(absent(&self.path.join(udid).join(name).join(udid), &data)?)
        };
        let mut backup = Backup {
            id: String::new(),
            udid: udid.clone(),
            device: about.device.clone(),
            os_version: about.os_version.clone(),
            started: about.started,
            finished: Local::now().timestamp_millis(),
            encrypted,
            files,
            bytes,
            new_bytes,
            absent,
            checked: None,
            computer: Some(self.computer.clone()),
        };
        let time: DateTime<Local> = Local
            .timestamp_millis_opt(about.started)
            .single()
            .unwrap_or_else(Local::now);
        let stamp = time.format(STAMP).to_string();
        for number in 0..1000 {
            backup.id = match number {
                0 => stamp.clone(),
                number => format!("{stamp} ({number})"),
            };
            if device.symlink_metadata(&backup.id).is_ok() {
                continue;
            }
            let mut info = fresh(&new, INFO)?;
            serde_json::to_writer_pretty(&mut info, &backup).map_err(io::Error::from)?;
            // Everything reaches the drive before the name says that it is complete.
            rustix::fs::syncfs(&info)?;
            attempt.claim.check()?;
            device.rename(name, &device, &backup.id)?;
            sync_dir(&device)?;
            return Ok(backup);
        }
        Err(BackupError::Io(io::ErrorKind::AlreadyExists.into()))
    }

    /// Removes one that did not finish.
    pub fn abandon(&self, attempt: &Attempt) -> Result<(), BackupError> {
        let device = self.root.open_dir(&attempt.udid)?;
        Ok(device.remove_dir_all(&attempt.name)?)
    }

    /// Reads every file again, compares it with what was recorded and notes the result.
    pub fn check(
        &self,
        udid: &str,
        id: &str,
        progress: &mut dyn FnMut(u64),
        stop: &AtomicBool,
    ) -> Result<BackupCheck, BackupError> {
        let folder = self.backup(udid, id)?;
        let data = folder.open_dir(udid)?;
        let mut result = BackupCheck::default();
        let at = Local::now().timestamp_millis();
        let mut known: Vec<Known> = match records(&folder) {
            Ok(known) => known.into_values().collect(),
            // Nothing can be said about any file without them.
            Err(_) => {
                note(&folder, at, 1)?;
                result.unreadable.push(FILES.into());
                return Ok(result);
            }
        };
        known.sort_by(|a, b| a.path.cmp(&b.path));
        for known in known {
            match hash(&data, &known.path, known.size, stop) {
                Ok(Some(sha256)) if sha256 == known.sha256 => {}
                Ok(_) => result.changed.push(known.path),
                Err(BackupError::Stopped) => return Err(BackupError::Stopped),
                Err(BackupError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    result.missing.push(known.path);
                }
                Err(_) => result.unreadable.push(known.path),
            }
            result.checked += 1;
            progress(known.size);
        }
        let count = result.changed.len() + result.missing.len() + result.unreadable.len();
        note(&folder, at, count as u64)?;
        // Backups share the files that did not change, and so the damage to them.
        let damaged: HashSet<(u64, u64)> = result
            .changed
            .iter()
            .chain(&result.unreadable)
            .filter_map(|path| data.metadata(path).ok())
            .map(|meta| (meta.dev(), meta.ino()))
            .collect();
        let device = self.root.open_dir(udid)?;
        for other in backups_in(&device, udid)? {
            if damaged.is_empty() || other.id == id {
                continue;
            }
            let Ok(folder) = device.open_dir(&other.id) else {
                continue;
            };
            let shares = |data: &Dir, path: &String| {
                let meta = data.metadata(path);
                meta.is_ok_and(|meta| damaged.contains(&(meta.dev(), meta.ino())))
            };
            let paths = folder
                .open_dir(udid)
                .map_err(BackupError::from)
                .and_then(|data| Ok((all_files(&data)?, data)));
            // What cannot be listed is damaged as well.
            let shared = paths.map_or(1, |(paths, data)| {
                paths.iter().filter(|path| shares(&data, path)).count()
            });
            if shared > 0 {
                // The result for the backup that was asked for counts in any case.
                let _ = note(&folder, at, shared as u64);
            }
        }
        Ok(result)
    }

    /// Compares two backups of a device by their records, without reading the files.
    pub fn compare(
        &self,
        udid: &str,
        old: &str,
        new: &str,
    ) -> Result<BackupDifference, BackupError> {
        let mut before = records(&self.backup(udid, old)?)?;
        let mut found = BackupDifference::default();
        for (path, now) in records(&self.backup(udid, new)?)? {
            match before.remove(&path) {
                Some(then) if then.sha256 == now.sha256 => found.same += 1,
                Some(_) => {
                    found.changed += 1;
                    found.changed_bytes += now.size;
                }
                None => {
                    found.added += 1;
                    found.added_bytes += now.size;
                }
            }
        }
        found.removed = before.len() as u64;
        found.removed_bytes = before.values().map(|then| then.size).sum();
        Ok(found)
    }

    /// Removes a backup, but never the newest one that is not known to be damaged. If all
    /// are damaged, the newest one stays.
    pub fn remove(&self, udid: &str, id: &str, stop: &AtomicBool) -> Result<(), BackupError> {
        self.backup(udid, id)?;
        let _claim = match self.claim(&self.root.open_dir(udid)?, stop) {
            // Removing is what makes room again.
            Err(BackupError::Io(error)) if error.kind() == io::ErrorKind::StorageFull => None,
            claim => Some(claim?),
        };
        self.remove_claimed(udid, id)
    }

    fn remove_claimed(&self, udid: &str, id: &str) -> Result<(), BackupError> {
        self.backup(udid, id)?;
        let device = self.root.open_dir(udid)?;
        let all = backups_in(&device, udid)?;
        if !all.iter().any(|b| b.id == id) {
            return Err(BackupError::Unknown);
        }
        let kept = newest_good(all.clone()).or_else(|| all.into_iter().max_by(by_age));
        if kept.is_some_and(|kept| kept.id == id) {
            return Err(BackupError::Newest);
        }
        let away = format!("{REMOVING}{:016x}", unique());
        device.rename(id, &device, &away)?;
        sync_dir(&device)?;
        Ok(device.remove_dir_all(&away)?)
    }

    /// Removes all but the newest ones. The one that `remove` protects stays as well, and so
    /// does the newest good one that has every file. Those of other computers are left to them.
    pub fn keep(&self, attempt: &Attempt, count: usize) -> Result<Vec<Backup>, BackupError> {
        attempt.claim.check()?;
        let udid = attempt.udid.as_str();
        let mut all = backups_in(&self.root.open_dir(udid)?, udid)?;
        all.retain(|b| {
            let of = b.computer.as_ref();
            of.is_none_or(|computer| computer.id == self.computer.id)
        });
        all.sort_by(|a, b| by_age(b, a));
        let old = all.split_off(count.max(1).min(all.len()));
        let is_whole = |b: &&Backup| !b.is_damaged() && b.absent.unwrap_or(0) == 0;
        let whole = all.iter().chain(&old).find(is_whole).map(|b| b.id.clone());
        let mut removed = Vec::new();
        for backup in old.into_iter().rev() {
            if Some(&backup.id) == whole.as_ref() {
                continue;
            }
            match self.remove_claimed(udid, &backup.id) {
                Ok(()) => removed.push(backup),
                // The last good one, older than damaged ones.
                Err(BackupError::Newest) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(removed)
    }

    /// The folder of a finished backup, for other programs.
    pub fn folder(&self, udid: &str, id: &str) -> Result<PathBuf, BackupError> {
        self.backup(udid, id)?;
        Ok(self.path.join(udid).join(id))
    }

    fn backup(&self, udid: &str, id: &str) -> Result<Dir, BackupError> {
        let is_name = !id.starts_with('.') && !id.contains('/');
        if !is_device(udid) || !is_name || id.is_empty() {
            return Err(BackupError::Unknown);
        }
        let folder = self.root.open_dir(udid).and_then(|d| d.open_dir(id));
        match folder {
            Ok(folder) if folder.is_file(INFO) => Ok(folder),
            Ok(_) => Err(BackupError::Unknown),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(BackupError::Unknown),
            Err(error) => Err(error.into()),
        }
    }
}

fn by_age(a: &Backup, b: &Backup) -> std::cmp::Ordering {
    a.started.cmp(&b.started).then_with(|| a.id.cmp(&b.id))
}

fn newest_good(all: Vec<Backup>) -> Option<Backup> {
    all.into_iter().filter(|b| !b.is_damaged()).max_by(by_age)
}

/// Never writes into what is there, because it could be shared with another backup.
fn fresh(dir: &Dir, name: &str) -> io::Result<File> {
    match dir.remove_file(name) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    dir.open_with(name, OpenOptions::new().write(true).create_new(true))
}

/// Replaces what is known about a backup in one step.
fn note(folder: &Dir, at: i64, damaged: u64) -> Result<(), BackupError> {
    let mut backup: Backup =
        serde_json::from_slice(&folder.read(INFO)?).map_err(io::Error::from)?;
    backup.checked = Some(Checked { at, damaged });
    let next = format!("{INFO}.new");
    let mut file = fresh(folder, &next)?;
    serde_json::to_writer_pretty(&mut file, &backup).map_err(io::Error::from)?;
    file.sync_all()?;
    folder.rename(&next, folder, INFO)?;
    Ok(sync_dir(folder)?)
}

pub fn free_bytes(folder: &Path) -> io::Result<u64> {
    let stats = rustix::fs::statvfs(folder)?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

fn is_device(udid: &str) -> bool {
    (8..=64).contains(&udid.len())
        && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !udid.starts_with('-')
}

pub(crate) fn unique() -> u64 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    RandomState::new().build_hasher().finish()
}

/// Backups hold private things, so nobody else may look into them.
fn private_dir(dir: &Dir, name: &str) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match dir.create_dir_with(name, &builder) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        done => done,
    }
}

/// `None` if the file has another size than expected.
fn hash(
    dir: &Dir,
    path: &str,
    size: u64,
    stop: &AtomicBool,
) -> Result<Option<String>, BackupError> {
    hash_in(dir, path, size, stop).map_err(|error| match error {
        CopyError::Stopped => BackupError::Stopped,
        CopyError::Destination(error) => error.into(),
        other => io::Error::other(other).into(),
    })
}

fn sweep(device: &Dir) -> io::Result<()> {
    for entry in device.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let left = name.to_str().and_then(|name| {
            name.strip_prefix(PARTIAL)
                .or_else(|| name.strip_prefix(REMOVING))
        });
        let is_own =
            left.is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        if is_own && entry.file_type()?.is_dir() {
            device.remove_dir_all(&name)?;
        }
    }
    Ok(())
}

fn backups_in(device: &Dir, udid: &str) -> io::Result<Vec<Backup>> {
    let mut found = Vec::new();
    for entry in device.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| !name.starts_with('.')) else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let text = match entry.open_dir()?.read(INFO) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            text => text?,
        };
        // The folder counts and not what the file says, because folders can be renamed.
        if let Ok(backup) = serde_json::from_slice::<Backup>(&text)
            && backup.udid == udid
        {
            found.push(Backup {
                id: name.into(),
                ..backup
            });
        }
    }
    Ok(found)
}

/// Fills the folder for a new backup from the newest good one, and tells which that was.
fn prepare(
    device: &Dir,
    name: &str,
    udid: &str,
    stop: &AtomicBool,
) -> Result<Option<String>, BackupError> {
    loop {
        private_dir(device, name)?;
        let new = device.open_dir(name)?;
        private_dir(&new, udid)?;
        // Links to a damaged file would carry the damage on, and the device would not know.
        let Some(last) = newest_good(backups_in(device, udid)?) else {
            return Ok(None);
        };
        let folder = device.open_dir(&last.id)?;
        let known = records(&folder);
        let is_sound = match &known {
            Ok(known) => link_all(&folder.open_dir(udid)?, &new.open_dir(udid)?, known, stop)?,
            Err(_) => false,
        };
        if is_sound {
            return Ok(Some(last.id));
        }
        // Try again with an older one.
        note(&folder, Local::now().timestamp_millis(), 1)?;
        device.remove_dir_all(name)?;
    }
}

/// Links every file. Drives without links get copies instead, which are compared with the
/// records first. `false` if one of them is damaged or a recorded file is missing.
fn link_all(
    from: &Dir,
    to: &Dir,
    known: &HashMap<String, Known>,
    stop: &AtomicBool,
) -> Result<bool, BackupError> {
    let mut can_link = true;
    let mut found = 0;
    let mut waiting = vec![(String::new(), from.try_clone()?, to.try_clone()?)];
    while let Some((inside, from, to)) = waiting.pop() {
        for entry in from.entries()? {
            if stop.load(Ordering::Relaxed) {
                return Err(BackupError::Stopped);
            }
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                return Ok(false);
            };
            let path = match inside.as_str() {
                "" => name.clone(),
                inside => format!("{inside}/{name}"),
            };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                to.create_dir(&name)?;
                waiting.push((path, entry.open_dir()?, to.open_dir(&name)?));
            } else if kind.is_file() {
                // Another program left it here.
                let Some(known) = known.get(&path) else {
                    continue;
                };
                found += 1;
                if can_link {
                    match from.hard_link(&name, &to, &name) {
                        Ok(()) => continue,
                        Err(error) if cannot_link(&error) => can_link = false,
                        Err(error) => return Err(error.into()),
                    }
                }
                if !copy_known(&from, &to, &name, known, stop)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(found == known.len())
}

/// `false` if the file is not what was recorded.
fn copy_known(
    from: &Dir,
    to: &Dir,
    name: &str,
    known: &Known,
    stop: &AtomicBool,
) -> Result<bool, BackupError> {
    let is_sound = match hash(from, name, known.size, stop) {
        Err(BackupError::Stopped) => return Err(BackupError::Stopped),
        found => found.is_ok_and(|found| found.as_ref() == Some(&known.sha256)),
    };
    if is_sound {
        from.copy(name, to, name)?;
    }
    Ok(is_sound)
}

fn cannot_link(error: &io::Error) -> bool {
    let unsupported = [
        Errno::PERM,
        Errno::OPNOTSUPP,
        Errno::NOSYS,
        Errno::MLINK,
        Errno::INVAL,
    ];
    let code = error.raw_os_error();
    unsupported.iter().any(|e| Some(e.raw_os_error()) == code)
}

/// Whether the device finished it, and whether it is encrypted.
fn structure(data: &Dir) -> Result<bool, BackupError> {
    let read = |name: &str| -> Result<plist::Dictionary, BackupError> {
        let text = match data.read(name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(BackupError::Incomplete(
                    "a list that every backup has is missing",
                ));
            }
            text => text?,
        };
        let list = property_list(&text).and_then(plist::Value::into_dictionary);
        list.ok_or(BackupError::Incomplete("one of its lists cannot be read"))
    };
    let status = read("Status.plist")?;
    if status.get("SnapshotState").and_then(|v| v.as_string()) != Some("finished") {
        return Err(BackupError::Incomplete("the device did not finish it"));
    }
    let manifest = read("Manifest.plist")?;
    if !data.is_file("Manifest.db") {
        return Err(BackupError::Incomplete("the list of its files is missing"));
    }
    let encrypted = manifest.get("IsEncrypted").and_then(|v| v.as_boolean());
    encrypted.ok_or(BackupError::Incomplete(
        "it does not say whether it is encrypted",
    ))
}

/// Counts the files in the device's own list that did not arrive.
fn absent(path: &Path, data: &Dir) -> Result<u64, BackupError> {
    let unreadable = |_| BackupError::Incomplete("the list of its files cannot be read");
    // `immutable` keeps SQLite from leaving files of its own in the backup.
    let uri = format!("file:{}?immutable=1", escaped(&path.join("Manifest.db")));
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let list = Connection::open_with_flags(uri, flags).map_err(unreadable)?;
    // A view could make the search endless.
    let kind = "SELECT count(*) FROM sqlite_master WHERE name = 'Files' AND type = 'table'";
    let tables: i64 = list
        .query_row(kind, [], |row| row.get(0))
        .map_err(unreadable)?;
    if tables != 1 {
        return Err(BackupError::Incomplete(
            "the list of its files cannot be read",
        ));
    }
    let mut rows = list
        .prepare("SELECT fileID FROM Files WHERE flags = 1")
        .map_err(unreadable)?;
    let ids = rows
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(unreadable)?;
    let mut absent = 0;
    for id in ids {
        let id = id.map_err(unreadable)?;
        let is_there = id.get(..2).is_some_and(|start| {
            id.bytes().all(|b| b.is_ascii_hexdigit()) && data.is_file(format!("{start}/{id}"))
        });
        absent += u64::from(!is_there);
    }
    Ok(absent)
}

fn escaped(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut text = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.".contains(&byte) {
            text.push(char::from(byte));
        } else {
            text.push_str(&format!("%{byte:02X}"));
        }
    }
    text
}

/// Every file below a folder, in order. Links are not files of a backup.
fn all_files(data: &Dir) -> Result<Vec<String>, BackupError> {
    let mut found = Vec::new();
    let mut waiting = vec![(String::new(), data.try_clone()?)];
    while let Some((inside, dir)) = waiting.pop() {
        for entry in dir.entries()? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                return Err(BackupError::Incomplete("it holds a name that is not text"));
            };
            let path = match inside.as_str() {
                "" => name,
                inside => format!("{inside}/{name}"),
            };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                waiting.push((path, entry.open_dir()?));
            } else if kind.is_file() {
                found.push(path);
            } else {
                return Err(BackupError::Incomplete(
                    "it holds something that is no file",
                ));
            }
        }
    }
    found.sort_unstable();
    Ok(found)
}

fn records(folder: &Dir) -> Result<HashMap<String, Known>, BackupError> {
    let file = folder.open_with(FILES, OpenOptions::new().read(true))?;
    let mut found = HashMap::new();
    for line in BufReader::new(file).lines() {
        let known: Known = serde_json::from_str(&line?).map_err(io::Error::from)?;
        found.insert(known.path.clone(), known);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UDID: &str = "00008110-000A1111";
    static GO: AtomicBool = AtomicBool::new(false);

    /// Writes like the backup protocol: a file is removed and then made anew.
    fn put(attempt: &Attempt, path: &str, content: &[u8]) {
        let path = attempt.root().join(UDID).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        std::fs::write(path, content).unwrap();
    }

    fn id_of(number: u8) -> String {
        format!("{number:02x}{}", "ab".repeat(19))
    }

    /// What a device sends: some files by number, and its lists.
    fn send(attempt: &Attempt, files: &[(u8, &[u8])], listed: &[u8], date: &str) {
        for (number, content) in files {
            let id = id_of(*number);
            put(attempt, &format!("{}/{id}", &id[..2]), content);
        }
        let status = format!(
            "<plist version=\"1.0\"><dict><key>SnapshotState</key><string>finished</string>\
             <key>UUID</key><string>{date}</string></dict></plist>"
        );
        put(attempt, "Status.plist", status.as_bytes());
        put(
            attempt,
            "Manifest.plist",
            b"<plist version=\"1.0\"><dict><key>IsEncrypted</key><false/></dict></plist>",
        );
        let list = attempt.root().join("list.db");
        let db = Connection::open(&list).unwrap();
        db.execute_batch("CREATE TABLE Files (fileID TEXT, flags INTEGER)")
            .unwrap();
        for number in listed {
            db.execute("INSERT INTO Files VALUES (?1, 1)", [id_of(*number)])
                .unwrap();
        }
        drop(db);
        put(attempt, "Manifest.db", &std::fs::read(&list).unwrap());
        std::fs::remove_file(list).unwrap();
    }

    fn about(started: i64) -> About {
        About {
            device: "Mara’s iPhone".into(),
            os_version: "26.2".into(),
            started,
        }
    }

    fn vault() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        let (vault, id) = Vault::choose(dir.path()).unwrap();
        assert_eq!(Vault::choose(dir.path()).unwrap().1, id);
        (dir, vault)
    }

    fn make(vault: &Vault, files: &[(u8, &[u8])], listed: &[u8], started: i64) -> Backup {
        let attempt = vault.begin(UDID, &GO).unwrap();
        send(&attempt, files, listed, &started.to_string());
        let about = about(started);
        vault.finish(&attempt, &about, &mut |_| {}, &GO).unwrap()
    }

    fn keep(vault: &Vault, count: usize) -> Result<Vec<Backup>, BackupError> {
        let attempt = vault.begin(UDID, &GO)?;
        let removed = vault.keep(&attempt, count);
        vault.abandon(&attempt)?;
        removed
    }

    fn content(vault: &Vault, backup: &Backup, number: u8) -> Vec<u8> {
        let id = id_of(number);
        let folder = vault.folder(UDID, &backup.id).unwrap();
        std::fs::read(folder.join(UDID).join(&id[..2]).join(&id)).unwrap()
    }

    #[test]
    fn a_new_backup_only_adds_what_changed_and_leaves_the_last_one_alone() {
        let (_dir, vault) = vault();
        let big = vec![7; 100_000];
        let first = make(&vault, &[(1, &big), (2, b"old")], &[1, 2, 3], 1_000);
        assert_eq!(first.absent, Some(1));
        assert_eq!(first.new_bytes, first.bytes);
        let second = make(&vault, &[(2, b"new")], &[1, 2], 90_000);
        assert_eq!(second.absent, Some(0));
        assert_eq!(second.files, first.files);
        assert!(second.new_bytes < 100_000 && second.bytes > 100_000);
        assert_eq!(content(&vault, &first, 2), b"old");
        assert_eq!(content(&vault, &second, 2), b"new");
        assert_eq!(content(&vault, &second, 1), big);
        for backup in [&first, &second] {
            let check = vault.check(UDID, &backup.id, &mut |_| {}, &GO).unwrap();
            assert_eq!(check.checked, backup.files);
            assert!(check.changed.is_empty() && check.missing.is_empty());
        }
        let difference = vault.compare(UDID, &first.id, &second.id).unwrap();
        assert_eq!((difference.added, difference.removed), (0, 0));
        // The changed file and the status.
        assert_eq!(difference.same + difference.changed, second.files);
        assert!(difference.changed >= 2);
        let listed = vault.list().unwrap();
        assert!(listed.iter().all(|b| b.checked.unwrap().damaged == 0));
        let ids: Vec<_> = listed.iter().map(|b| &b.id).collect();
        assert_eq!(ids, [&second.id, &first.id]);
    }

    #[test]
    fn an_attempt_that_fails_never_counts_and_harms_nothing() {
        let (dir, vault) = vault();
        let good = make(&vault, &[(1, b"one")], &[1], 1_000);
        // Cut off after some files: the status is still the one of the last backup.
        let cut = vault.begin(UDID, &GO).unwrap();
        assert!(cut.is_incremental());
        put(&cut, &format!("01/{}", id_of(1)), b"half");
        let failed = vault.finish(&cut, &about(2_000), &mut |_| {}, &GO);
        assert!(matches!(failed, Err(BackupError::Incomplete(_))));
        assert_eq!(vault.list().unwrap(), std::slice::from_ref(&good));
        assert_eq!(content(&vault, &good, 1), b"one");
        // The next one clears it away, but nothing that is not from here.
        let foreign = dir.path().join(UDID).join(".partial-notes");
        std::fs::create_dir(&foreign).unwrap();
        let next = vault.begin(UDID, &GO).unwrap();
        assert!(!cut.root().exists() && foreign.exists());
        vault.abandon(&next).unwrap();
        assert!(!next.root().exists());
        assert_eq!(content(&vault, &good, 1), b"one");
        // One without any base that the device left early.
        let other = vault.begin("00008110-000B2222", &GO).unwrap();
        let failed = vault.finish(&other, &about(1), &mut |_| {}, &GO);
        assert!(matches!(failed, Err(BackupError::Incomplete(_))));
    }

    #[test]
    fn the_newest_backup_is_never_removed() {
        let (_dir, vault) = vault();
        let all: Vec<_> = (1..=4)
            .map(|n| make(&vault, &[(1, b"one")], &[1], n * 5_000))
            .collect();
        assert!(matches!(
            vault.remove(UDID, &all[3].id, &GO),
            Err(BackupError::Newest)
        ));
        let removed = keep(&vault, 2).unwrap();
        assert_eq!(removed, &all[..2]);
        assert_eq!(keep(&vault, 0).unwrap(), &all[2..3]);
        assert_eq!(vault.list().unwrap(), &all[3..]);
        assert_eq!(content(&vault, &all[3], 1), b"one");
        assert!(keep(&vault, 0).unwrap().is_empty());
        for wrong in ["", ".", "..", "../x", "gone"] {
            assert!(matches!(
                vault.remove(UDID, wrong, &GO),
                Err(BackupError::Unknown)
            ));
        }
        assert!(matches!(
            vault.begin("../../etc", &GO),
            Err(BackupError::Device)
        ));
    }

    #[test]
    fn the_place_of_a_drive_that_is_gone_is_not_the_folder() {
        let (dir, _vault) = vault();
        let id = std::fs::read_to_string(dir.path().join(MARKER)).unwrap();
        assert!(Vault::open(dir.path(), &id).is_ok());
        let empty = tempfile::tempdir().unwrap();
        for (path, id) in [(empty.path(), id.as_str()), (dir.path(), "other")] {
            assert!(matches!(
                Vault::open(path, id),
                Err(BackupError::OtherFolder)
            ));
        }
        assert!(std::fs::read_dir(empty.path()).unwrap().next().is_none());
    }

    #[test]
    fn damage_is_not_carried_on_and_the_last_good_backup_stays() {
        let (_dir, vault) = vault();
        let good = make(&vault, &[(1, b"one"), (2, b"two")], &[], 1_000);
        // Both hold a file of their own, and share the second one with each other.
        let shared = make(&vault, &[(1, b"new"), (2, b"six")], &[], 5_000);
        let newest = make(&vault, &[(1, b"now")], &[], 9_000);
        let folder = vault.folder(UDID, &newest.id).unwrap().join(UDID);
        let id = id_of(2);
        std::fs::write(folder.join(&id[..2]).join(&id), b"bad").unwrap();
        vault.check(UDID, &newest.id, &mut |_| {}, &GO).unwrap();
        let damaged: Vec<_> = vault.list().unwrap();
        let damaged: Vec<_> = damaged.iter().map(Backup::is_damaged).collect();
        assert_eq!(damaged, [true, true, false]);

        // Retention keeps it although newer ones exist, and so does removing by hand.
        assert_eq!(keep(&vault, 1).unwrap().len(), 1);
        assert!(matches!(
            vault.remove(UDID, &good.id, &GO),
            Err(BackupError::Newest)
        ));
        assert!(matches!(
            vault.remove(UDID, &shared.id, &GO),
            Err(BackupError::Unknown)
        ));
        let next = make(&vault, &[(1, b"now")], &[], 20_000);
        assert_eq!(content(&vault, &next, 2), b"two");
        vault.remove(UDID, &newest.id, &GO).unwrap();
    }

    #[test]
    fn incomplete_backups_do_not_push_out_the_last_whole_one() {
        let (_dir, vault) = vault();
        let whole = make(&vault, &[(1, b"one")], &[1], 1_000);
        make(&vault, &[], &[1, 2], 5_000);
        let last = make(&vault, &[], &[1, 2], 9_000);
        assert_eq!(keep(&vault, 1).unwrap().len(), 1);
        let left: Vec<_> = vault.list().unwrap().into_iter().map(|b| b.id).collect();
        assert_eq!(left, [last.id, whole.id]);
    }

    #[test]
    fn what_stops_early_leaves_nothing_and_foreign_files_are_left_out() {
        let (dir, vault) = vault();
        let backup = make(&vault, &[(1, b"one")], &[], 1_000);
        let count = || std::fs::read_dir(dir.path().join(UDID)).unwrap().count();
        let stopped = AtomicBool::new(true);
        assert!(matches!(
            vault.begin(UDID, &stopped),
            Err(BackupError::Stopped)
        ));
        assert_eq!(count(), 1);
        let folder = vault.folder(UDID, &backup.id).unwrap().join(UDID);
        std::fs::write(folder.join(".directory"), b"foreign").unwrap();
        let next = vault.begin(UDID, &GO).unwrap();
        assert!(next.is_incremental());
        assert!(!next.root().join(UDID).join(".directory").exists());
    }

    #[test]
    fn nothing_is_written_into_a_file_that_a_device_planted() {
        let (_dir, vault) = vault();
        let good = make(&vault, &[(1, b"one")], &[], 1_000);
        let attempt = vault.begin(UDID, &GO).unwrap();
        send(&attempt, &[], &[], "2");
        let shared = attempt.root().join(UDID).join("01").join(id_of(1));
        for name in [FILES, INFO, "backup.json.new"] {
            std::fs::hard_link(&shared, attempt.root().join(name)).unwrap();
        }
        let next = vault.finish(&attempt, &about(5_000), &mut |_| {}, &GO);
        let next = next.unwrap();
        vault.check(UDID, &next.id, &mut |_| {}, &GO).unwrap();
        assert_eq!(content(&vault, &good, 1), b"one");
        assert_eq!(content(&vault, &next, 1), b"one");
    }

    #[test]
    fn a_backup_without_its_records_does_not_block_the_next() {
        let (_dir, vault) = vault();
        let old = make(&vault, &[(1, b"one")], &[], 1_000);
        let broken = make(&vault, &[(1, b"two")], &[], 5_000);
        let list = vault.folder(UDID, &broken.id).unwrap().join(FILES);
        std::fs::write(list, b"{\"pa").unwrap();
        let next = vault.begin(UDID, &GO).unwrap();
        assert_eq!(next.base, Some(old.id));
        vault.abandon(&next).unwrap();
        // The same for one that lost a file.
        let lost = make(&vault, &[(1, b"six")], &[], 9_000);
        let folder = vault.folder(UDID, &lost.id).unwrap().join(UDID);
        std::fs::remove_file(folder.join("01").join(id_of(1))).unwrap();
        let next = make(&vault, &[], &[], 20_000);
        assert_eq!(content(&vault, &next, 1), b"one");
        vault.remove(UDID, &lost.id, &GO).unwrap();
        let check = vault.check(UDID, &broken.id, &mut |_| {}, &GO).unwrap();
        assert_eq!(check.unreadable, [FILES]);
        vault.remove(UDID, &broken.id, &GO).unwrap();
        assert_eq!(vault.list().unwrap().len(), 2);
    }

    #[test]
    fn a_file_is_only_copied_if_it_is_what_was_recorded() {
        let (_dir, vault) = vault();
        let backup = make(&vault, &[(1, b"one")], &[], 1_000);
        let from = vault.backup(UDID, &backup.id).unwrap();
        let known = records(&from).unwrap();
        let from = from.open_dir(UDID).unwrap().open_dir("01").unwrap();
        let known = &known[&format!("01/{}", id_of(1))];
        let place = tempfile::tempdir().unwrap();
        let to = Dir::open_ambient_dir(place.path(), ambient_authority()).unwrap();
        assert!(copy_known(&from, &to, &id_of(1), known, &GO).unwrap());
        to.remove_file(id_of(1)).unwrap();
        from.write(id_of(1), b"0ne").unwrap();
        assert!(!copy_known(&from, &to, &id_of(1), known, &GO).unwrap());
        assert!(!to.exists(id_of(1)));
    }

    #[test]
    fn damage_with_the_same_size_is_found() {
        let (_dir, vault) = vault();
        let backup = make(&vault, &[(1, b"one"), (2, b"two"), (3, b"six")], &[], 1_000);
        let folder = vault.folder(UDID, &backup.id).unwrap().join(UDID);
        let path = |number| format!("{number:02x}/{}", id_of(number));
        std::fs::write(folder.join(path(1)), b"0ne").unwrap();
        std::fs::remove_file(folder.join(path(2))).unwrap();
        std::fs::write(folder.join(path(3)), b"longer").unwrap();
        let mut read = 0;
        let check = vault.check(UDID, &backup.id, &mut |n| read += n, &GO);
        let check = check.unwrap();
        assert_eq!(check.changed, [path(1), path(3)]);
        assert_eq!(check.missing, [path(2)]);
        assert_eq!(read, backup.bytes);
        let stopped = AtomicBool::new(true);
        assert!(matches!(
            vault.check(UDID, &backup.id, &mut |_| {}, &stopped),
            Err(BackupError::Stopped)
        ));
    }

    #[test]
    fn computers_that_share_a_folder_leave_each_other_alone() {
        let (dir, vault) = vault();
        let id = vault.id().unwrap().unwrap();
        let computer = |name: &str| Computer {
            id: name.into(),
            name: name.into(),
        };
        let pace = Pace {
            beat: std::time::Duration::from_millis(20),
            silence: std::time::Duration::from_millis(400),
        };
        let of = |name| {
            let vault = Vault::open(dir.path(), &id).unwrap();
            let vault = vault.on(computer(name));
            Vault { pace, ..vault }
        };
        let (desk, laptop) = (of("desk"), of("laptop"));
        for number in 1..=3 {
            make(&desk, &[(1, b"same")], b"", number * 1000);
        }
        let mine = make(&laptop, &[(1, b"same")], b"", 4000);
        assert_eq!(mine.computer, Some(computer("laptop")));
        make(&laptop, &[(1, b"same")], b"", 5000);
        let removed = keep(&laptop, 1).unwrap();
        assert_eq!(removed, [mine]);
        assert_eq!(desk.list().unwrap().len(), 4);

        // While one makes a backup, the other neither clears it away nor changes anything.
        let running = desk.begin(UDID, &GO).unwrap();
        let last = &desk.list().unwrap()[3];
        for refused in [
            laptop.begin(UDID, &GO).map(|_| ()),
            laptop.remove(UDID, &last.id, &GO),
        ] {
            assert!(matches!(refused, Err(BackupError::InUse(name)) if name == "desk"));
        }
        assert!(running.root().exists());
        desk.abandon(&running).unwrap();
        drop(running);
        laptop.remove(UDID, &last.id, &GO).unwrap();
    }
}
