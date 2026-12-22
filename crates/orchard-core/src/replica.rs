//! One-way sync of an archive (the primary) to a replica folder.
//!
//! `preview` only looks. `apply` copies what the preview found, never writes to the
//! primary, and moves every replaced or removed replica file to
//! `<replica>/.orchard/displaced/<run>/<same path>` so that nothing is lost.
//! Times are never changed: a difference in time alone is only reported.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use rustix::fs::{
    Advice, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat, fadvise, flock,
    fstat, fsync, linkat, openat, renameat_with, statat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::{
    Archive, ArchiveError, Evidence, MANIFEST, PARTIALS, PRIVATE, REPLICA_MARKER,
};
use crate::source::is_safe;

const DISPLACED: &str = ".orchard/displaced";
const BUFFER: usize = 1024 * 1024;
const SWAP: &str = ".orchard-swap";

#[derive(Debug, thiserror::Error)]
pub enum ReplicaError {
    /// One folder, however it was reached: the same path, a link or a bind mount.
    #[error("the primary and the replica are the same folder")]
    Alias,
    #[error("one of the folders is inside the other")]
    Nested,
    /// Also an empty mount folder whose drive is not connected.
    #[error("the primary is not an available archive: {0}")]
    PrimaryUnavailable(ArchiveError),
    #[error("the replica folder cannot be opened: {0}")]
    ReplicaUnavailable(io::Error),
    #[error("this folder is not a replica, create it with `create_replica` first")]
    NotAReplica,
    #[error("this replica belongs to another archive")]
    WrongReplica,
    #[error("an archive cannot be a replica")]
    ReplicaIsArchive,
    #[error("this folder is a replica already")]
    AlreadyReplica,
    #[error("the folder is not empty, which has to be confirmed")]
    NotEmpty,
    /// A copy on the drive of the original survives neither a failure of that drive nor a deleted folder.
    #[error("the replica is on the same drive as the primary, which has to be confirmed")]
    SameDrive,
    /// Usually a drive that is not mounted: the replica must not be emptied to match.
    #[error("the primary holds no files but the replica holds {replica_files}")]
    PrimaryEmpty { replica_files: usize },
    #[error("the primary is not the archive that was previewed")]
    PrimaryChanged,
    #[error("the replica is not the folder that was previewed")]
    ReplicaChanged,
    #[error("another run is working on this replica")]
    AlreadyRunning,
    #[error("the replica cannot be used: {0}")]
    Replica(io::Error),
    #[error("not a safe name: {0:?}")]
    UnsafeName(String),
    #[error("this file is not in the displaced folder")]
    NotDisplaced,
    #[error("the replica has a folder or a link under this name")]
    Conflict,
    /// The file in the displaced folder is not what the replica's evidence says it was.
    #[error("the file differs from the evidence that was kept for it, it may be damaged")]
    Mismatch,
    #[error("stopped")]
    Stopped,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Options {
    /// Compare contents instead of trusting size and time.
    pub hash: bool,
    /// Times that differ by no more than this are equal, for coarse file systems.
    pub clock_slack_ns: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Choices {
    /// Without this, files that only the replica has are reported and kept.
    pub displace_replica_only: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    pub items: usize,
    pub bytes: u64,
}

/// Which folder it is, so a drive that was swapped or unmounted is noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Side {
    pub size: u64,
    pub modified_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    New,
    Changed,
    ReplicaOnly,
    TimestampOnly,
    /// The contents are equal but the replica has no evidence of it.
    Unrecorded,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub class: Class,
    pub primary: Option<Side>,
    pub replica: Option<Side>,
    /// For `TimestampOnly`: the contents were compared and are equal. Without hash
    /// mode this is false and nothing is known about the contents.
    pub proven_equal: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Totals {
    pub new: usize,
    pub changed: usize,
    pub replica_only: usize,
    pub timestamp_only: usize,
    pub unrecorded: usize,
    pub uncertain: usize,
    /// Files without an entry whose size and time match. Their contents were not read.
    pub assumed_equal: usize,
    /// Files without an entry whose contents were read and match.
    pub proven_equal: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub primary_root: Identity,
    pub replica_root: Identity,
    pub primary_id: String,
    pub replica_id: String,
    pub options: Options,
    /// Sorted by path.
    pub entries: Vec<Entry>,
    pub totals: Totals,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Copy,
    Replace,
    Displace,
    /// Writes the evidence for a file that is there and equal.
    Record,
    /// Nothing was asked of the run for this entry.
    Leave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Done, and checked afterwards: written files by the hash of what the drive
    /// returned, the rest by looking again.
    Verified,
    /// The entry changed since the preview. Nothing was done.
    Stale,
    Skipped,
    /// The primary file may be damaged. Nothing was done.
    Uncertain,
    Failed,
    /// The run ended before this entry.
    NotRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    Stopped,
    Full,
    ReadOnly,
    PrimaryGone,
    ReplicaGone,
    PrimaryChanged,
    ReplicaChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub path: String,
    pub action: Action,
    pub outcome: Outcome,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub items: Vec<Item>,
    /// Why the run did not reach the end, if it did not.
    pub ended: Option<Ended>,
    /// The folder under `.orchard/displaced` that holds what this run displaced.
    pub displaced_run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Displaced {
    pub run: String,
    pub path: String,
    pub size: u64,
    pub modified_ns: i64,
}

#[derive(Serialize, Deserialize)]
struct ReplicaMarker {
    id: String,
    /// The archive that this folder replicates.
    archive: String,
}

// ---------------------------------------------------------------- shared helpers

enum Fail {
    Stopped,
    Stale(String),
    /// The primary file may be damaged, or its evidence cannot be read.
    Uncertain(String),
    Primary(io::Error),
    Replica(io::Error),
}

impl From<io::Error> for Fail {
    fn from(error: io::Error) -> Self {
        Self::Replica(error)
    }
}

impl From<Errno> for Fail {
    fn from(error: Errno) -> Self {
        Self::Replica(error.into())
    }
}

/// Carries the stop flag and the progress callback through long loops.
struct Meter<'a> {
    stop: &'a AtomicBool,
    progress: &'a mut dyn FnMut(Progress),
    now: Progress,
}

impl Meter<'_> {
    fn check(&self) -> Result<(), Fail> {
        if self.stop.load(Ordering::Relaxed) {
            Err(Fail::Stopped)
        } else {
            Ok(())
        }
    }

    fn item(&mut self) {
        self.now.items += 1;
        (self.progress)(self.now);
    }

    fn bytes(&mut self, count: u64) {
        self.now.bytes += count;
        (self.progress)(self.now);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Absent,
    File(Side),
    /// A folder, a link or anything else.
    Other,
}

#[allow(clippy::unnecessary_cast)]
fn side(stat: &Stat) -> Side {
    Side {
        size: stat.st_size as u64,
        modified_ns: (stat.st_mtime as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(stat.st_mtime_nsec as i64),
    }
}

#[allow(clippy::unnecessary_cast)]
fn ident(stat: &Stat) -> Identity {
    Identity {
        device: stat.st_dev as u64,
        inode: stat.st_ino as u64,
    }
}

fn identity(dir: &Dir) -> io::Result<Identity> {
    Ok(ident(&fstat(dir)?))
}

fn same_time(a: i64, b: i64, slack: i64) -> bool {
    a.abs_diff(b) <= slack.unsigned_abs()
}

fn to_time(ns: i64) -> SystemTime {
    let span = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        UNIX_EPOCH + span
    } else {
        UNIX_EPOCH - span
    }
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A plain relative path that stays out of Orchard's own folder, in any letter case.
fn usable(path: &str) -> bool {
    !path.is_empty()
        && !path.ends_with('/')
        && !path.contains("//")
        && is_safe(path)
        // `is_safe` reads "a/./b" as "a/b", which would name one file twice.
        && !path.split('/').any(|part| part == ".")
        && path
            .split('/')
            .next()
            .is_some_and(|first| first.to_lowercase() != PRIVATE)
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && is_safe(name) && name != "."
}

/// Every proper prefix of a path, then the path itself.
fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(at, _)| &path[..at])
        .chain(std::iter::once(path))
}

/// Opens one step below `dir` without following a link, so a link that appears in
/// the tree can never lead out of it. Reading does not touch the access time.
fn open_at(dir: &Dir, name: &str, flags: OFlags) -> io::Result<OwnedFd> {
    let flags = flags | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(dir, name, flags | OFlags::NOATIME, Mode::empty()) {
        // Only the owner of a file may ask for that.
        Err(Errno::PERM) => Ok(openat(dir, name, flags, Mode::empty())?),
        other => Ok(other?),
    }
}

fn open_dir_at(dir: &Dir, name: &str) -> io::Result<Dir> {
    open_at(dir, name, OFlags::DIRECTORY).map(|fd| Dir::from_std_file(fd.into()))
}

/// The folder that holds `path` and the name inside it, opened step by step.
fn folder<'a>(root: &Dir, path: &'a str, create: bool) -> io::Result<(Dir, &'a str)> {
    let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut dir = root.try_clone()?;
    for part in parents.split('/').filter(|part| !part.is_empty()) {
        if create {
            match dir.create_dir(part) {
                Ok(()) => sync_dir(&dir)?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        dir = open_dir_at(&dir, part)?;
    }
    Ok((dir, name))
}

fn stat_at(dir: &Dir, name: &str) -> io::Result<Stat> {
    Ok(statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?)
}

fn open_file(root: &Dir, path: &str) -> io::Result<(File, Stat)> {
    let (dir, name) = folder(root, path, false)?;
    // Without NONBLOCK a file that was swapped for a pipe would hang the run.
    let file = File::from(open_at(&dir, name, OFlags::NONBLOCK)?);
    let stat = fstat(&file)?;
    if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
        Ok((file, stat))
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

fn state(root: &Dir, path: &str) -> io::Result<State> {
    let stat = match folder(root, path, false).and_then(|(dir, name)| stat_at(&dir, name)) {
        Ok(stat) => stat,
        Err(error) => {
            return match Errno::from_io_error(&error) {
                Some(Errno::NOENT) => Ok(State::Absent),
                Some(Errno::NOTDIR | Errno::LOOP) => Ok(State::Other),
                _ => Err(error),
            };
        }
    };
    Ok(match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => State::File(side(&stat)),
        _ => State::Other,
    })
}

fn digest(file: &mut File, meter: &mut Meter) -> Result<String, Fail> {
    // Ask for what the drive holds, not what the page cache remembers.
    let _ = fadvise(&*file, 0, None, Advice::DontNeed);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; BUFFER];
    loop {
        meter.check()?;
        match file.read(&mut buffer) {
            Ok(0) => return Ok(format!("{:x}", hash.finalize())),
            Ok(count) => {
                hash.update(&buffer[..count]);
                meter.bytes(count as u64);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Fail::Primary(error)),
        }
    }
}

pub(crate) fn sync_dir(dir: &Dir) -> io::Result<()> {
    trace(|| format!("sync {}", identity(dir).map_or(0, |id| id.inode)));
    // A handle that was opened by cap-std cannot be flushed, a fresh one can.
    match fsync(open_at(dir, ".", OFlags::DIRECTORY)?) {
        // Some file systems offer no way to flush a folder.
        Err(Errno::INVAL) => Ok(()),
        other => Ok(other?),
    }
}

/// Fails with `AlreadyExists` rather than replacing anything, also on file systems
/// that ignore case.
fn rename_noreplace(from: &Dir, old: &str, to: &Dir, new: &str) -> io::Result<()> {
    match renameat_with(from, old, to, new, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
            // shortcut: another program could create the file between these two
            // steps, upgrade if a file system without NOREPLACE must be shared.
            if to.symlink_metadata(new).is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            from.rename(old, to, new)
        }
        other => Ok(other?),
    }
}

/// Writes a small file so that it is either all there or not there.
fn write_file(dir: &Dir, name: &str, bytes: &[u8], replace: bool) -> io::Result<()> {
    let temporary = format!("{name}.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    let mut file = dir.open_with(&temporary, &options)?.into_std();
    file.write_all(bytes)?;
    file.sync_all()?;
    if replace {
        dir.rename(&temporary, dir, name)?;
    } else {
        rename_noreplace(dir, &temporary, dir, name)?;
    }
    sync_dir(dir)
}

/// Puts the file at `slot` where `target` is. What was at `target` ends up at `slot`.
///
/// With an atomic exchange there is no moment without a file under either name: a
/// crash before it changes nothing, a crash after it leaves both complete.
/// Without it the old file is first moved next to the slot: a crash after the first
/// move leaves `target` missing while the old file is safe in the displaced folder,
/// a crash after the second leaves the old file under the fixed name `SWAP`, which is
/// short so that names of any allowed length work.
fn swap(slot: (&Dir, &str), target: (&Dir, &str)) -> Result<(), Fail> {
    if atomic_fs() {
        step()?;
        match renameat_with(slot.0, slot.1, target.0, target.1, RenameFlags::EXCHANGE) {
            Ok(()) => return Ok(()),
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
            Err(error) => return Err(error.into()),
        }
    }
    step()?;
    rename_noreplace(target.0, target.1, slot.0, SWAP)?;
    step()?;
    rename_noreplace(slot.0, slot.1, target.0, target.1)?;
    step()?;
    rename_noreplace(slot.0, SWAP, slot.0, slot.1)?;
    Ok(())
}

// Tests can pretend that the process was killed before a step, or that the file
// system has neither atomic exchange nor hard links.
#[cfg(test)]
thread_local! {
    static KILL_AT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
    static STEPS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static KILLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PLAIN_FS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static EVENTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn step() -> Result<(), Fail> {
    let at = STEPS.get();
    STEPS.set(at + 1);
    if KILL_AT.get() == Some(at) {
        KILLED.set(true);
    }
    if KILLED.get() {
        return Err(Fail::Stopped);
    }
    Ok(())
}
#[cfg(not(test))]
fn step() -> Result<(), Fail> {
    Ok(())
}

#[cfg(test)]
fn atomic_fs() -> bool {
    !PLAIN_FS.get()
}
#[cfg(not(test))]
fn atomic_fs() -> bool {
    true
}

/// Lets a test see in which order things were done.
#[cfg(test)]
fn trace(event: impl FnOnce() -> String) {
    EVENTS.with_borrow_mut(|events| events.push(event()));
}
#[cfg(not(test))]
fn trace(_: impl FnOnce() -> String) {}

/// Best effort. A killed process cleans nothing up, and neither does the test double.
fn tidy(dir: &Dir, name: &str) {
    #[cfg(test)]
    if KILLED.get() {
        return;
    }
    let _ = dir.remove_file(name);
}

// ---------------------------------------------------------------- the two folders

struct Roots {
    primary: Archive,
    replica: Dir,
    primary_root: Identity,
    replica_root: Identity,
    replica_id: String,
    /// The replica's own evidence, so that `verify` can check it without the primary.
    evidence: Archive,
}

fn read_marker(root: &Dir) -> Result<ReplicaMarker, ReplicaError> {
    match root.read(REPLICA_MARKER) {
        Ok(text) => serde_json::from_slice(&text).map_err(|_| ReplicaError::NotAReplica),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(ReplicaError::NotAReplica),
        Err(error) => Err(ReplicaError::ReplicaUnavailable(error)),
    }
}

/// Both folders, checked against each other but not yet against the replica marker.
fn open_pair(primary: &Path, replica: &Path) -> Result<(Archive, Dir), ReplicaError> {
    // An archive is required: its marker is what an unmounted drive cannot show.
    let archive = Archive::read_archive(primary).map_err(ReplicaError::PrimaryUnavailable)?;
    let dir = Dir::open_ambient_dir(replica, ambient_authority())
        .map_err(ReplicaError::ReplicaUnavailable)?;
    let (a, b) = (
        identity(archive.root()).map_err(|e| ReplicaError::PrimaryUnavailable(e.into()))?,
        identity(&dir).map_err(ReplicaError::ReplicaUnavailable)?,
    );
    if a == b {
        return Err(ReplicaError::Alias);
    }
    let inside = |inner: &Path, outer: Identity| {
        use std::os::unix::fs::MetadataExt as _;
        inner
            .ancestors()
            .skip(1)
            .filter_map(|folder| std::fs::metadata(folder).ok())
            .any(|meta| meta.dev() == outer.device && meta.ino() == outer.inode)
    };
    let canonical =
        |path: &Path| std::fs::canonicalize(path).map_err(ReplicaError::ReplicaUnavailable);
    let (primary_path, replica_path) = (canonical(primary)?, canonical(replica)?);
    if inside(&replica_path, a) || inside(&primary_path, b) {
        return Err(ReplicaError::Nested);
    }
    Ok((archive, dir))
}

fn open_roots(primary: &Path, replica: &Path) -> Result<Roots, ReplicaError> {
    let (archive, dir) = open_pair(primary, replica)?;
    let marker = read_marker(&dir)?;
    if marker.archive != archive.id() {
        return Err(ReplicaError::WrongReplica);
    }
    Ok(Roots {
        primary_root: identity(archive.root())
            .map_err(|e| ReplicaError::PrimaryUnavailable(e.into()))?,
        replica_root: identity(&dir).map_err(ReplicaError::ReplicaUnavailable)?,
        evidence: Archive::of_replica(
            dir.try_clone().map_err(ReplicaError::ReplicaUnavailable)?,
            marker.id.clone(),
        ),
        replica_id: marker.id,
        primary: archive,
        replica: dir,
    })
}

/// Makes a folder the replica of an archive. The folder must be empty and on another
/// drive than the archive, or the caller confirms that it is not, and it must not be
/// an archive itself.
pub fn create_replica(
    primary: &Path,
    replica: &Path,
    id: &str,
    confirmed: bool,
) -> Result<(), ReplicaError> {
    if !plain_name(id) {
        return Err(ReplicaError::UnsafeName(id.to_owned()));
    }
    let (archive, dir) = open_pair(primary, replica)?;
    let is_file = |path| matches!(state(&dir, path), Ok(State::File(_)));
    if is_file(".orchard/archive.json") {
        return Err(ReplicaError::ReplicaIsArchive);
    }
    if is_file(REPLICA_MARKER) {
        return Err(ReplicaError::AlreadyReplica);
    }
    if !confirmed && !list(&dir).map_err(ReplicaError::Replica)?.is_empty() {
        return Err(ReplicaError::NotEmpty);
    }
    let same_drive = identity(&dir).ok().map(|id| id.device)
        == identity(archive.root()).ok().map(|id| id.device);
    if !confirmed && same_drive {
        return Err(ReplicaError::SameDrive);
    }
    let text = serde_json::to_vec(&ReplicaMarker {
        id: id.to_owned(),
        archive: archive.id().to_owned(),
    })
    .map_err(|e| ReplicaError::Replica(e.into()))?;
    let (orchard, name) = folder(&dir, REPLICA_MARKER, true).map_err(ReplicaError::Replica)?;
    write_file(&orchard, name, &text, false).map_err(ReplicaError::Replica)
}

/// Held for as long as a run changes the replica. The marker file serves as the lock.
struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing is not enough: a program that another thread is just starting has a copy
        // of the descriptor for a moment, and the lock would stay until that is gone too.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

fn lock(root: &Dir) -> Result<Lock, ReplicaError> {
    let (dir, name) = folder(root, REPLICA_MARKER, false).map_err(ReplicaError::Replica)?;
    let file = File::from(open_at(&dir, name, OFlags::empty()).map_err(ReplicaError::Replica)?);
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Lock(file)),
        Err(Errno::WOULDBLOCK) => Err(ReplicaError::AlreadyRunning),
        Err(error) => Err(ReplicaError::Replica(error.into())),
    }
}

/// Are the folders the ones that were previewed? `None` if so.
fn drift(roots: &Roots, plan: &Plan) -> Option<Ended> {
    if roots.primary_root != plan.primary_root || roots.primary.id() != plan.primary_id {
        Some(Ended::PrimaryChanged)
    } else if roots.replica_root != plan.replica_root || roots.replica_id != plan.replica_id {
        Some(Ended::ReplicaChanged)
    } else {
        None
    }
}

/// Looks at the paths again, after something went wrong.
fn drives(primary: &Path, replica: &Path, plan: &Plan) -> Option<Ended> {
    match open_roots(primary, replica) {
        Ok(roots) => drift(&roots, plan),
        Err(ReplicaError::PrimaryUnavailable(ArchiveError::Unavailable(_))) => {
            Some(Ended::PrimaryGone)
        }
        Err(ReplicaError::PrimaryUnavailable(_)) => Some(Ended::PrimaryChanged),
        Err(ReplicaError::ReplicaUnavailable(_)) => Some(Ended::ReplicaGone),
        Err(_) => Some(Ended::ReplicaChanged),
    }
}

// ---------------------------------------------------------------- walking a tree

enum Node {
    File(Side, Identity),
    Dir,
    /// A link or a special file. Never followed.
    Other(String),
    /// Exists but could not be examined.
    Unreadable(String),
}

impl Node {
    fn describe(&self) -> String {
        match self {
            Self::File(..) => "a file".into(),
            Self::Dir => "a folder".into(),
            Self::Other(what) => what.clone(),
            Self::Unreadable(why) => format!("unreadable: {why}"),
        }
    }
}

#[derive(Default)]
struct Tree {
    nodes: BTreeMap<String, Node>,
    files: usize,
}

/// Names and what they are, without following links.
fn list(dir: &Dir) -> io::Result<Vec<(Vec<u8>, io::Result<Stat>)>> {
    let fd = open_at(dir, ".", OFlags::DIRECTORY)?;
    let mut found = Vec::new();
    for entry in rustix::fs::Dir::read_from(&fd)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            let stat = statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from);
            found.push((name.to_bytes().to_vec(), stat));
        }
    }
    Ok(found)
}

/// A failure to list the root itself comes back as `Fail::Replica`.
fn walk(root: &Dir, meter: &mut Meter) -> Result<Tree, Fail> {
    let mut tree = Tree::default();
    // Folders are opened when their turn comes, so a wide tree holds no descriptors.
    let mut folders = vec![String::new()];
    while let Some(prefix) = folders.pop() {
        let dir = if prefix.is_empty() {
            root.try_clone()?
        } else {
            // The last name is only a placeholder: `folder` hands back its parent.
            match folder(root, &format!("{prefix}/x"), false) {
                Ok((dir, _)) => dir,
                Err(error) => {
                    tree.nodes
                        .insert(prefix, Node::Unreadable(error.to_string()));
                    continue;
                }
            }
        };
        let entries = match list(&dir) {
            Ok(entries) => entries,
            Err(error) if prefix.is_empty() => return Err(error.into()),
            Err(error) => {
                tree.nodes
                    .insert(prefix, Node::Unreadable(error.to_string()));
                continue;
            }
        };
        if !prefix.is_empty() {
            tree.nodes.insert(prefix.clone(), Node::Dir);
        }
        for (raw, stat) in entries {
            meter.check()?;
            if prefix.is_empty() && raw == PRIVATE.as_bytes() {
                continue;
            }
            let text = std::str::from_utf8(&raw).ok();
            // Names that are not text get a name that no other name can have.
            let shown = text.map_or_else(
                || {
                    format!(
                        "{} (not valid text: {raw:02x?})",
                        String::from_utf8_lossy(&raw)
                    )
                },
                str::to_owned,
            );
            let path = if prefix.is_empty() {
                shown
            } else {
                format!("{prefix}/{shown}")
            };
            let node = match (stat, text) {
                // Gone since it was listed.
                (Err(error), _) if error.kind() == io::ErrorKind::NotFound => continue,
                (Err(error), _) => Node::Unreadable(error.to_string()),
                (Ok(_), None) => Node::Other("the name is not valid text".into()),
                (Ok(_), Some(name)) if prefix.is_empty() && name.to_lowercase() == PRIVATE => {
                    Node::Other("the name is Orchard's own folder in another letter case".into())
                }
                (Ok(stat), Some(_)) => match FileType::from_raw_mode(stat.st_mode) {
                    FileType::RegularFile => {
                        tree.files += 1;
                        Node::File(side(&stat), ident(&stat))
                    }
                    FileType::Directory => {
                        folders.push(path);
                        continue;
                    }
                    FileType::Symlink => Node::Other("a symbolic link".into()),
                    _ => Node::Other("neither a file nor a folder".into()),
                },
            };
            tree.nodes.insert(path, node);
            meter.item();
        }
    }
    Ok(tree)
}

// ---------------------------------------------------------------- preview

enum Verdict {
    /// No entry. True when the contents were compared.
    Equal(bool),
    Entry(Class, bool, Option<String>),
}

struct Look<'a> {
    roots: &'a Roots,
    primary: Tree,
    replica: Tree,
    clashes: HashSet<String>,
    /// What the replica's own evidence says, by path.
    records: HashMap<String, Evidence>,
    options: &'a Options,
}

/// The ids of a replica and of the archive that it belongs to.
pub fn identify(replica: &Path) -> Result<(String, String), ReplicaError> {
    let root = Dir::open_ambient_dir(replica, ambient_authority())
        .map_err(ReplicaError::ReplicaUnavailable)?;
    let marker = read_marker(&root)?;
    Ok((marker.id, marker.archive))
}

/// Looks at both folders and changes nothing on either.
pub fn preview(
    primary: &Path,
    replica: &Path,
    options: &Options,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Plan, ReplicaError> {
    let roots = open_roots(primary, replica)?;
    preview_roots(&roots, options, stop, progress)
}

fn preview_roots(
    roots: &Roots,
    options: &Options,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Plan, ReplicaError> {
    let mut meter = Meter {
        stop,
        progress,
        now: Progress::default(),
    };
    let lift = |fail: Fail, wrap: fn(io::Error) -> ReplicaError| match fail {
        Fail::Primary(error) | Fail::Replica(error) => wrap(error),
        Fail::Stopped | Fail::Stale(_) | Fail::Uncertain(_) => ReplicaError::Stopped,
    };
    let primary = walk(roots.primary.root(), &mut meter)
        .map_err(|fail| lift(fail, |e| ReplicaError::PrimaryUnavailable(e.into())))?;
    let replica = walk(&roots.replica, &mut meter)
        .map_err(|fail| lift(fail, ReplicaError::ReplicaUnavailable))?;
    if primary.files == 0 && replica.files > 0 {
        return Err(ReplicaError::PrimaryEmpty {
            replica_files: replica.files,
        });
    }
    // Only a hash run can tell whether the replica's evidence fits what is there.
    let records = if options.hash {
        roots.evidence.evidence().map_err(ReplicaError::Replica)?.0
    } else {
        Vec::new()
    };
    let look = Look {
        roots,
        clashes: clashes(&primary, &replica),
        primary,
        replica,
        // A file that arrived twice is described by its last record.
        records: records.into_iter().map(|e| (e.path.clone(), e)).collect(),
        options,
    };
    let mut totals = Totals::default();
    let mut entries = Vec::new();
    let paths: BTreeSet<&String> = look
        .primary
        .nodes
        .keys()
        .chain(look.replica.nodes.keys())
        .collect();
    for path in paths {
        meter.check().map_err(|_| ReplicaError::Stopped)?;
        let (class, proven, reason) = match look.judge(path, &mut meter) {
            Ok(None) => continue,
            Ok(Some(Verdict::Equal(true))) => {
                totals.proven_equal += 1;
                continue;
            }
            Ok(Some(Verdict::Equal(false))) => {
                totals.assumed_equal += 1;
                continue;
            }
            Ok(Some(Verdict::Entry(class, proven, reason))) => (class, proven, reason),
            Err(Fail::Stopped) => return Err(ReplicaError::Stopped),
            Err(Fail::Stale(why) | Fail::Uncertain(why)) => (Class::Uncertain, false, Some(why)),
            Err(Fail::Primary(error) | Fail::Replica(error)) => (
                Class::Uncertain,
                false,
                Some(format!("could not be read: {error}")),
            ),
        };
        match class {
            Class::New => totals.new += 1,
            Class::Changed => totals.changed += 1,
            Class::ReplicaOnly => totals.replica_only += 1,
            Class::TimestampOnly => totals.timestamp_only += 1,
            Class::Unrecorded => totals.unrecorded += 1,
            Class::Uncertain => totals.uncertain += 1,
        }
        let file = |tree: &Tree| match tree.nodes.get(path) {
            Some(Node::File(side, _)) => Some(*side),
            _ => None,
        };
        entries.push(Entry {
            path: path.clone(),
            class,
            primary: file(&look.primary),
            replica: file(&look.replica),
            proven_equal: proven,
            reason,
        });
        meter.item();
    }
    Ok(Plan {
        primary_root: roots.primary_root,
        replica_root: roots.replica_root,
        primary_id: roots.primary.id().to_owned(),
        replica_id: roots.replica_id.clone(),
        options: *options,
        entries,
        totals,
    })
}

impl Look<'_> {
    /// `None` for folders, which only matter through the files in them.
    fn judge(&self, path: &str, meter: &mut Meter) -> Result<Option<Verdict>, Fail> {
        let (a, b) = (self.primary.nodes.get(path), self.replica.nodes.get(path));
        if matches!((a, b), (Some(Node::Dir) | None, Some(Node::Dir) | None)) {
            return Ok(None);
        }
        let uncertain = |why: String| Ok(Some(Verdict::Entry(Class::Uncertain, false, Some(why))));
        if prefixes(path).any(|p| self.clashes.contains(p)) {
            return uncertain("a name on the other side differs only in case".into());
        }
        Ok(Some(match (a, b) {
            (Some(Node::File(..)), None) => match blocked(&self.replica, path) {
                Some(why) => return uncertain(why),
                None => Verdict::Entry(Class::New, false, None),
            },
            (None, Some(Node::File(..))) => match blocked(&self.primary, path) {
                Some(why) => return uncertain(why),
                None => Verdict::Entry(Class::ReplicaOnly, false, None),
            },
            (Some(Node::File(x, i)), Some(Node::File(y, j))) => {
                if i == j {
                    return uncertain(
                        "both names are one file (same device and inode), not two copies".into(),
                    );
                }
                self.compare(path, *x, *y, meter)?
            }
            (a, b) => {
                let describe = |side: &str, node: Option<&Node>| {
                    node.map(|n| format!("{side}: {}", n.describe()))
                };
                return uncertain(
                    [describe("primary", a), describe("replica", b)]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
        }))
    }

    fn compare(&self, path: &str, a: Side, b: Side, meter: &mut Meter) -> Result<Verdict, Fail> {
        let timed = !same_time(a.modified_ns, b.modified_ns, self.options.clock_slack_ns);
        if a.size != b.size {
            return Ok(Verdict::Entry(Class::Changed, false, None));
        }
        if !self.options.hash {
            return Ok(if timed {
                let why = "same size, different time; the contents were not compared";
                Verdict::Entry(Class::TimestampOnly, false, Some(why.into()))
            } else {
                Verdict::Equal(false)
            });
        }
        let open = |root: &Dir| open_file(root, path).map(|(file, _)| file);
        let left = digest(
            &mut open(self.roots.primary.root()).map_err(Fail::Primary)?,
            meter,
        )?;
        if left != digest(&mut open(&self.roots.replica)?, meter)? {
            return Ok(Verdict::Entry(Class::Changed, false, None));
        }
        let recorded = self
            .records
            .get(path)
            .is_some_and(|r| r.size == b.size && r.sha256 == left);
        Ok(match (recorded, timed) {
            (true, true) => Verdict::Entry(Class::TimestampOnly, true, None),
            (true, false) => Verdict::Equal(true),
            (false, _) => {
                let why = "the contents are equal but the replica has no evidence of it";
                Verdict::Entry(Class::Unrecorded, true, Some(why.into()))
            }
        })
    }
}

/// A file that cannot be placed because something on the other side is in the way.
fn blocked(other: &Tree, path: &str) -> Option<String> {
    prefixes(path)
        .filter(|ancestor| ancestor.len() < path.len())
        .find_map(|ancestor| match other.nodes.get(ancestor) {
            None | Some(Node::Dir) => None,
            Some(node) => Some(format!(
                "{ancestor} is {} on the other side",
                node.describe()
            )),
        })
}

/// Names that a file system which ignores case could not tell apart, and that the
/// replica does not already hold apart. Everything below them is unsafe to copy too.
/// shortcut: only case is compared, names that differ in Unicode normalization are
/// not predicted (no normalization table in the dependencies); copying one of them
/// still fails at the replica instead of overwriting, upgrade with a normalization crate.
fn clashes(primary: &Tree, replica: &Tree) -> HashSet<String> {
    let mut groups: HashMap<String, BTreeSet<&String>> = HashMap::new();
    for path in primary.nodes.keys().chain(replica.nodes.keys()) {
        groups.entry(path.to_lowercase()).or_default().insert(path);
    }
    groups
        .into_values()
        .filter(|names| {
            let mut ours = names
                .iter()
                .filter(|n| primary.nodes.contains_key(**n))
                .peekable();
            names.len() > 1
                && ours.peek().is_some()
                && !ours.all(|n| replica.nodes.contains_key(*n))
        })
        .flatten()
        .cloned()
        .collect()
}

// ---------------------------------------------------------------- apply

static PARTIAL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique per attempt, and recognizable so that leftovers can be cleaned up without
/// touching the partials that an archive keeps in the same folder.
fn partial_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "replica-{}-{nanos}-{}.part",
        std::process::id(),
        PARTIAL_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

type Done = (Outcome, Option<String>);

fn done(outcome: Outcome, reason: &str) -> Result<Done, Fail> {
    Ok((outcome, Some(reason.to_owned())))
}

fn stale<T>(reason: &str) -> Result<T, Fail> {
    Err(Fail::Stale(reason.to_owned()))
}

/// What was written to a partial, as read back from the drive.
struct Written {
    sha256: String,
    inode: u64,
}

struct Run<'a> {
    primary: &'a Dir,
    replica: &'a Dir,
    evidence: &'a Archive,
    slack: i64,
    now: &'a str,
    partials: Option<Dir>,
    store: Option<(String, Dir)>,
    /// What the primary's own evidence says, by path.
    records: Result<HashMap<String, Evidence>, String>,
    /// Displaced paths. Their evidence is dropped once, at the end of the run.
    forgotten: Vec<String>,
    meter: Meter<'a>,
}

/// Applies a previewed plan. Fails only before anything was done (other folders than
/// previewed, no marker, another run); what happens later is itemized in the report,
/// including a drive that is full, read-only or gone.
pub fn apply(
    primary: &Path,
    replica: &Path,
    plan: &Plan,
    choices: &Choices,
    now_text: &str,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Report, ReplicaError> {
    if !plain_name(now_text) {
        return Err(ReplicaError::UnsafeName(now_text.to_owned()));
    }
    let roots = open_roots(primary, replica)?;
    match drift(&roots, plan) {
        Some(Ended::PrimaryChanged) => return Err(ReplicaError::PrimaryChanged),
        Some(_) => return Err(ReplicaError::ReplicaChanged),
        None => {}
    }
    let _lock = lock(&roots.replica)?;
    Ok(apply_roots(
        &roots,
        (primary, replica),
        plan,
        choices,
        now_text,
        stop,
        progress,
    ))
}

fn apply_roots(
    roots: &Roots,
    paths: (&Path, &Path),
    plan: &Plan,
    choices: &Choices,
    now_text: &str,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Report {
    let mut run = Run {
        primary: roots.primary.root(),
        replica: &roots.replica,
        evidence: &roots.evidence,
        slack: plan.options.clock_slack_ns,
        now: now_text,
        partials: None,
        store: None,
        records: if plan
            .entries
            .iter()
            .any(|e| matches!(e.class, Class::New | Class::Changed))
        {
            // A file that arrived twice is described by its last record.
            roots
                .primary
                .evidence()
                .map(|(records, _)| records.into_iter().map(|e| (e.path.clone(), e)).collect())
                .map_err(|error| error.to_string())
        } else {
            Ok(HashMap::new())
        },
        forgotten: Vec::new(),
        meter: Meter {
            stop,
            progress,
            now: Progress::default(),
        },
    };
    let mut report = Report {
        items: Vec::with_capacity(plan.entries.len()),
        ended: None,
        displaced_run: None,
    };
    for entry in &plan.entries {
        let action = match entry.class {
            Class::New => Action::Copy,
            Class::Changed => Action::Replace,
            Class::ReplicaOnly if choices.displace_replica_only => Action::Displace,
            Class::Unrecorded => Action::Record,
            _ => Action::Leave,
        };
        let mut push = |outcome, reason: Option<String>| {
            report.items.push(Item {
                path: entry.path.clone(),
                action,
                outcome,
                reason,
            });
        };
        if report.ended.is_some() {
            push(
                Outcome::NotRun,
                Some("the run ended before this entry".into()),
            );
            continue;
        }
        // Each entry is checked against the disk right before it is acted on, which
        // is later and therefore stricter than checking everything first.
        let (outcome, reason) = match run.entry(entry, choices) {
            Ok(done) => done,
            Err(Fail::Stopped) => {
                report.ended = Some(Ended::Stopped);
                (Outcome::NotRun, Some("stopped".into()))
            }
            Err(Fail::Stale(why)) => (Outcome::Stale, Some(why)),
            Err(Fail::Uncertain(why)) => (Outcome::Uncertain, Some(why)),
            Err(Fail::Primary(error)) if error.kind() == io::ErrorKind::NotFound => {
                (Outcome::Stale, Some("the file left the primary".into()))
            }
            Err(Fail::Primary(error)) => (Outcome::Failed, Some(error.to_string())),
            Err(Fail::Replica(error)) => {
                report.ended = match error.kind() {
                    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Some(Ended::Full),
                    io::ErrorKind::ReadOnlyFilesystem => Some(Ended::ReadOnly),
                    _ => None,
                };
                (Outcome::Failed, Some(error.to_string()))
            }
        };
        // After a problem, make sure that the drives are still the ones that were previewed.
        if report.ended.is_none() && matches!(outcome, Outcome::Stale | Outcome::Failed) {
            report.ended = drives(paths.0, paths.1, plan);
        }
        push(outcome, reason);
        run.meter.item();
    }
    // One rewrite for the run. A crash before it leaves claims about files that are
    // gone, which a check reports as missing, and never the other way round.
    if step().is_ok() && !run.forgotten.is_empty() {
        let _ = forget(&roots.replica, &run.forgotten);
    }
    report.displaced_run = run.store.map(|(name, _)| name);
    report
}

impl Run<'_> {
    fn entry(&mut self, entry: &Entry, choices: &Choices) -> Result<Done, Fail> {
        self.meter.check()?;
        if !usable(&entry.path) {
            return done(Outcome::Failed, "not a safe relative path");
        }
        match (entry.class, entry.primary, entry.replica) {
            (Class::Uncertain, ..) => done(Outcome::Skipped, "uncertain, nothing was done"),
            (Class::TimestampOnly, ..) => done(Outcome::Skipped, "times are only reported"),
            (Class::ReplicaOnly, ..) if !choices.displace_replica_only => {
                done(Outcome::Skipped, "replica-only files are only reported")
            }
            (Class::Unrecorded, Some(a), Some(b)) => self.record(entry, a, b),
            (Class::New, Some(new), None) => self.write(entry, new, None),
            (Class::Changed, Some(new), Some(old)) => self.write(entry, new, Some(old)),
            (Class::ReplicaOnly, None, Some(old)) => self.displace(entry, old),
            _ => done(Outcome::Failed, "the plan entry is incomplete"),
        }
    }

    /// Only the run that holds the lock gets here, so every leftover is from a dead run.
    fn partials(&mut self) -> Result<Dir, Fail> {
        let dir = match self.partials.take() {
            Some(dir) => dir,
            None => {
                // The last name is only a placeholder: `folder` hands back its parent.
                let (dir, _) = folder(self.replica, &format!("{PARTIALS}/x"), true)?;
                for (name, _) in list(&dir)? {
                    if name.starts_with(b"replica-")
                        && name.ends_with(b".part")
                        && let Ok(name) = std::str::from_utf8(&name)
                    {
                        let _ = dir.remove_file(name);
                    }
                }
                dir
            }
        };
        Ok(self.partials.insert(dir).try_clone()?)
    }

    /// A folder of its own for this run. A name that is taken gets a number.
    fn store(&mut self) -> Result<Dir, Fail> {
        if let Some((_, dir)) = &self.store {
            return Ok(dir.try_clone()?);
        }
        let (parent, _) = folder(self.replica, &format!("{DISPLACED}/x"), true)?;
        for number in 1.. {
            let name = match number {
                1 => self.now.to_owned(),
                n => format!("{}-{n}", self.now),
            };
            match parent.create_dir(&name) {
                Ok(()) => {
                    sync_dir(&parent)?;
                    let dir = open_dir_at(&parent, &name)?;
                    self.store = Some((name, dir.try_clone()?));
                    return Ok(dir);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        unreachable!("numbering never ends")
    }

    fn check(&self, entry: &Entry, primary: State, replica: State) -> Result<(), Fail> {
        if state(self.primary, &entry.path).map_err(Fail::Primary)? != primary {
            return stale("the primary changed since the preview");
        }
        if state(self.replica, &entry.path)? != replica {
            return stale("the replica changed since the preview");
        }
        Ok(())
    }

    /// Proves again that two files are equal, and then says so in the replica's evidence.
    fn record(&mut self, entry: &Entry, a: Side, b: Side) -> Result<Done, Fail> {
        self.check(entry, State::File(a), State::File(b))?;
        let (mut left, _) = open_file(self.primary, &entry.path).map_err(Fail::Primary)?;
        let (mut right, _) = open_file(self.replica, &entry.path)?;
        let sha256 = digest(&mut left, &mut self.meter)?;
        if sha256 != digest(&mut right, &mut self.meter)? {
            return stale("the contents differ now");
        }
        step()?;
        self.evidence.record(&Evidence {
            path: entry.path.clone(),
            source: entry.path.clone(),
            size: b.size,
            modified_ns: b.modified_ns,
            sha256,
            verified: unix_ms(),
        })?;
        Ok((Outcome::Verified, None))
    }

    fn write(&mut self, entry: &Entry, new: Side, old: Option<Side>) -> Result<Done, Fail> {
        self.check(
            entry,
            State::File(new),
            old.map_or(State::Absent, State::File),
        )?;
        step()?;
        let partials = self.partials()?;
        let name = partial_name();
        let result = self.fill(&partials, &name, entry, new).and_then(|written| {
            self.publish(&partials, &name, entry, old, &written)
                .map(|()| written)
        });
        let written = match result {
            Ok(written) => written,
            Err(fail) => {
                tidy(&partials, &name);
                return Err(fail);
            }
        };
        self.evidence.record(&Evidence {
            path: entry.path.clone(),
            source: entry.path.clone(),
            size: new.size,
            modified_ns: new.modified_ns,
            sha256: written.sha256,
            verified: unix_ms(),
        })?;
        Ok((Outcome::Verified, None))
    }

    /// Copies the source into a new partial and proves that it arrived.
    fn fill(
        &mut self,
        partials: &Dir,
        name: &str,
        entry: &Entry,
        want: Side,
    ) -> Result<Written, Fail> {
        let (mut src, stat) = open_file(self.primary, &entry.path).map_err(Fail::Primary)?;
        if side(&stat) != want {
            return stale("the primary changed since the preview");
        }
        let mut out = partials
            .open_with(name, OpenOptions::new().write(true).create_new(true))?
            .into_std();
        let (mut hash, mut total) = (Sha256::new(), 0_u64);
        let mut buffer = vec![0; BUFFER];
        loop {
            self.meter.check()?;
            let count = match src.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(Fail::Primary(error)),
            };
            total += count as u64;
            if total > want.size {
                return stale("the primary changed while it was copied");
            }
            out.write_all(&buffer[..count])?;
            hash.update(&buffer[..count]);
            self.meter.bytes(count as u64);
        }
        if total != want.size
            || state(self.primary, &entry.path).map_err(Fail::Primary)? != State::File(want)
        {
            return stale("the primary changed while it was copied");
        }
        out.set_modified(to_time(want.modified_ns))?;
        out.sync_all()?;
        drop(out);
        let sha256 = format!("{:x}", hash.finalize());
        // The evidence says what this file held when it arrived. A different content
        // under the same size, or under the same time, means that the primary is the
        // damaged side, and a damaged file must not overwrite anything.
        let records = self.records.as_ref().map_err(|error| {
            Fail::Uncertain(format!("the primary's evidence cannot be read: {error}"))
        })?;
        if let Some(record) = records.get(&entry.path)
            && record.sha256 != sha256
            && (record.size == want.size || record.modified_ns == want.modified_ns)
        {
            return Err(Fail::Uncertain(
                "the primary file differs from the evidence recorded for it, it may be damaged"
                    .into(),
            ));
        }
        let mut back = partials.open(name)?.into_std();
        let landed = side(&fstat(&back)?);
        if digest(&mut back, &mut self.meter)? != sha256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the replica returned different data than was written",
            )
            .into());
        }
        if landed.size != want.size || !same_time(landed.modified_ns, want.modified_ns, self.slack)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the replica's file system does not keep the modification time",
            )
            .into());
        }
        step()?;
        #[allow(clippy::unnecessary_cast)]
        Ok(Written {
            sha256,
            inode: fstat(&back)?.st_ino as u64,
        })
    }

    /// Puts the finished partial under its name. The file that was there is first
    /// secured in the displaced folder, so only an old file ever lands there.
    fn publish(
        &mut self,
        partials: &Dir,
        name: &str,
        entry: &Entry,
        old: Option<Side>,
        written: &Written,
    ) -> Result<(), Fail> {
        let (dir, target) = folder(self.replica, &entry.path, true)?;
        let Some(old) = old else {
            match rename_noreplace(partials, name, &dir, target) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return stale("the replica has a file under this name now");
                }
                other => other?,
            }
            return self.landed(&dir, target, written);
        };
        let store = self.store()?;
        let (slot_dir, slot) = folder(&store, &entry.path, true)?;
        step()?;
        let linked = if atomic_fs() {
            linkat(&dir, target, &slot_dir, slot, AtFlags::empty())
        } else {
            Err(Errno::NOSYS)
        };
        match linked {
            Ok(()) => {
                // Same file under two names: the old content is safe, and one that is
                // not the previewed file is never replaced.
                if side(&stat_at(&slot_dir, slot)?) != old {
                    let _ = slot_dir.remove_file(slot);
                    return stale("the replica changed since the preview");
                }
                // The old content must be safe on the drive before the name changes.
                sync_dir(&slot_dir)?;
                step()?;
                trace(|| "replace".into());
                partials.rename(name, &dir, target)?;
            }
            Err(Errno::EXIST) => return Err(io::Error::from(io::ErrorKind::AlreadyExists).into()),
            // No hard links on this file system: move the old file away, then the new one in.
            // A crash between the two leaves the name missing and the old file in the store.
            Err(_) => {
                rename_noreplace(&dir, target, &slot_dir, slot)?;
                if side(&stat_at(&slot_dir, slot)?) != old {
                    let _ = rename_noreplace(&slot_dir, slot, &dir, target);
                    return stale("the replica changed since the preview");
                }
                sync_dir(&slot_dir)?;
                step()?;
                trace(|| "replace".into());
                rename_noreplace(partials, name, &dir, target)?;
            }
        }
        self.landed(&dir, target, written)
    }

    /// The name must hold the very file that was read back, not another one.
    fn landed(&self, dir: &Dir, target: &str, written: &Written) -> Result<(), Fail> {
        sync_dir(dir)?;
        #[allow(clippy::unnecessary_cast)]
        if stat_at(dir, target)?.st_ino as u64 != written.inode {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "another file is under this name",
            )
            .into());
        }
        Ok(())
    }

    fn displace(&mut self, entry: &Entry, old: Side) -> Result<Done, Fail> {
        self.check(entry, State::Absent, State::File(old))?;
        let store = self.store()?;
        let (slot_dir, slot) = folder(&store, &entry.path, true)?;
        let (dir, target) = folder(self.replica, &entry.path, false)?;
        step()?;
        rename_noreplace(&dir, target, &slot_dir, slot)?;
        sync_dir(&dir)?;
        sync_dir(&slot_dir)?;
        self.forgotten.push(entry.path.clone());
        if state(self.replica, &entry.path)? != State::Absent
            || side(&stat_at(&slot_dir, slot)?) != old
        {
            return done(
                Outcome::Failed,
                "the file is not where it should be after the move",
            );
        }
        Ok((Outcome::Verified, None))
    }
}

/// Drops what the replica's evidence says about files that were displaced.
fn forget(root: &Dir, paths: &[String]) -> io::Result<()> {
    let text = match root.read(MANIFEST) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let kept: Vec<u8> = text
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| {
            !serde_json::from_slice::<Evidence>(line).is_ok_and(|e| paths.contains(&e.path))
        })
        .flatten()
        .copied()
        .collect();
    if kept.len() == text.len() {
        return Ok(());
    }
    let (dir, name) = folder(root, MANIFEST, false)?;
    trace(|| "rewrite".into());
    write_file(&dir, name, &kept, true)
}

// ---------------------------------------------------------------- displaced files

/// Everything that can be restored, sorted by run and path.
pub fn displaced(replica: &Path) -> Result<Vec<Displaced>, ReplicaError> {
    let root = Dir::open_ambient_dir(replica, ambient_authority())
        .map_err(ReplicaError::ReplicaUnavailable)?;
    let store = match folder(&root, &format!("{DISPLACED}/x"), false) {
        Ok((store, _)) => store,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ReplicaError::Replica(error)),
    };
    let mut meter = Meter {
        stop: &AtomicBool::new(false),
        progress: &mut |_| {},
        now: Progress::default(),
    };
    let tree = match walk(&store, &mut meter) {
        Ok(tree) => tree,
        Err(Fail::Primary(error) | Fail::Replica(error)) => {
            return Err(ReplicaError::Replica(error));
        }
        Err(Fail::Stopped | Fail::Stale(_) | Fail::Uncertain(_)) => {
            return Err(ReplicaError::Stopped);
        }
    };
    let mut found: Vec<Displaced> = tree
        .nodes
        .into_iter()
        .filter_map(|(path, node)| match (path.split_once('/'), node) {
            // What a killed restore left in the way is not a file that was displaced.
            (Some(_), Node::File(..)) if path.rsplit('/').next() == Some(SWAP) => None,
            (Some((run, rest)), Node::File(found, _)) => Some(Displaced {
                run: run.to_owned(),
                path: rest.to_owned(),
                size: found.size,
                modified_ns: found.modified_ns,
            }),
            _ => None,
        })
        .collect();
    found.sort_by(|a, b| (&a.run, &a.path).cmp(&(&b.run, &b.path)));
    Ok(found)
}

/// Puts one displaced file back. A file that is there now takes its place in the
/// displaced folder, so that nothing is ever lost by restoring.
pub fn restore(
    replica: &Path,
    archive_id: &str,
    displaced_run: &str,
    path: &str,
    stop: &AtomicBool,
) -> Result<(), ReplicaError> {
    if !plain_name(displaced_run) {
        return Err(ReplicaError::UnsafeName(displaced_run.to_owned()));
    }
    if !usable(path) {
        return Err(ReplicaError::UnsafeName(path.to_owned()));
    }
    if stop.load(Ordering::Relaxed) {
        return Err(ReplicaError::Stopped);
    }
    let root = Dir::open_ambient_dir(replica, ambient_authority())
        .map_err(ReplicaError::ReplicaUnavailable)?;
    let marker = read_marker(&root)?;
    if marker.archive != archive_id {
        return Err(ReplicaError::WrongReplica);
    }
    let _lock = lock(&root)?;
    let slot = format!("{DISPLACED}/{displaced_run}/{path}");
    if !matches!(state(&root, &slot), Ok(State::File(_))) {
        return Err(ReplicaError::NotDisplaced);
    }
    let replaced = match state(&root, path).map_err(ReplicaError::Replica)? {
        State::Other => return Err(ReplicaError::Conflict),
        found => found != State::Absent,
    };
    let result = (|| {
        let (slot_dir, slot_name) = folder(&root, &slot, false)?;
        keep_swapped(&slot_dir)?;
        let mut quiet = |_: Progress| {};
        let mut meter = Meter {
            stop,
            progress: &mut quiet,
            now: Progress::default(),
        };
        // Read before anything moves, so that a damaged file never replaces a good one.
        let (mut held, stat) = open_file(&root, &slot)?;
        let held_side = side(&stat);
        let sha256 = digest(&mut held, &mut meter)?;
        drop(held);
        let evidence = Archive::of_replica(root.try_clone()?, marker.id.clone());
        let (records, _) = evidence.evidence()?;
        // A record that fits neither the size nor the time is about another file.
        let about_it: Vec<_> = records
            .iter()
            .filter(|r| r.path == path)
            .filter(|r| r.size == held_side.size || r.modified_ns == held_side.modified_ns)
            .collect();
        let recorded = about_it
            .iter()
            .find(|r| r.size == held_side.size && r.sha256 == sha256);
        if recorded.is_none() && !about_it.is_empty() {
            return Err(Fail::Uncertain("the file differs from its evidence".into()));
        }
        let (dir, target) = folder(&root, path, true)?;
        if replaced {
            swap((&slot_dir, slot_name), (&dir, target))?;
        } else {
            step()?;
            rename_noreplace(&slot_dir, slot_name, &dir, target)?;
        }
        sync_dir(&dir)?;
        sync_dir(&slot_dir)?;
        // The evidence about this name described the other file. Say what is there now.
        let (_, stat) = open_file(&root, path)?;
        let found = side(&stat);
        evidence.record(&Evidence {
            path: path.to_owned(),
            source: recorded.map_or(path, |r| r.source.as_str()).to_owned(),
            size: found.size,
            modified_ns: found.modified_ns,
            sha256,
            verified: unix_ms(),
        })?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(()),
        Err(Fail::Replica(error) | Fail::Primary(error)) => Err(ReplicaError::Replica(error)),
        Err(Fail::Uncertain(_)) => Err(ReplicaError::Mismatch),
        Err(Fail::Stopped | Fail::Stale(_)) => Err(ReplicaError::Stopped),
    }
}

/// A killed restore can leave the file that was in the way under `SWAP`. It gets a name
/// of its own, so that it is not lost, blocks no later restore and is not taken for a
/// file that was displaced under that name.
fn keep_swapped(dir: &Dir) -> io::Result<()> {
    match stat_at(dir, SWAP) {
        Ok(_) => {
            let count = PARTIAL_COUNTER.fetch_add(1, Ordering::Relaxed);
            rename_noreplace(dir, SWAP, dir, &format!("recovered-{}-{count}", unix_ms()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::{Depth, Problem, verify};
    use std::fs::{self, FileTimes, Permissions};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt, symlink};
    use std::path::PathBuf;

    static GO: AtomicBool = AtomicBool::new(false);
    const DISPLACE: Choices = Choices {
        displace_replica_only: true,
    };
    /// SHA-256 of "hello".
    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    /// An archive and a replica of it.
    struct Pair {
        dir: tempfile::TempDir,
        primary: PathBuf,
        replica: PathBuf,
    }

    impl Pair {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (primary, replica) = (dir.path().join("p"), dir.path().join("r"));
            fs::create_dir(&primary).unwrap();
            fs::create_dir(&replica).unwrap();
            Archive::create(&primary, "arch").unwrap();
            create_replica(&primary, &replica, "rep", true).unwrap();
            Self {
                dir,
                primary,
                replica,
            }
        }

        fn plan_with(&self, options: Options) -> Result<Plan, ReplicaError> {
            preview(&self.primary, &self.replica, &options, &GO, &mut |_| {})
        }

        fn plan(&self, hash: bool) -> Plan {
            self.plan_with(Options {
                hash,
                clock_slack_ns: 0,
            })
            .unwrap()
        }

        /// Applies and proves along the way that the primary stayed as it was.
        fn apply(&self, plan: &Plan, choices: Choices, now: &str) -> Report {
            let before = snapshot(&self.primary);
            let report = apply(
                &self.primary,
                &self.replica,
                plan,
                &choices,
                now,
                &GO,
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(snapshot(&self.primary), before, "the primary changed");
            report
        }

        fn sync(&self) -> Report {
            let report = self.apply(&self.plan(true), DISPLACE, "sync");
            assert!(
                report.items.iter().all(|i| i.outcome == Outcome::Verified),
                "{report:?}"
            );
            report
        }
    }

    impl Drop for Pair {
        fn drop(&mut self) {
            unlock(self.dir.path());
        }
    }

    fn unlock(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            let _ = fs::set_permissions(path, Permissions::from_mode(0o755));
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                unlock(&entry.path());
            }
        } else if meta.is_file() {
            let _ = fs::set_permissions(path, Permissions::from_mode(0o644));
        }
    }

    /// Permission tests prove nothing for a user that ignores permissions.
    fn permissions_enforced() -> bool {
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, Permissions::from_mode(0o000)).unwrap();
        let enforced = fs::read_dir(&locked).is_err();
        fs::set_permissions(&locked, Permissions::from_mode(0o755)).unwrap();
        if !enforced {
            eprintln!("permissions are not enforced for this user, test skipped");
        }
        enforced
    }

    fn touch(path: &Path, secs: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    fn put(root: &Path, path: &str, data: &[u8], secs: u64) {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, data).unwrap();
        touch(&full, secs);
    }

    fn mtime(path: PathBuf) -> i64 {
        fs::metadata(path).unwrap().mtime()
    }

    /// Every name, kind, size, time and content below a folder.
    fn snapshot(root: &Path) -> BTreeMap<String, String> {
        fn visit(root: &Path, at: &Path, out: &mut BTreeMap<String, String>) {
            for entry in fs::read_dir(at).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let meta = fs::symlink_metadata(&path).unwrap();
                let when = (meta.mtime(), meta.mtime_nsec());
                let line = if meta.is_symlink() {
                    format!("link {:?}", fs::read_link(&path).unwrap())
                } else if meta.is_dir() {
                    visit(root, &path, out);
                    format!("dir {when:?}")
                } else {
                    format!("file {} {when:?} {:?}", meta.len(), fs::read(&path).ok())
                };
                out.insert(name, line);
            }
        }
        let mut out = BTreeMap::new();
        visit(root, root, &mut out);
        out
    }

    fn classes(plan: &Plan) -> Vec<(&str, Class)> {
        plan.entries
            .iter()
            .map(|e| (e.path.as_str(), e.class))
            .collect()
    }

    fn class_of(plan: &Plan, path: &str) -> Option<Class> {
        plan.entries
            .iter()
            .find(|e| e.path == path)
            .map(|e| e.class)
    }

    fn outcome(report: &Report, path: &str) -> Outcome {
        report
            .items
            .iter()
            .find(|i| i.path == path)
            .unwrap()
            .outcome
    }

    fn outcomes(report: &Report) -> Vec<Outcome> {
        report.items.iter().map(|i| i.outcome).collect()
    }

    /// The contents of every file in the replica, except unfinished partials.
    fn contents(root: &Path) -> Vec<Vec<u8>> {
        snapshot(root)
            .keys()
            .filter(|name| !name.starts_with(".orchard/partial"))
            .filter_map(|name| fs::read(root.join(name)).ok())
            .collect()
    }

    fn displaced_files(pair: &Pair) -> Vec<Displaced> {
        displaced(&pair.replica).unwrap()
    }

    fn partials_left(pair: &Pair) -> usize {
        fs::read_dir(pair.replica.join(PARTIALS)).map_or(0, Iterator::count)
    }

    // ------------------------------------------------------------ preview

    #[test]
    fn preview_changes_nothing_on_either_side() {
        let pair = Pair::new();
        put(&pair.primary, "new.txt", b"new", 10);
        put(&pair.primary, "same.txt", b"same", 20);
        put(&pair.primary, "chg.txt", b"longer", 30);
        put(&pair.primary, "ts.txt", b"abcd", 40);
        put(&pair.primary, "sub/deep.txt", b"deep", 50);
        symlink("same.txt", pair.primary.join("link")).unwrap();
        put(&pair.replica, "same.txt", b"same", 20);
        put(&pair.replica, "chg.txt", b"old", 5);
        put(&pair.replica, "ts.txt", b"abcd", 99);
        put(&pair.replica, "only.txt", b"only", 7);
        put(&pair.replica, "sub/only.txt", b"o", 8);
        put(&pair.replica, ".orchard/displaced/run/x.txt", b"x", 9);
        put(
            &pair.replica,
            ".orchard/partial/replica-1-2-3.part",
            b"half",
            9,
        );
        let before = (snapshot(&pair.primary), snapshot(&pair.replica));
        for hash in [false, true] {
            assert!(!pair.plan(hash).entries.is_empty());
            assert_eq!(before, (snapshot(&pair.primary), snapshot(&pair.replica)));
        }
    }

    #[test]
    fn every_class_is_found_sorted_counted_and_serializable() {
        let pair = Pair::new();
        put(&pair.primary, "new.txt", b"new", 10);
        put(&pair.primary, "same.txt", b"same", 20);
        put(&pair.primary, "chg.txt", b"longer", 30);
        put(&pair.primary, "ts.txt", b"abcd", 40);
        put(&pair.primary, "fd", b"file here", 1);
        put(&pair.primary, "df/y", b"y", 1);
        symlink("same.txt", pair.primary.join("link")).unwrap();
        put(&pair.replica, "same.txt", b"same", 20);
        put(&pair.replica, "chg.txt", b"old", 5);
        put(&pair.replica, "ts.txt", b"abcd", 99);
        put(&pair.replica, "only.txt", b"only", 7);
        put(&pair.replica, "fd/x", b"x", 1);
        put(&pair.replica, "df", b"file there", 1);

        let plan = pair.plan(false);
        assert_eq!(
            classes(&plan),
            [
                ("chg.txt", Class::Changed),
                ("df", Class::Uncertain),
                ("df/y", Class::Uncertain),
                ("fd", Class::Uncertain),
                ("fd/x", Class::Uncertain),
                ("link", Class::Uncertain),
                ("new.txt", Class::New),
                ("only.txt", Class::ReplicaOnly),
                ("ts.txt", Class::TimestampOnly),
            ]
        );
        let totals = Totals {
            new: 1,
            changed: 1,
            replica_only: 1,
            timestamp_only: 1,
            unrecorded: 0,
            uncertain: 5,
            assumed_equal: 1,
            proven_equal: 0,
        };
        assert_eq!(plan.totals, totals);
        let ts = plan.entries.iter().find(|e| e.path == "ts.txt").unwrap();
        assert!(
            !ts.proven_equal,
            "default mode must not claim equal contents"
        );
        let chg = plan.entries.iter().find(|e| e.path == "chg.txt").unwrap();
        assert_eq!(
            chg.primary,
            Some(Side {
                size: 6,
                modified_ns: 30_000_000_000
            })
        );
        assert_eq!(
            chg.replica,
            Some(Side {
                size: 3,
                modified_ns: 5_000_000_000
            })
        );
        let text = serde_json::to_string(&plan).unwrap();
        assert_eq!(serde_json::from_str::<Plan>(&text).unwrap(), plan);
        assert_eq!(
            (plan.primary_id.as_str(), plan.replica_id.as_str()),
            ("arch", "rep")
        );
        assert_ne!(plan.primary_root, plan.replica_root);
        // Hashing reads what the default only assumes.
        let hashed = pair.plan(true).totals;
        assert_eq!(
            (hashed.assumed_equal, hashed.proven_equal, hashed.unrecorded),
            (0, 0, 2)
        );
    }

    #[test]
    fn the_clock_slack_hides_small_time_differences() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"abcd", 100);
        put(&pair.replica, "a.txt", b"abcd", 101);
        assert_eq!(
            class_of(&pair.plan(false), "a.txt"),
            Some(Class::TimestampOnly)
        );
        let slack = Options {
            hash: false,
            clock_slack_ns: 2_000_000_000,
        };
        assert!(pair.plan_with(slack).unwrap().entries.is_empty());
    }

    #[test]
    fn hash_mode_catches_same_size_corruption_that_the_default_does_not_claim_to() {
        let pair = Pair::new();
        put(&pair.primary, "photo.jpg", b"0123456789", 100);
        put(&pair.replica, "photo.jpg", b"0123456780", 100);
        assert!(pair.plan(false).entries.is_empty());
        assert_eq!(
            class_of(&pair.plan(true), "photo.jpg"),
            Some(Class::Changed)
        );
        // Equal contents with another time are proven equal only when hashing.
        put(&pair.replica, "photo.jpg", b"0123456789", 200);
        assert!(pair.plan(true).entries[0].proven_equal);
        assert!(!pair.plan(false).entries[0].proven_equal);
    }

    #[test]
    fn a_damaged_primary_file_is_never_copied_over_a_good_replica_file() {
        let pair = Pair::new();
        let archive = Archive::open(&pair.primary, "arch").unwrap();
        let second = 1_000_000_000;
        for name in ["rot.txt", "resized.txt", "edited.txt", "none.txt"] {
            put(&pair.primary, name, b"jello", 1);
            put(&pair.replica, name, b"hello", 1);
            if name != "none.txt" {
                archive
                    .record(&Evidence {
                        path: name.into(),
                        source: name.into(),
                        size: 5,
                        modified_ns: second,
                        sha256: HELLO.into(),
                        verified: 0,
                    })
                    .unwrap();
            }
        }
        // Another size and time, as an edit does: nothing is claimed about it. The
        // size differs from the record but the time does not: that is a damaged file.
        put(&pair.primary, "edited.txt", b"edited", 2);
        put(&pair.primary, "resized.txt", b"cut", 1);
        // Preview does not look at the evidence: apply does, as the file is read.
        let plan = pair.plan(true);
        assert_eq!(plan.totals.changed, 4);
        let report = pair.apply(&plan, DISPLACE, "run");
        for name in ["rot.txt", "resized.txt"] {
            assert_eq!(outcome(&report, name), Outcome::Uncertain, "{name}");
            let item = report.items.iter().find(|i| i.path == name).unwrap();
            assert!(item.reason.as_deref().unwrap().contains("damaged"));
            assert_eq!(fs::read(pair.replica.join(name)).unwrap(), b"hello");
        }
        assert_eq!(outcome(&report, "edited.txt"), Outcome::Verified);
        assert_eq!(outcome(&report, "none.txt"), Outcome::Verified);
        assert_eq!(
            fs::read(pair.replica.join("edited.txt")).unwrap(),
            b"edited"
        );
        assert_eq!(fs::read(pair.replica.join("none.txt")).unwrap(), b"jello");
        assert_eq!(partials_left(&pair), 0);
        assert!(
            displaced_files(&pair)
                .iter()
                .all(|d| !d.path.contains("rot"))
        );
        // A record that cannot be read is no reason to trust the file.
        if permissions_enforced() {
            let manifest = pair.primary.join(MANIFEST);
            put(&pair.primary, "rot.txt", b"jello", 1);
            let plan = pair.plan(true);
            fs::set_permissions(&manifest, Permissions::from_mode(0o000)).unwrap();
            let report = apply(
                &pair.primary,
                &pair.replica,
                &plan,
                &DISPLACE,
                "again",
                &GO,
                &mut |_| {},
            )
            .unwrap();
            fs::set_permissions(&manifest, Permissions::from_mode(0o644)).unwrap();
            let item = report.items.iter().find(|i| i.path == "rot.txt").unwrap();
            assert_eq!(item.outcome, Outcome::Uncertain);
            assert!(item.reason.as_deref().unwrap().contains("cannot be read"));
        }
    }

    #[test]
    fn names_that_are_not_text_are_uncertain_and_never_merged() {
        let pair = Pair::new();
        put(&pair.primary, "ok.txt", b"ok", 1);
        for (root, name) in [
            (&pair.primary, &b"\xff.txt"[..]),
            (&pair.primary, b"\xfe.txt"),
            (&pair.replica, b"\xff.txt"),
        ] {
            fs::write(root.join(std::ffi::OsStr::from_bytes(name)), b"x").unwrap();
        }
        let plan = pair.plan(true);
        let odd: Vec<_> = plan.entries.iter().filter(|e| e.path != "ok.txt").collect();
        assert_eq!(odd.len(), 2, "{plan:?}");
        assert!(odd.iter().all(|e| e.class == Class::Uncertain));
        let report = pair.apply(&plan, DISPLACE, "run");
        assert!(
            !report
                .items
                .iter()
                .any(|i| i.outcome == Outcome::Verified && i.path != "ok.txt")
        );
        assert_eq!(
            fs::read_dir(&pair.replica).unwrap().count(),
            3,
            "ok.txt, the odd file and .orchard"
        );
    }

    #[test]
    fn names_that_differ_only_in_case_are_uncertain_and_so_is_everything_below() {
        let pair = Pair::new();
        put(&pair.primary, "Foo.txt", b"1", 1);
        put(&pair.replica, "foo.txt", b"1", 1);
        put(&pair.primary, "Dir/x.txt", b"1", 1);
        put(&pair.replica, "dir/y.txt", b"1", 1);
        put(&pair.primary, "A.txt", b"1", 1);
        put(&pair.primary, "a.txt", b"2", 1);
        put(&pair.primary, "fine.txt", b"2", 1);
        let plan = pair.plan(false);
        assert_eq!(
            classes(&plan),
            [
                ("A.txt", Class::Uncertain),
                ("Dir/x.txt", Class::Uncertain),
                ("Foo.txt", Class::Uncertain),
                ("a.txt", Class::Uncertain),
                ("dir/y.txt", Class::Uncertain),
                ("fine.txt", Class::New),
                ("foo.txt", Class::Uncertain),
            ]
        );
        // The replica holding both names apart proves that it can.
        put(&pair.replica, "A.txt", b"1", 1);
        put(&pair.replica, "a.txt", b"2", 1);
        assert_eq!(class_of(&pair.plan(false), "A.txt"), None);
    }

    #[test]
    fn orchards_own_folder_is_off_limits_in_every_letter_case() {
        let pair = Pair::new();
        put(&pair.primary, "ok.txt", b"ok", 1);
        put(&pair.primary, ".ORCHARD/x", b"x", 1);
        let mut plan = pair.plan(false);
        assert_eq!(
            classes(&plan),
            [(".ORCHARD", Class::Uncertain), ("ok.txt", Class::New)]
        );
        let outside = tempfile::tempdir().unwrap();
        let side = Some(Side {
            size: 2,
            modified_ns: 1_000_000_000,
        });
        plan.entries.clear();
        for path in [
            "../evil",
            "/etc/evil",
            "a/../../evil",
            ".orchard/x",
            ".OrChArD/x",
            "",
            "a//b",
            "a/",
        ] {
            plan.entries.push(Entry {
                path: path.to_owned(),
                class: Class::New,
                primary: side,
                replica: None,
                proven_equal: false,
                reason: None,
            });
        }
        let report = pair.apply(&plan, DISPLACE, "run");
        assert!(
            report.items.iter().all(|i| i.outcome == Outcome::Failed),
            "{report:?}"
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(!pair.dir.path().join("evil").exists());
    }

    #[test]
    fn nothing_below_an_unreadable_folder_looks_new_or_deleted() {
        if !permissions_enforced() {
            return;
        }
        let pair = Pair::new();
        put(&pair.primary, "ok.txt", b"ok", 1);
        put(&pair.primary, "locked/secret.txt", b"s", 1);
        put(&pair.replica, "ok.txt", b"ok", 1);
        put(&pair.replica, "locked/secret.txt", b"s", 1);
        put(&pair.replica, "locked/deeper/more.txt", b"m", 1);
        put(&pair.replica, "other.txt", b"o", 1);
        // The other direction: the replica side cannot be looked at.
        put(&pair.primary, "hidden/a.txt", b"a", 1);
        put(&pair.replica, "hidden/b.txt", b"b", 1);
        fs::set_permissions(pair.primary.join("locked"), Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(pair.replica.join("hidden"), Permissions::from_mode(0o000)).unwrap();
        let plan = pair.plan(false);
        assert_eq!(
            classes(&plan),
            [
                ("hidden", Class::Uncertain),
                ("hidden/a.txt", Class::Uncertain),
                ("locked", Class::Uncertain),
                ("locked/deeper/more.txt", Class::Uncertain),
                ("locked/secret.txt", Class::Uncertain),
                ("other.txt", Class::ReplicaOnly),
            ]
        );
        let report = pair.apply(&plan, DISPLACE, "run");
        assert_eq!(outcome(&report, "other.txt"), Outcome::Verified);
        assert!(pair.replica.join("locked/deeper/more.txt").exists());
    }

    #[test]
    fn a_file_that_cannot_be_read_is_uncertain_when_hashing() {
        if !permissions_enforced() {
            return;
        }
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"aaaa", 1);
        put(&pair.replica, "a.txt", b"aaaa", 1);
        fs::set_permissions(pair.primary.join("a.txt"), Permissions::from_mode(0o000)).unwrap();
        let plan = pair.plan(true);
        assert_eq!(classes(&plan), [("a.txt", Class::Uncertain)]);
        assert!(
            plan.entries[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("could not be read")
        );
        assert!(pair.plan(false).entries.is_empty());
    }

    #[test]
    fn preview_can_be_stopped_and_reports_progress() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        let stopped = AtomicBool::new(true);
        let result = preview(
            &pair.primary,
            &pair.replica,
            &Options::default(),
            &stopped,
            &mut |_| {},
        );
        assert!(matches!(result, Err(ReplicaError::Stopped)));
        let mut last = Progress::default();
        preview(
            &pair.primary,
            &pair.replica,
            &Options::default(),
            &GO,
            &mut |p| last = p,
        )
        .unwrap();
        assert!(last.items >= 1);
    }

    // ------------------------------------------------------------ the two drives

    #[test]
    fn pairs_of_folders_that_make_no_sense_are_refused_each_with_its_own_error() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        let run = |p: &Path, r: &Path| preview(p, r, &Options::default(), &GO, &mut |_| {});
        let (p, r) = (&pair.primary, &pair.replica);
        assert!(matches!(run(p, p), Err(ReplicaError::Alias)));
        let spelled = PathBuf::from(format!("{}/../p", p.display()));
        assert!(matches!(run(p, &spelled), Err(ReplicaError::Alias)));
        let link = pair.dir.path().join("link");
        symlink(p, &link).unwrap();
        assert!(matches!(run(&link, p), Err(ReplicaError::Alias)));
        assert!(run(&link, r).is_ok());
        let inner = p.join("inner");
        fs::create_dir(&inner).unwrap();
        assert!(matches!(run(p, &inner), Err(ReplicaError::Nested)));
        Archive::create(&inner, "inner").unwrap();
        assert!(matches!(run(&inner, p), Err(ReplicaError::Nested)));
        let to_inner = pair.dir.path().join("to_inner");
        symlink(&inner, &to_inner).unwrap();
        assert!(matches!(run(p, &to_inner), Err(ReplicaError::Nested)));
        let missing = pair.dir.path().join("missing");
        assert!(matches!(
            run(&missing, r),
            Err(ReplicaError::PrimaryUnavailable(_))
        ));
        assert!(matches!(
            run(p, &missing),
            Err(ReplicaError::ReplicaUnavailable(_))
        ));
        assert!(!missing.exists(), "a missing replica must not be created");
    }

    #[test]
    fn a_primary_that_is_not_the_archive_is_unavailable() {
        let pair = Pair::new();
        // An unmounted drive leaves an empty folder, perhaps with a stray file.
        let bare = pair.dir.path().join("bare");
        fs::create_dir(&bare).unwrap();
        put(&bare, "stray.txt", b"x", 1);
        let result = preview(&bare, &pair.replica, &Options::default(), &GO, &mut |_| {});
        assert!(matches!(
            result,
            Err(ReplicaError::PrimaryUnavailable(ArchiveError::NotAnArchive))
        ));
        if permissions_enforced() {
            fs::set_permissions(&pair.primary, Permissions::from_mode(0o000)).unwrap();
            assert!(matches!(
                pair.plan_with(Options::default()),
                Err(ReplicaError::PrimaryUnavailable(_))
            ));
        }
    }

    #[test]
    fn a_replica_needs_its_own_marker_for_this_archive() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        let plan = pair.plan(false);
        let other = tempfile::tempdir().unwrap();
        let bare = other.path().join("bare");
        fs::create_dir(&bare).unwrap();
        let run = |r: &Path| apply(&pair.primary, r, &plan, &DISPLACE, "run", &GO, &mut |_| {});
        assert!(matches!(
            preview(&pair.primary, &bare, &Options::default(), &GO, &mut |_| {}),
            Err(ReplicaError::NotAReplica)
        ));
        assert!(matches!(run(&bare), Err(ReplicaError::NotAReplica)));
        assert!(matches!(
            restore(&bare, "arch", "run", "a.txt", &GO),
            Err(ReplicaError::NotAReplica)
        ));
        // The replica of another archive is refused by all three.
        let stranger = other.path().join("stranger");
        fs::create_dir(&stranger).unwrap();
        Archive::create(&stranger, "stranger").unwrap();
        let stranger_replica = other.path().join("stranger_replica");
        fs::create_dir(&stranger_replica).unwrap();
        create_replica(&stranger, &stranger_replica, "x", true).unwrap();
        assert!(matches!(
            run(&stranger_replica),
            Err(ReplicaError::WrongReplica)
        ));
        assert!(matches!(
            preview(
                &pair.primary,
                &stranger_replica,
                &Options::default(),
                &GO,
                &mut |_| {}
            ),
            Err(ReplicaError::WrongReplica)
        ));
        assert!(matches!(
            restore(&stranger_replica, "arch", "run", "a.txt", &GO),
            Err(ReplicaError::WrongReplica)
        ));
        // The plan names both drives, and apply checks them again.
        let mut moved = plan.clone();
        moved.primary_id = "other".into();
        let result = apply(
            &pair.primary,
            &pair.replica,
            &moved,
            &DISPLACE,
            "run",
            &GO,
            &mut |_| {},
        );
        assert!(matches!(result, Err(ReplicaError::PrimaryChanged)));
        let mut moved = plan.clone();
        moved.replica_id = "other".into();
        let result = apply(
            &pair.primary,
            &pair.replica,
            &moved,
            &DISPLACE,
            "run",
            &GO,
            &mut |_| {},
        );
        assert!(matches!(result, Err(ReplicaError::ReplicaChanged)));
        for bad in ["", "a/b", "..", "."] {
            let result = apply(
                &pair.primary,
                &pair.replica,
                &plan,
                &DISPLACE,
                bad,
                &GO,
                &mut |_| {},
            );
            assert!(
                matches!(result, Err(ReplicaError::UnsafeName(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_marker_is_only_made_where_it_is_safe() {
        let pair = Pair::new();
        let make =
            |replica: &Path, confirmed| create_replica(&pair.primary, replica, "id", confirmed);
        let fresh = pair.dir.path().join("fresh");
        fs::create_dir(&fresh).unwrap();
        put(&fresh, "holiday.jpg", b"x", 1);
        assert!(matches!(make(&fresh, false), Err(ReplicaError::NotEmpty)));
        assert!(!fresh.join(".orchard").exists());
        make(&fresh, true).unwrap();
        assert!(matches!(
            make(&fresh, true),
            Err(ReplicaError::AlreadyReplica)
        ));
        assert_eq!(fs::read(fresh.join("holiday.jpg")).unwrap(), b"x");
        // An archive is never a replica, and never receives the primary's marker.
        let archive = pair.dir.path().join("archive");
        fs::create_dir(&archive).unwrap();
        Archive::create(&archive, "other").unwrap();
        assert!(matches!(
            make(&archive, true),
            Err(ReplicaError::ReplicaIsArchive)
        ));
        assert!(!archive.join(REPLICA_MARKER).exists());
        assert!(matches!(
            make(&pair.primary, true),
            Err(ReplicaError::Alias)
        ));
        assert!(matches!(
            create_replica(&pair.primary, &fresh, "a/b", true),
            Err(ReplicaError::UnsafeName(_))
        ));
        // Nothing of the primary's identity is copied: the replica has its own id.
        let marker = fs::read_to_string(pair.replica.join(REPLICA_MARKER)).unwrap();
        assert!(
            marker.contains("\"id\":\"rep\"") && marker.contains("\"archive\":\"arch\""),
            "{marker}"
        );
        assert!(!pair.replica.join(".orchard/archive.json").exists());
    }

    #[test]
    fn a_primary_without_files_never_means_delete_everything() {
        let pair = Pair::new();
        put(&pair.replica, "keep.txt", b"k", 1);
        assert!(matches!(
            pair.plan_with(Options::default()),
            Err(ReplicaError::PrimaryEmpty { replica_files: 1 })
        ));
        // Folders alone are no files, and a link is not one either.
        fs::create_dir(pair.primary.join("empty")).unwrap();
        symlink("empty", pair.primary.join("l")).unwrap();
        assert!(matches!(
            pair.plan_with(Options::default()),
            Err(ReplicaError::PrimaryEmpty { .. })
        ));
        fs::remove_file(pair.replica.join("keep.txt")).unwrap();
        fs::remove_file(pair.primary.join("l")).unwrap();
        assert!(pair.plan(false).entries.is_empty());
    }

    #[test]
    fn a_second_run_on_the_same_replica_is_refused() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        put(&pair.replica, ".orchard/displaced/run/x.txt", b"x", 1);
        let plan = pair.plan(false);
        let busy = fs::File::open(pair.replica.join(REPLICA_MARKER)).unwrap();
        flock(&busy, FlockOperation::NonBlockingLockExclusive).unwrap();
        let result = apply(
            &pair.primary,
            &pair.replica,
            &plan,
            &DISPLACE,
            "run",
            &GO,
            &mut |_| {},
        );
        assert!(matches!(result, Err(ReplicaError::AlreadyRunning)));
        assert!(matches!(
            restore(&pair.replica, "arch", "run", "x.txt", &GO),
            Err(ReplicaError::AlreadyRunning)
        ));
        assert!(!pair.replica.join("a.txt").exists());
        drop(busy);
        assert_eq!(
            outcome(&pair.apply(&plan, DISPLACE, "run"), "a.txt"),
            Outcome::Verified
        );
        restore(&pair.replica, "arch", "run", "x.txt", &GO).unwrap();
    }

    // ------------------------------------------------------------ apply

    #[test]
    fn apply_copies_verifies_and_leaves_nothing_to_do() {
        let pair = Pair::new();
        let big: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
        put(&pair.primary, "sub/big.bin", &big, 1_700_000_000);
        put(&pair.primary, "new.txt", b"new", 11);
        put(&pair.primary, "chg.txt", b"longer", 30);
        put(&pair.replica, "chg.txt", b"old", 5);
        put(&pair.replica, "only.txt", b"only", 7);

        // By default replica-only files are only reported.
        let report = pair.apply(&pair.plan(false), Choices::default(), "run1");
        assert_eq!(report.ended, None);
        assert_eq!(outcome(&report, "only.txt"), Outcome::Skipped);
        assert_eq!(report.displaced_run.as_deref(), Some("run1"));
        for path in ["sub/big.bin", "new.txt", "chg.txt"] {
            assert_eq!(outcome(&report, path), Outcome::Verified, "{path}");
        }
        assert_eq!(fs::read(pair.replica.join("sub/big.bin")).unwrap(), big);
        let meta = fs::metadata(pair.replica.join("sub/big.bin")).unwrap();
        assert_eq!((meta.mtime(), meta.mtime_nsec()), (1_700_000_000, 0));
        assert!(pair.replica.join("only.txt").exists());

        let plan = pair.plan(true);
        assert_eq!(classes(&plan), [("only.txt", Class::ReplicaOnly)]);
        pair.apply(&plan, DISPLACE, "run2");
        assert!(!pair.replica.join("only.txt").exists());
        for hash in [false, true] {
            assert!(pair.plan(hash).entries.is_empty());
        }
        let before = snapshot(&pair.replica);
        let report = pair.apply(&pair.plan(true), DISPLACE, "run3");
        assert!(report.items.is_empty() && report.displaced_run.is_none());
        assert_eq!(
            snapshot(&pair.replica),
            before,
            "a second apply copies nothing"
        );
        assert_eq!(partials_left(&pair), 0);
    }

    #[test]
    fn times_are_only_reported_never_changed() {
        let pair = Pair::new();
        put(&pair.primary, "same.txt", b"abcd", 40);
        put(&pair.replica, "same.txt", b"abcd", 99);
        assert_eq!(
            class_of(&pair.plan(false), "same.txt"),
            Some(Class::TimestampOnly)
        );
        let plan = pair.plan(true);
        assert!(plan.entries[0].proven_equal);
        // Nothing is written for a time. Only the evidence is, once.
        pair.apply(&plan, DISPLACE, "run");
        assert_eq!(mtime(pair.replica.join("same.txt")), 99);
        let plan = pair.plan(true);
        assert_eq!(classes(&plan), [("same.txt", Class::TimestampOnly)]);
        let report = pair.apply(&plan, DISPLACE, "run");
        assert_eq!(
            (outcome(&report, "same.txt"), report.items[0].action),
            (Outcome::Skipped, Action::Leave)
        );
        assert_eq!(mtime(pair.replica.join("same.txt")), 99);
    }

    #[test]
    fn a_plan_that_moved_on_is_reported_stale_and_nothing_is_guessed() {
        let pair = Pair::new();
        for name in ["new.txt", "late.txt", "back.txt"] {
            put(&pair.primary, name, b"x", 1);
        }
        put(&pair.primary, "chg.txt", b"longer", 30);
        put(&pair.primary, "chg2.txt", b"longer", 30);
        put(&pair.replica, "chg.txt", b"old", 5);
        put(&pair.replica, "chg2.txt", b"old", 5);
        put(&pair.replica, "only.txt", b"only", 7);
        put(&pair.replica, "only2.txt", b"only", 7);
        let plan = pair.plan(false);

        put(&pair.primary, "new.txt", b"new, but edited", 1);
        touch(&pair.primary.join("chg.txt"), 31);
        put(&pair.replica, "late.txt", b"someone was faster", 2);
        put(&pair.replica, "chg2.txt", b"changed in the replica", 5);
        put(&pair.replica, "only.txt", b"only, edited", 7);
        put(&pair.primary, "only2.txt", b"it came back", 7);
        fs::remove_file(pair.primary.join("back.txt")).unwrap();
        put(&pair.primary, "x.txt", b"x", 1);
        let before = snapshot(&pair.replica);
        let report = pair.apply(&plan, DISPLACE, "run");
        for path in [
            "new.txt",
            "late.txt",
            "chg.txt",
            "chg2.txt",
            "only.txt",
            "only2.txt",
            "back.txt",
        ] {
            assert_eq!(outcome(&report, path), Outcome::Stale, "{path}");
        }
        assert_eq!(report.ended, None);
        assert_eq!(
            snapshot(&pair.replica),
            before,
            "not even a folder was created"
        );
    }

    fn replace_then_restore(plain: bool) {
        PLAIN_FS.set(plain);
        let pair = Pair::new();
        put(&pair.primary, "d/a.txt", b"the new one", 50);
        put(&pair.replica, "d/a.txt", b"old", 5);
        put(&pair.replica, "d/gone.txt", b"gone", 6);
        put(&pair.primary, "other.txt", b"o", 1);
        let report = pair.apply(&pair.plan(false), DISPLACE, "2026-12-21");
        assert_eq!(outcome(&report, "d/a.txt"), Outcome::Verified);
        let listed: Vec<_> = displaced_files(&pair)
            .into_iter()
            .map(|d| (d.run, d.path, d.size))
            .collect();
        let run = "2026-12-21".to_owned();
        assert_eq!(
            listed,
            [
                (run.clone(), "d/a.txt".into(), 3),
                (run.clone(), "d/gone.txt".into(), 4)
            ]
        );
        let store = pair.replica.join(DISPLACED).join(&run);
        assert_eq!(fs::read(store.join("d/a.txt")).unwrap(), b"old");
        assert_eq!(
            fs::read(pair.replica.join("d/a.txt")).unwrap(),
            b"the new one"
        );

        // The new file is displaced in turn, and nothing is left under a helper name.
        let restore = |path: &str| restore(&pair.replica, "arch", &run, path, &GO).unwrap();
        restore("d/a.txt");
        assert_eq!(fs::read(pair.replica.join("d/a.txt")).unwrap(), b"old");
        assert_eq!(mtime(pair.replica.join("d/a.txt")), 5);
        // The restored file is described again, so the replica still proves itself.
        let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
        assert!(checked.is_sound() && checked.verified == 2, "{checked:?}");
        assert_eq!(class_of(&pair.plan(true), "d/a.txt"), Some(Class::Changed));
        assert_eq!(fs::read(store.join("d/a.txt")).unwrap(), b"the new one");
        assert_eq!(displaced_files(&pair).len(), 2);
        restore("d/a.txt");
        assert_eq!(
            fs::read(pair.replica.join("d/a.txt")).unwrap(),
            b"the new one"
        );
        // Nothing is there: the file simply returns and leaves the store.
        restore("d/gone.txt");
        assert_eq!(fs::read(pair.replica.join("d/gone.txt")).unwrap(), b"gone");
        assert_eq!(displaced_files(&pair).len(), 1);
        PLAIN_FS.set(false);
    }

    #[test]
    fn a_displaced_file_comes_back_byte_for_byte_and_never_replaces_silently() {
        replace_then_restore(false);
    }

    #[test]
    fn the_same_on_a_file_system_without_exchange_and_links() {
        replace_then_restore(true);
    }

    #[test]
    fn restore_refuses_what_it_cannot_do_safely() {
        let pair = Pair::new();
        put(&pair.replica, ".orchard/displaced/run/x.txt", b"x", 1);
        fs::create_dir(pair.replica.join("x.txt")).unwrap();
        let go = |run: &str, path: &str| restore(&pair.replica, "arch", run, path, &GO);
        assert!(matches!(go("run", "x.txt"), Err(ReplicaError::Conflict)));
        assert!(matches!(
            go("run", "nope.txt"),
            Err(ReplicaError::NotDisplaced)
        ));
        assert!(matches!(
            go("other", "x.txt"),
            Err(ReplicaError::NotDisplaced)
        ));
        assert!(matches!(
            go("..", "x.txt"),
            Err(ReplicaError::UnsafeName(_))
        ));
        assert!(matches!(
            go("run", "../x.txt"),
            Err(ReplicaError::UnsafeName(_))
        ));
        assert!(matches!(
            go("run", ".Orchard/displaced/run/x.txt"),
            Err(ReplicaError::UnsafeName(_))
        ));
        let stopped = AtomicBool::new(true);
        assert!(matches!(
            restore(&pair.replica, "arch", "run", "x.txt", &stopped),
            Err(ReplicaError::Stopped)
        ));
        assert!(pair.replica.join(".orchard/displaced/run/x.txt").exists());
    }

    #[test]
    fn the_new_file_is_never_in_the_displaced_folder_and_a_run_name_can_repeat() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", &vec![1; 3_000_000], 10);
        put(&pair.replica, "a.txt", b"v0", 1);
        // Stopped in the middle of copying: only a partial exists, and it is cleaned up.
        let stop = AtomicBool::new(false);
        let plan = pair.plan(false);
        let report = apply(
            &pair.primary,
            &pair.replica,
            &plan,
            &DISPLACE,
            "run",
            &stop,
            &mut |p| {
                stop.store(p.bytes > 0, Ordering::Relaxed);
            },
        )
        .unwrap();
        assert_eq!(
            (report.ended, outcomes(&report)),
            (Some(Ended::Stopped), vec![Outcome::NotRun])
        );
        assert!(displaced_files(&pair).is_empty() && report.displaced_run.is_none());
        assert_eq!(partials_left(&pair), 0);
        // The same run name twice: the second run gets a folder of its own.
        pair.apply(&plan, DISPLACE, "run");
        put(&pair.primary, "a.txt", b"v2", 20);
        let report = pair.apply(&pair.plan(false), DISPLACE, "run");
        assert_eq!(
            (outcomes(&report), report.displaced_run.as_deref()),
            (vec![Outcome::Verified], Some("run-2"))
        );
        let listed: Vec<_> = displaced_files(&pair)
            .into_iter()
            .map(|d| (d.run, d.size))
            .collect();
        assert_eq!(
            listed,
            [("run".to_owned(), 2), ("run-2".to_owned(), 3_000_000)]
        );
    }

    #[test]
    fn stopping_in_the_middle_keeps_every_name_intact_and_a_second_run_finishes() {
        let pair = Pair::new();
        let data = |n: u8| vec![n; 3_000_000];
        for (i, name) in ["a.bin", "b.bin", "c.bin"].iter().enumerate() {
            put(&pair.primary, name, &data(i as u8 + 1), 100);
        }
        put(&pair.replica, "b.bin", b"old b", 1);
        let plan = pair.plan(false);
        let stop = AtomicBool::new(false);
        let report = apply(
            &pair.primary,
            &pair.replica,
            &plan,
            &DISPLACE,
            "run2",
            &stop,
            &mut |p| {
                stop.store(p.items >= 1, Ordering::Relaxed);
            },
        )
        .unwrap();
        assert_eq!(report.ended, Some(Ended::Stopped));
        assert_eq!(
            outcomes(&report),
            [Outcome::Verified, Outcome::NotRun, Outcome::NotRun]
        );
        assert_eq!(fs::read(pair.replica.join("a.bin")).unwrap(), data(1));
        assert_eq!(fs::read(pair.replica.join("b.bin")).unwrap(), b"old b");
        pair.sync();
        assert!(pair.plan(true).entries.is_empty());
        assert_eq!(fs::read(pair.replica.join("b.bin")).unwrap(), data(2));
    }

    fn crash_setup() -> Pair {
        let pair = Pair::new();
        put(&pair.primary, "new.txt", b"new file", 100);
        put(&pair.primary, "sub/chg.txt", b"chg NEW content", 200);
        put(&pair.replica, "sub/chg.txt", b"chg old", 150);
        put(&pair.replica, "gone.txt", b"gone", 160);
        pair
    }

    fn killed_at_every_step(plain: bool) {
        PLAIN_FS.set(plain);
        let mut killed_runs = 0;
        for n in 0..80 {
            let pair = crash_setup();
            let primary_before = snapshot(&pair.primary);
            let plan = pair.plan(false);
            KILL_AT.set(Some(n));
            KILLED.set(false);
            STEPS.set(0);
            let report = pair.apply(&plan, DISPLACE, "crash");
            let killed = KILLED.get();
            KILL_AT.set(None);
            KILLED.set(false);
            if !killed {
                assert!(report.items.iter().all(|i| i.outcome == Outcome::Verified));
                break;
            }
            killed_runs += 1;
            // Each name holds the old or the new file, or is missing with the old one
            // kept in the store. No half-written file is ever visible, and the new
            // file is never in the store before it is in place.
            let kept = contents(&pair.replica);
            let in_store = |bytes: &[u8]| {
                displaced_files(&pair).iter().any(|d| {
                    fs::read(pair.replica.join(DISPLACED).join(&d.run).join(&d.path)).unwrap()
                        == bytes
                })
            };
            for (name, old, new) in [
                ("sub/chg.txt", &b"chg old"[..], &b"chg NEW content"[..]),
                ("gone.txt", b"gone", b"gone"),
                ("new.txt", b"", b"new file"),
            ] {
                let now = fs::read(pair.replica.join(name)).ok();
                assert!(
                    now.is_none() || now.as_deref() == Some(old) || now.as_deref() == Some(new),
                    "step {n}: {name} is {now:?}"
                );
                if !old.is_empty() {
                    assert!(kept.iter().any(|c| c == old), "step {n}: {name} is lost");
                }
                if old != new {
                    assert!(!in_store(new), "step {n}: the new {name} is in the store");
                }
            }
            // Running again finishes the work.
            let report = pair.apply(&pair.plan(false), DISPLACE, "again");
            assert!(
                report.items.iter().all(|i| i.outcome == Outcome::Verified),
                "step {n}"
            );
            // A file that landed without its record is found by the hashes and repaired.
            let plan = pair.plan(true);
            assert!(
                plan.entries.iter().all(|e| e.class == Class::Unrecorded),
                "step {n}: {plan:?}"
            );
            let report = pair.apply(&plan, DISPLACE, "repair");
            assert!(report.items.iter().all(|i| i.outcome == Outcome::Verified));
            assert!(pair.plan(true).entries.is_empty(), "step {n}");
            let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
            assert!(checked.is_sound() && checked.verified == 2, "step {n}");
            assert_eq!(
                fs::read(pair.replica.join("sub/chg.txt")).unwrap(),
                b"chg NEW content"
            );
            assert!(!pair.replica.join("gone.txt").exists());
            assert_eq!(snapshot(&pair.primary), primary_before);
        }
        assert!(killed_runs >= 6, "only {killed_runs} steps were tried");
        PLAIN_FS.set(false);
    }

    #[test]
    fn a_run_killed_at_any_step_loses_nothing_and_the_next_run_finishes() {
        killed_at_every_step(false);
    }

    #[test]
    fn the_same_without_exchange_and_links_when_killed_at_any_step() {
        killed_at_every_step(true);
    }

    #[test]
    fn leftovers_of_a_killed_run_are_cleaned_but_other_programs_files_are_not() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        put(
            &pair.replica,
            ".orchard/partial/replica-1-2-3.part",
            b"half",
            1,
        );
        put(&pair.replica, ".orchard/partial/other.json", b"{}", 1);
        pair.apply(&pair.plan(false), DISPLACE, "run");
        let left: Vec<_> = fs::read_dir(pair.replica.join(PARTIALS))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["other.json"]);
    }

    // ------------------------------------------------------------ the primary stays untouched

    #[test]
    fn the_primary_is_opened_read_only_and_a_read_only_primary_is_enough() {
        let pair = Pair::new();
        put(&pair.primary, "sub/a.txt", b"a", 1);
        put(&pair.primary, "b.txt", b"bb", 2);
        let roots = open_roots(&pair.primary, &pair.replica).unwrap();
        let flags = rustix::fs::fcntl_getfl(roots.primary.root()).unwrap();
        assert!((flags & OFlags::ACCMODE).is_empty(), "{flags:?}");
        drop(roots);
        if !permissions_enforced() {
            return;
        }
        put(&pair.replica, "sub/a.txt", b"old", 1);
        // Nothing in the primary may be written, so any attempt would be refused.
        for (path, mode) in [
            ("sub/a.txt", 0o444),
            ("b.txt", 0o444),
            ("sub", 0o555),
            (".orchard", 0o555),
            ("", 0o555),
        ] {
            fs::set_permissions(pair.primary.join(path), Permissions::from_mode(mode)).unwrap();
        }
        let report = pair.apply(&pair.plan(true), DISPLACE, "run");
        assert_eq!(report.items.len(), 2);
        assert!(report.items.iter().all(|i| i.outcome == Outcome::Verified));
        assert_eq!(fs::read(pair.replica.join("sub/a.txt")).unwrap(), b"a");
    }

    #[test]
    fn reading_the_primary_leaves_its_access_times_alone() {
        let dir = tempfile::tempdir().unwrap();
        let old = FileTimes::new()
            .set_accessed(UNIX_EPOCH + Duration::from_secs(10))
            .set_modified(UNIX_EPOCH + Duration::from_secs(1000));
        let prepare = |path: &Path| {
            fs::write(path, b"data").unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(old)
                .unwrap();
        };
        // A plain read must move the access time here, or there is nothing to prove.
        let control = dir.path().join("control");
        prepare(&control);
        fs::read(&control).unwrap();
        if fs::metadata(&control).unwrap().atime() == 10 {
            eprintln!("access times are not kept on this file system, test skipped");
            return;
        }
        let pair = Pair::new();
        put(&pair.primary, "sub/a.txt", b"data", 1);
        let file = pair.primary.join("sub/a.txt");
        prepare(&file);
        put(&pair.replica, "sub/a.txt", b"datb", 1);
        let plan = pair.plan(true);
        apply(
            &pair.primary,
            &pair.replica,
            &plan,
            &DISPLACE,
            "run",
            &GO,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::metadata(&file).unwrap().atime(), 10);
        assert_eq!(fs::read(pair.replica.join("sub/a.txt")).unwrap(), b"data");
    }

    #[test]
    fn links_never_lead_out_of_either_tree() {
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "secret.txt", b"secret", 1);
        put(outside.path(), "f", b"outside f", 1);
        let before = snapshot(outside.path());
        let pair = Pair::new();
        put(&pair.primary, "ok.txt", b"ok", 1);

        // A link in the primary is reported, not followed and not copied.
        symlink(outside.path(), pair.primary.join("dir_link")).unwrap();
        symlink(
            outside.path().join("secret.txt"),
            pair.primary.join("file_link"),
        )
        .unwrap();
        let plan = pair.plan(true);
        assert_eq!(
            classes(&plan),
            [
                ("dir_link", Class::Uncertain),
                ("file_link", Class::Uncertain),
                ("ok.txt", Class::New)
            ]
        );
        pair.apply(&plan, DISPLACE, "run1");
        assert!(
            !pair.replica.join("dir_link").exists() && !pair.replica.join("file_link").exists()
        );

        // A link in the replica where the primary has a folder: nothing is written through it.
        put(&pair.primary, "d/f", b"inside", 5);
        symlink(outside.path(), pair.replica.join("d")).unwrap();
        let plan = pair.plan(true);
        assert_eq!(
            (class_of(&plan, "d"), class_of(&plan, "d/f")),
            (Some(Class::Uncertain), Some(Class::Uncertain))
        );
        pair.apply(&plan, DISPLACE, "run2");
        assert_eq!(snapshot(outside.path()), before);

        // A folder that turns into a link after the preview.
        fs::remove_file(pair.replica.join("d")).unwrap();
        put(&pair.replica, "d/f", b"old", 1);
        let plan = pair.plan(true);
        assert_eq!(class_of(&plan, "d/f"), Some(Class::Changed));
        fs::remove_dir_all(pair.replica.join("d")).unwrap();
        symlink(outside.path(), pair.replica.join("d")).unwrap();
        let report = pair.apply(&plan, DISPLACE, "run3");
        assert_ne!(outcome(&report, "d/f"), Outcome::Verified);
        assert_eq!(snapshot(outside.path()), before);

        // Orchard's partial folder as a link, and Orchard's folder as a link.
        fs::remove_file(pair.replica.join("d")).unwrap();
        let partial = pair.replica.join(PARTIALS);
        fs::create_dir_all(&partial).unwrap();
        fs::remove_dir(&partial).unwrap();
        symlink(outside.path(), &partial).unwrap();
        let report = pair.apply(&pair.plan(true), DISPLACE, "run4");
        assert_eq!(outcome(&report, "d/f"), Outcome::Failed);
        assert_eq!(snapshot(outside.path()), before);
        fs::remove_file(&partial).unwrap();
        let orchard = pair.replica.join(".orchard");
        fs::rename(&orchard, pair.dir.path().join("moved")).unwrap();
        symlink(outside.path(), &orchard).unwrap();
        assert!(pair.plan_with(Options::default()).is_err());
        assert_eq!(snapshot(outside.path()), before);
    }

    // ------------------------------------------------------------ drives that fail

    #[test]
    fn a_vanished_folder_ends_the_run_and_the_report_says_what_was_done() {
        for gone in ["replica", "primary"] {
            let pair = Pair::new();
            for name in ["a.bin", "b.bin"] {
                put(&pair.primary, name, &vec![7; 2_000_000], 1);
            }
            let plan = pair.plan(false);
            let victim = if gone == "replica" {
                &pair.replica
            } else {
                &pair.primary
            };
            let report = apply(
                &pair.primary,
                &pair.replica,
                &plan,
                &DISPLACE,
                "run",
                &GO,
                &mut |p| {
                    if p.bytes > 0 {
                        let _ = fs::remove_dir_all(victim);
                    }
                },
            )
            .unwrap();
            let ended = if gone == "replica" {
                Ended::ReplicaGone
            } else {
                Ended::PrimaryGone
            };
            assert_eq!(report.ended, Some(ended), "{report:?}");
            assert_eq!(report.items.len(), 2);
            assert_ne!(outcome(&report, "a.bin"), Outcome::Verified);
            assert_eq!(outcome(&report, "b.bin"), Outcome::NotRun);
        }
    }

    #[test]
    fn a_drive_that_was_swapped_during_the_run_ends_it() {
        let pair = Pair::new();
        for name in ["a.txt", "b.txt", "c.txt"] {
            put(&pair.primary, name, b"x", 1);
        }
        let plan = pair.plan(false);
        let mut done = false;
        let report = apply(
            &pair.primary,
            &pair.replica,
            &plan,
            &DISPLACE,
            "run",
            &GO,
            &mut |p| {
                if p.items >= 1 && !done {
                    done = true;
                    // One entry goes stale, and the replica becomes another one.
                    put(&pair.primary, "b.txt", b"changed", 2);
                    let marker = r#"{"id":"intruder","archive":"arch"}"#;
                    fs::write(pair.replica.join(REPLICA_MARKER), marker).unwrap();
                }
            },
        )
        .unwrap();
        assert_eq!(report.ended, Some(Ended::ReplicaChanged));
        assert_eq!(
            outcomes(&report),
            [Outcome::Verified, Outcome::Stale, Outcome::NotRun]
        );
    }

    #[test]
    fn a_full_replica_ends_the_run_and_stays_consistent() {
        let free = |dir: &Path| {
            let stats = rustix::fs::statvfs(dir).unwrap();
            stats.f_bavail * stats.f_frsize
        };
        let shm = Path::new("/dev/shm");
        // Only a small memory file system can be filled without harm to the machine.
        if !shm.is_dir() || free(shm) > 256 << 20 {
            eprintln!("no small file system to fill, test skipped");
            return;
        }
        let pair = Pair::new();
        let _turn = crate::small_drive_turn();
        let replica = tempfile::tempdir_in(shm).unwrap();
        create_replica(&pair.primary, replica.path(), "full", true).unwrap();
        put(&pair.primary, "a.txt", b"small", 1);
        put(&pair.primary, "m.txt", b"after", 1);
        let big = fs::File::create(pair.primary.join("z.bin")).unwrap();
        big.set_len(free(replica.path()) + (8 << 20)).unwrap();
        let plan = preview(
            &pair.primary,
            replica.path(),
            &Options::default(),
            &GO,
            &mut |_| {},
        )
        .unwrap();
        let report = apply(
            &pair.primary,
            replica.path(),
            &plan,
            &DISPLACE,
            "run",
            &GO,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(report.ended, Some(Ended::Full));
        assert_eq!(
            outcomes(&report),
            [Outcome::Verified, Outcome::Verified, Outcome::Failed]
        );
        assert_eq!(fs::read(replica.path().join("a.txt")).unwrap(), b"small");
        assert!(!replica.path().join("z.bin").exists());
        assert_eq!(
            fs::read_dir(replica.path().join(PARTIALS)).unwrap().count(),
            0
        );
    }

    #[test]
    fn a_read_only_replica_ends_the_run_with_its_own_reason() {
        // A folder on a file system that was mounted read-only cannot hold a marker, so
        // the run is started below the marker check.
        let path = Path::new("/proc/acpi");
        let dir = Dir::open_ambient_dir(path, ambient_authority()).ok();
        let readonly = dir
            .as_ref()
            .and_then(|dir| rustix::fs::fstatvfs(dir).ok())
            .is_some_and(|stats| stats.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY));
        let Some(dir) = dir.filter(|_| readonly) else {
            eprintln!("no read-only folder available, test skipped");
            return;
        };
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        let primary = Archive::read_only(&pair.primary).unwrap();
        let roots = Roots {
            primary_root: identity(primary.root()).unwrap(),
            replica_root: identity(&dir).unwrap(),
            replica_id: "ro".into(),
            evidence: Archive::of_replica(dir.try_clone().unwrap(), "ro".into()),
            primary,
            replica: dir,
        };
        let mut meter = |_| {};
        let plan = preview_roots(&roots, &Options::default(), &GO, &mut meter).unwrap();
        assert_eq!(plan.totals.new, 1);
        let report = apply_roots(
            &roots,
            (&pair.primary, path),
            &plan,
            &DISPLACE,
            "run",
            &GO,
            &mut meter,
        );
        assert_eq!(report.ended, Some(Ended::ReadOnly));
        assert_eq!(outcomes(&report), [Outcome::Failed]);
    }

    // ------------------------------------------------------------ the replica proves itself

    #[test]
    fn a_replica_can_be_verified_alone_and_corruption_at_equal_size_and_time_is_found() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"hello", 1_000);
        put(&pair.primary, "sub/b.txt", b"world", 2_000);
        put(&pair.primary, "c.txt", b"third", 3_000);
        pair.sync();
        let check = |depth| verify(&pair.replica, depth, &GO, &mut |_, _| {}).unwrap();
        let checked = check(Depth::Hash);
        assert!(checked.is_sound());
        assert_eq!((checked.verified, checked.problems.len()), (3, 0));

        // One byte, same size, same time: only the contents can tell.
        let victim = pair.replica.join("a.txt");
        fs::write(&victim, b"hellp").unwrap();
        touch(&victim, 1_000);
        assert!(pair.plan(false).entries.is_empty());
        let found: Vec<_> = check(Depth::Hash)
            .problems
            .iter()
            .map(|f| (f.path.clone(), f.problem))
            .collect();
        assert_eq!(found, [("a.txt".to_owned(), Problem::Changed)]);
        assert!(check(Depth::Size).is_sound(), "a size check cannot see it");
        assert_eq!(class_of(&pair.plan(true), "a.txt"), Some(Class::Changed));
        pair.sync();
        assert!(check(Depth::Hash).is_sound());

        // What leaves the replica, or comes back, leaves no stale claim behind.
        fs::remove_file(pair.primary.join("c.txt")).unwrap();
        let plan = pair.plan(true);
        let report = pair.apply(&plan, DISPLACE, "gone");
        assert_eq!(outcome(&report, "c.txt"), Outcome::Verified);
        assert!(check(Depth::Hash).is_sound());
        restore(&pair.replica, "arch", "gone", "c.txt", &GO).unwrap();
        assert_eq!(fs::read(pair.replica.join("c.txt")).unwrap(), b"third");
        let checked = check(Depth::Hash);
        assert!(checked.is_sound() && checked.verified == 3 && checked.lost_records == 0);
        // The primary's own marker and records were never copied.
        assert!(!pair.replica.join(".orchard/archive.json").exists());
    }

    // ------------------------------------------------------------ the second review

    #[test]
    fn equal_files_without_a_record_get_one_and_a_run_that_lost_it_repairs_it() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"hello", 10);
        put(&pair.replica, "a.txt", b"hello", 10);
        put(&pair.primary, "b.txt", b"world", 20);
        put(&pair.replica, "b.txt", b"world", 20);
        assert!(pair.plan(false).entries.is_empty());
        let plan = pair.plan(true);
        assert_eq!(plan.totals.unrecorded, 2);
        assert!(plan.entries.iter().all(|e| e.proven_equal));
        let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
        assert_eq!(checked.verified, 0);
        // The contents change after the preview, with the same size and time.
        put(&pair.replica, "b.txt", b"wurld", 20);
        let report = pair.apply(&plan, DISPLACE, "run");
        assert_eq!(
            (outcome(&report, "a.txt"), report.items[0].action),
            (Outcome::Verified, Action::Record)
        );
        assert_eq!(outcome(&report, "b.txt"), Outcome::Stale);
        assert_eq!(fs::read(pair.replica.join("b.txt")).unwrap(), b"wurld");
        let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
        assert!(checked.is_sound() && checked.verified == 1);
        let totals = pair.plan(true).totals;
        assert_eq!(
            (totals.proven_equal, totals.unrecorded, totals.changed),
            (1, 0, 1)
        );
    }

    #[test]
    fn one_file_under_two_names_is_not_a_copy_and_the_same_drive_must_be_confirmed() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"hello", 10);
        fs::hard_link(pair.primary.join("a.txt"), pair.replica.join("a.txt")).unwrap();
        for hash in [false, true] {
            let plan = pair.plan(hash);
            assert_eq!(classes(&plan), [("a.txt", Class::Uncertain)], "{hash}");
            assert!(
                plan.entries[0]
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("one file")
            );
            let report = pair.apply(&plan, DISPLACE, "run");
            assert_eq!(outcome(&report, "a.txt"), Outcome::Skipped);
        }
        // The same drive is refused until the caller says that it is meant.
        let fresh = pair.dir.path().join("fresh");
        fs::create_dir(&fresh).unwrap();
        let make = |confirmed| create_replica(&pair.primary, &fresh, "id", confirmed);
        assert!(matches!(make(false), Err(ReplicaError::SameDrive)));
        assert!(!fresh.join(REPLICA_MARKER).exists());
        put(&fresh, "x.txt", b"x", 1);
        assert!(matches!(make(false), Err(ReplicaError::NotEmpty)));
        make(true).unwrap();
        // Another drive needs no confirmation.
        let other = Path::new("/dev/shm");
        let on_other =
            fs::metadata(other).is_ok_and(|m| m.dev() != fs::metadata(&fresh).unwrap().dev());
        if !on_other {
            eprintln!("no second drive available, test skipped");
            return;
        }
        let _turn = crate::small_drive_turn();
        let elsewhere = tempfile::tempdir_in(other).unwrap();
        create_replica(&pair.primary, elsewhere.path(), "id", false).unwrap();
    }

    /// The events of one run that replaces `d/a.txt`, with the inode of its slot folder.
    fn replaced_with_events(plain: bool) -> (Vec<String>, u64) {
        PLAIN_FS.set(plain);
        let pair = Pair::new();
        put(&pair.primary, "d/a.txt", b"new content", 50);
        put(&pair.replica, "d/a.txt", b"old", 5);
        let plan = pair.plan(false);
        EVENTS.with_borrow_mut(Vec::clear);
        let report = pair.apply(&plan, DISPLACE, "run");
        assert_eq!(outcome(&report, "d/a.txt"), Outcome::Verified);
        PLAIN_FS.set(false);
        let slot = pair.replica.join(DISPLACED).join("run/d");
        (
            EVENTS.with_borrow(Clone::clone),
            fs::metadata(slot).unwrap().ino(),
        )
    }

    #[test]
    fn the_slot_folder_is_synced_before_the_old_file_is_replaced_in_both_ways_of_working() {
        for plain in [false, true] {
            let (events, slot) = replaced_with_events(plain);
            let replace = events.iter().position(|e| e == "replace").unwrap();
            let synced = events.iter().position(|e| *e == format!("sync {slot}"));
            assert!(synced.is_some_and(|at| at < replace), "{plain}: {events:?}");
        }
    }

    #[test]
    fn a_finished_run_frees_the_replica_even_if_its_descriptor_was_copied() {
        let pair = Pair::new();
        let root = Dir::open_ambient_dir(&pair.replica, ambient_authority()).unwrap();
        let held = lock(&root).unwrap();
        let _copy = held.0.try_clone().unwrap();
        assert!(matches!(lock(&root), Err(ReplicaError::AlreadyRunning)));
        drop(held);
        assert!(lock(&root).is_ok());
    }

    #[test]
    fn the_evidence_is_rewritten_once_per_run_and_a_crash_before_that_only_gives_false_missing() {
        let make = || {
            let pair = Pair::new();
            for name in ["keep.txt", "x1.txt", "x2.txt", "x3.txt"] {
                put(&pair.primary, name, name.as_bytes(), 1);
            }
            pair.sync();
            for name in ["x1.txt", "x2.txt", "x3.txt"] {
                fs::remove_file(pair.primary.join(name)).unwrap();
            }
            pair
        };
        let pair = make();
        let plan = pair.plan(false);
        EVENTS.with_borrow_mut(Vec::clear);
        let report = pair.apply(&plan, DISPLACE, "run");
        assert_eq!(report.items.len(), 3);
        let rewrites = EVENTS.with_borrow(|e| e.iter().filter(|e| *e == "rewrite").count());
        assert_eq!(rewrites, 1);
        let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
        assert!(checked.is_sound() && checked.verified == 1);
        // Killed anywhere: whatever is gone from the replica is reported missing.
        let mut seen = 0;
        for n in 0..30 {
            let pair = make();
            let plan = pair.plan(false);
            KILL_AT.set(Some(n));
            KILLED.set(false);
            STEPS.set(0);
            pair.apply(&plan, DISPLACE, "run");
            let killed = KILLED.get();
            KILL_AT.set(None);
            KILLED.set(false);
            let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
            // A run that was not killed has rewritten the evidence and claims nothing.
            let missing: Vec<_> = ["x1.txt", "x2.txt", "x3.txt"]
                .into_iter()
                .filter(|name| killed && !pair.replica.join(name).exists())
                .collect();
            let reported: Vec<_> = checked.problems.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(reported, missing, "step {n}");
            seen += missing.len();
            assert!(
                checked
                    .problems
                    .iter()
                    .all(|f| f.problem == Problem::Missing)
            );
        }
        assert!(seen >= 3, "no run was killed after a displacement");
    }

    fn long_names(plain: bool) {
        PLAIN_FS.set(plain);
        let pair = Pair::new();
        let name = format!("{}.txt", "n".repeat(251));
        assert_eq!(name.len(), 255);
        put(&pair.primary, &name, b"new!", 50);
        put(&pair.replica, &name, b"old", 5);
        let report = pair.apply(&pair.plan(false), DISPLACE, "run");
        assert_eq!(outcome(&report, &name), Outcome::Verified);
        for _ in 0..2 {
            restore(&pair.replica, "arch", "run", &name, &GO).unwrap();
        }
        assert_eq!(fs::read(pair.replica.join(&name)).unwrap(), b"new!");
        PLAIN_FS.set(false);
    }

    #[test]
    fn names_of_255_bytes_work_when_replacing_and_restoring_in_both_ways_of_working() {
        long_names(false);
        long_names(true);
    }

    #[test]
    fn only_an_archive_can_be_the_primary_and_an_unreadable_marker_is_never_no_archive() {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"a", 1);
        // A replica has a marker of its own, which is not an archive's.
        let result = preview(
            &pair.replica,
            &pair.primary,
            &Options::default(),
            &GO,
            &mut |_| {},
        );
        assert!(matches!(
            result,
            Err(ReplicaError::PrimaryUnavailable(ArchiveError::NotAnArchive))
        ));
        let plain = pair.dir.path().join("plain");
        fs::create_dir(&plain).unwrap();
        let result = create_replica(&plain, &pair.replica, "x", true);
        assert!(matches!(
            result,
            Err(ReplicaError::PrimaryUnavailable(ArchiveError::NotAnArchive))
        ));
        if !permissions_enforced() {
            return;
        }
        let marker = pair.primary.join(".orchard/archive.json");
        fs::set_permissions(&marker, Permissions::from_mode(0o000)).unwrap();
        let result = preview(
            &pair.primary,
            &pair.replica,
            &Options::default(),
            &GO,
            &mut |_| {},
        );
        fs::set_permissions(&marker, Permissions::from_mode(0o644)).unwrap();
        assert!(
            matches!(result, Err(ReplicaError::PrimaryUnavailable(ref e)) if !matches!(e, ArchiveError::NotAnArchive)),
            "{result:?}"
        );
    }

    fn open_fds() -> usize {
        fs::read_dir("/proc/self/fd").unwrap().count()
    }

    #[test]
    fn a_wide_tree_is_walked_without_a_descriptor_for_every_folder() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..500 {
            put(dir.path(), &format!("d{n}/f"), b"x", 1);
        }
        let root = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
        let before = open_fds();
        let peak = std::cell::Cell::new(0);
        let mut seen = |_: Progress| peak.set(peak.get().max(open_fds()));
        let mut meter = Meter {
            stop: &GO,
            progress: &mut seen,
            now: Progress::default(),
        };
        let tree = walk(&root, &mut meter).ok().unwrap();
        assert_eq!(tree.files, 500);
        // Other tests open a few files at the same time, 500 folders would be far more.
        assert!(peak.get() < before + 200, "{} -> {}", before, peak.get());
    }

    #[test]
    fn a_dot_inside_a_path_is_not_a_usable_name() {
        assert!(usable("a/b.txt"));
        for path in ["a/./b", "a/.", "./a", "a//b", "a/../b"] {
            assert!(!usable(path), "{path}");
        }
        let pair = Pair::new();
        let go = |path: &str| restore(&pair.replica, "arch", "run", path, &GO);
        assert!(matches!(go("a/./b"), Err(ReplicaError::UnsafeName(_))));
    }

    /// A file that was replaced, with the evidence that was kept about the old one.
    fn replaced_with_evidence() -> Pair {
        let pair = Pair::new();
        put(&pair.primary, "a.txt", b"hello", 10);
        pair.sync();
        put(&pair.primary, "a.txt", b"hello, world", 20);
        pair.apply(&pair.plan(true), DISPLACE, "run");
        pair
    }

    #[test]
    fn restoring_takes_the_evidence_of_the_displaced_file_and_refuses_a_changed_one() {
        let pair = replaced_with_evidence();
        restore(&pair.replica, "arch", "run", "a.txt", &GO).unwrap();
        assert_eq!(fs::read(pair.replica.join("a.txt")).unwrap(), b"hello");
        let checked = verify(&pair.replica, Depth::Hash, &GO, &mut |_, _| {}).unwrap();
        assert!(checked.is_sound() && checked.verified == 1, "{checked:?}");

        // The same size as the record, other contents: never recorded as good.
        let pair = replaced_with_evidence();
        let slot = pair.replica.join(DISPLACED).join("run/a.txt");
        fs::write(&slot, b"jello").unwrap();
        let result = restore(&pair.replica, "arch", "run", "a.txt", &GO);
        assert!(matches!(result, Err(ReplicaError::Mismatch)), "{result:?}");
        assert_eq!(fs::read(&slot).unwrap(), b"jello");
        assert_eq!(
            fs::read(pair.replica.join("a.txt")).unwrap(),
            b"hello, world"
        );
    }

    #[test]
    fn a_leftover_of_a_killed_restore_blocks_nothing_and_is_no_displaced_file() {
        PLAIN_FS.set(true);
        let pair = Pair::new();
        for name in ["a.txt", "b.txt"] {
            put(&pair.replica, name, name.as_bytes(), 5);
            put(&pair.primary, name, format!("new {name}").as_bytes(), 50);
        }
        pair.apply(&pair.plan(false), DISPLACE, "run");
        let store = pair.replica.join(DISPLACED).join("run");
        // As a restore that stopped after its second move leaves things.
        fs::rename(pair.replica.join("a.txt"), store.join(SWAP)).unwrap();
        let names: Vec<_> = displaced_files(&pair).into_iter().map(|d| d.path).collect();
        assert_eq!(names, ["a.txt", "b.txt"]);
        restore(&pair.replica, "arch", "run", "b.txt", &GO).unwrap();
        assert_eq!(fs::read(pair.replica.join("b.txt")).unwrap(), b"b.txt");
        assert!(!store.join(SWAP).exists());
        // Nothing was lost: the file is still there, under a name that can be restored.
        let kept: Vec<_> = displaced_files(&pair).into_iter().map(|d| d.path).collect();
        assert!(kept.iter().any(|p| p.starts_with("recovered-")), "{kept:?}");
        PLAIN_FS.set(false);
    }

    fn restore_killed_at_every_step(plain: bool) {
        PLAIN_FS.set(plain);
        let mut killed_runs = 0;
        for n in 0..10 {
            let pair = Pair::new();
            for name in ["a.txt", "b.txt"] {
                put(&pair.primary, name, format!("old {name}").as_bytes(), 10);
            }
            pair.sync();
            for name in ["a.txt", "b.txt"] {
                put(&pair.primary, name, format!("new {name}!").as_bytes(), 20);
            }
            pair.apply(&pair.plan(true), DISPLACE, "run");
            KILL_AT.set(Some(n));
            KILLED.set(false);
            STEPS.set(0);
            let result = restore(&pair.replica, "arch", "run", "a.txt", &GO);
            let killed = KILLED.get();
            KILL_AT.set(None);
            KILLED.set(false);
            if !killed {
                result.unwrap();
                break;
            }
            killed_runs += 1;
            // Whatever the moment, no content is lost and nothing odd is offered.
            let everything = |pair: &Pair| {
                let all = contents(&pair.replica);
                ["old a.txt", "new a.txt!"]
                    .iter()
                    .all(|text| all.iter().any(|c| c == text.as_bytes()))
            };
            assert!(everything(&pair), "step {n}");
            let listed = displaced_files(&pair);
            assert!(listed.iter().all(|d| !d.path.ends_with(SWAP)), "step {n}");
            // Another restore in the same folder works, and so does the same one again.
            restore(&pair.replica, "arch", "run", "b.txt", &GO).unwrap();
            let again = restore(&pair.replica, "arch", "run", "a.txt", &GO);
            assert!(
                again.is_ok() || matches!(again, Err(ReplicaError::NotDisplaced)),
                "step {n}: {again:?}"
            );
            assert!(everything(&pair), "step {n}");
        }
        assert!(killed_runs >= 1, "no step was tried");
        PLAIN_FS.set(false);
    }

    #[test]
    fn a_restore_killed_at_any_step_loses_nothing_and_the_next_one_works() {
        restore_killed_at_every_step(false);
    }

    #[test]
    fn the_same_for_a_restore_without_exchange() {
        restore_killed_at_every_step(true);
    }
}
