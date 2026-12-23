//! Copies one file from a device into an archive and proves that it arrived.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{Advice, fadvise};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::archive::{Archive, Evidence, PARTIALS};
use crate::source::{Meta, Source, SourceError, is_safe};

/// Work that an unplugged cable or a crash can cost at most.
const CHECKPOINT: u64 = 32 * 1024 * 1024;
const BUFFER: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum OnConflict {
    /// Leaves the existing file alone and imports nothing.
    Skip,
    /// Imports under a numbered name next to the existing file.
    KeepBoth,
    /// Takes its place. The existing file moves to Orchard's own folder in the archive.
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    /// Where the contents are now, which may be a numbered name.
    pub path: String,
    pub sha256: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Written and read back from the drive with the same hash as the source stream.
    Imported,
    /// The archive already held exactly these contents.
    AlreadyPresent,
    /// A different file has this name and was left alone.
    Skipped,
}

#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    #[error(transparent)]
    Source(#[from] SourceError),
    #[error("the file changed on the device while it was read")]
    SourceChanged,
    #[error("the device delivered {got} of {expected} bytes")]
    Truncated { got: u64, expected: u64 },
    #[error("the drive returned different data than was written")]
    Corrupted,
    #[error("the drive is full")]
    Full,
    #[error("the drive's file system cannot hold a file this large")]
    TooLarge,
    #[error("the archive cannot be written: {0}")]
    Destination(io::Error),
    #[error("the file has a name that cannot be used safely")]
    UnsafeName,
    #[error("stopped")]
    Stopped,
}

impl From<io::Error> for CopyError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::Full,
            io::ErrorKind::FileTooLarge => Self::TooLarge,
            _ => Self::Destination(error),
        }
    }
}

/// How much of a partial file is known to match the source, and its hash.
#[derive(Serialize, Deserialize)]
struct Checkpoint {
    offset: u64,
    sha256: String,
}

pub struct Job<'a> {
    /// Identifies the device, so equal paths on two devices never share a partial.
    pub device: &'a str,
    pub path: &'a str,
    pub meta: Meta,
    pub target: &'a str,
    pub on_conflict: OnConflict,
}

pub fn copy(
    source: &mut dyn Source,
    archive: &Archive,
    job: &Job,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<Copied, CopyError> {
    let (copied, evidence) = copy_unsettled(source, archive, job, stop, progress)?;
    archive.settle(evidence.as_slice())?;
    Ok(copied)
}

/// The same, but the caller has to settle the evidence before the file counts as saved.
/// Until then a power loss can take the file away again.
pub fn copy_unsettled(
    source: &mut dyn Source,
    archive: &Archive,
    job: &Job,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(Copied, Option<Evidence>), CopyError> {
    if !is_safe(job.target) || job.target.is_empty() {
        return Err(CopyError::UnsafeName);
    }
    // Cheap, and it saves reading gigabytes of a file that is no longer the one wanted.
    if source.stat(job.path)? != job.meta {
        discard_partial(archive, job);
        return Err(CopyError::SourceChanged);
    }
    let (partial, checkpoint) = partial_names(job);

    let mut file = archive.writable(&partial)?;
    let (mut hash, mut offset) = resume(archive, &mut file, &checkpoint, job.meta.size, stop)?;
    file.set_len(offset)?;
    file.seek(SeekFrom::Start(offset))?;
    progress(offset);

    let mut saved = offset;
    let mut failure = None;
    let streamed = source.read(job.path, offset, &mut |chunk| {
        let step = (|| {
            if stop.load(Ordering::Relaxed) {
                return Err(CopyError::Stopped);
            }
            if offset + chunk.len() as u64 > job.meta.size {
                return Err(CopyError::SourceChanged);
            }
            file.write_all(chunk)?;
            hash.update(chunk);
            offset += chunk.len() as u64;
            if offset - saved >= CHECKPOINT {
                save(archive, &file, &checkpoint, offset, &hash)?;
                saved = offset;
            }
            progress(offset);
            Ok(())
        })();
        match step {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => {
                failure = Some(error);
                ControlFlow::Break(())
            }
        }
    });

    let result = match (failure, streamed) {
        (Some(error), _) => Err(error),
        (None, Err(error)) => Err(error.into()),
        (None, Ok(())) if offset < job.meta.size => Err(CopyError::Truncated {
            got: offset,
            expected: job.meta.size,
        }),
        (None, Ok(())) => match source.stat(job.path) {
            Ok(now) if now == job.meta => Ok(()),
            Ok(_) => Err(CopyError::SourceChanged),
            Err(error) => Err(error.into()),
        },
    };
    if let Err(error) = result {
        if matches!(error, CopyError::SourceChanged) {
            discard(archive, &partial, &checkpoint);
        } else {
            // Best effort: without it the next attempt repeats a little more work.
            let _ = save(archive, &file, &checkpoint, offset, &hash);
        }
        return Err(error);
    }

    let sha256 = hex(&hash.finalize());
    file.sync_all()?;
    if read_back(&mut file, stop)? != sha256 {
        discard(archive, &partial, &checkpoint);
        return Err(CopyError::Corrupted);
    }
    // Some file systems refuse old dates. The date is also kept in the manifest.
    // Zero means that the device gave no date.
    if let Ok(since @ 1..) = u64::try_from(job.meta.modified_ns) {
        let _ = file
            .into_std()
            .set_modified(UNIX_EPOCH + Duration::from_nanos(since));
    }

    let (path, outcome) = place(archive, job, &partial, &sha256, stop)?;
    let evidence = (outcome != Outcome::Skipped).then(|| Evidence {
        path: path.clone(),
        source: job.path.into(),
        size: job.meta.size,
        modified_ns: job.meta.modified_ns,
        sha256: sha256.clone(),
        verified: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64),
    });
    discard(archive, &partial, &checkpoint);
    let copied = Copied {
        path,
        sha256,
        outcome,
    };
    Ok((copied, evidence))
}

fn place(
    archive: &Archive,
    job: &Job,
    partial: &str,
    sha256: &str,
    stop: &AtomicBool,
) -> Result<(String, Outcome), CopyError> {
    let mut name = job.target.to_owned();
    for number in 2.. {
        match archive.publish(partial, &name) {
            Ok(()) => return Ok((name, Outcome::Imported)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        if hash_existing(archive, &name, job.meta.size, stop)?.as_deref() == Some(sha256) {
            return Ok((name, Outcome::AlreadyPresent));
        }
        match job.on_conflict {
            OnConflict::Skip => return Ok((name, Outcome::Skipped)),
            // Only a file, and only once: what comes right after that is somebody else's.
            OnConflict::Replace if number == 2 && archive.set_aside(&name)? => {
                match archive.publish(partial, &name) {
                    Ok(()) => return Ok((name, Outcome::Imported)),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            _ => {}
        }
        name = numbered(job.target, number);
    }
    unreachable!("numbering never ends")
}

/// Returns `None` for anything that cannot hold the same contents.
pub fn hash_existing(
    archive: &Archive,
    path: &str,
    size: u64,
    stop: &AtomicBool,
) -> Result<Option<String>, CopyError> {
    hash_in(archive.root(), path, size, stop)
}

pub(crate) fn hash_in(
    root: &cap_std::fs::Dir,
    path: &str,
    size: u64,
    stop: &AtomicBool,
) -> Result<Option<String>, CopyError> {
    let meta = root.symlink_metadata(path)?;
    if !meta.is_file() || meta.len() != size {
        return Ok(None);
    }
    read_back(&mut root.open(path)?, stop).map(Some)
}

/// Hashes what the drive holds, not what the page cache remembers.
fn read_back(file: &mut cap_std::fs::File, stop: &AtomicBool) -> Result<String, CopyError> {
    // shortcut: some network and FUSE file systems ignore this request and may
    // answer from their own cache, upgrade to direct I/O if that must be covered.
    let _ = fadvise(&*file, 0, None, Advice::DontNeed);
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    feed(file, &mut hash, stop)?;
    Ok(hex(&hash.finalize()))
}

pub(crate) fn feed(
    from: &mut dyn Read,
    hash: &mut Sha256,
    stop: &AtomicBool,
) -> Result<u64, CopyError> {
    let mut buffer = vec![0; BUFFER];
    let mut total = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(CopyError::Stopped);
        }
        match from.read(&mut buffer)? {
            0 => return Ok(total),
            count => {
                hash.update(&buffer[..count]);
                total += count as u64;
            }
        }
    }
}

/// Continues only if the stored bytes still match what the device once delivered.
fn resume(
    archive: &Archive,
    file: &mut cap_std::fs::File,
    checkpoint: &str,
    size: u64,
    stop: &AtomicBool,
) -> Result<(Sha256, u64), CopyError> {
    let fresh = (Sha256::new(), 0);
    let Some(saved) = archive
        .root()
        .read(checkpoint)
        .ok()
        .and_then(|text| serde_json::from_slice::<Checkpoint>(&text).ok())
        .filter(|saved| saved.offset <= size)
    else {
        return Ok(fresh);
    };
    let mut hash = Sha256::new();
    let mut stored = (&mut *file).take(saved.offset);
    let read = feed(&mut stored, &mut hash, stop)?;
    if read == saved.offset && hex(&hash.clone().finalize()) == saved.sha256 {
        Ok((hash, saved.offset))
    } else {
        Ok(fresh)
    }
}

fn save(
    archive: &Archive,
    file: &cap_std::fs::File,
    checkpoint: &str,
    offset: u64,
    hash: &Sha256,
) -> io::Result<()> {
    // Data first: a checkpoint must never promise bytes that are not on the drive.
    file.sync_data()?;
    let text = serde_json::to_vec(&Checkpoint {
        offset,
        sha256: hex(&hash.clone().finalize()),
    })?;
    archive.root().write(checkpoint, text)
}

fn discard(archive: &Archive, partial: &str, checkpoint: &str) {
    // Leftovers are harmless: a stale partial is never trusted without its checkpoint.
    let _ = archive.root().remove_file(checkpoint);
    let _ = archive.root().remove_file(partial);
}

/// Frees the space of a file that will not be continued.
pub fn discard_partial(archive: &Archive, job: &Job) {
    let (partial, checkpoint) = partial_names(job);
    discard(archive, &partial, &checkpoint);
}

/// What is still to be written, given what an earlier attempt left.
pub fn missing_bytes(archive: &Archive, job: &Job) -> u64 {
    let (partial, _) = partial_names(job);
    let written = archive
        .root()
        .symlink_metadata(partial)
        .map_or(0, |meta| meta.len());
    job.meta.size.saturating_sub(written)
}

/// The unfinished file and the note about how much of it is certain.
fn partial_names(job: &Job) -> (String, String) {
    let mut hash = Sha256::new();
    for part in [job.device, job.path] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.update(job.meta.size.to_le_bytes());
    hash.update(job.meta.modified_ns.to_le_bytes());
    let partial = format!("{PARTIALS}/{}", hex(&hash.finalize()));
    let checkpoint = format!("{partial}.json");
    (partial, checkpoint)
}

pub fn numbered(target: &str, number: u32) -> String {
    let name_at = target.rfind('/').map_or(0, |at| at + 1);
    match target[name_at..].rfind('.') {
        Some(dot) if dot > 0 => {
            let (stem, extension) = target.split_at(name_at + dot);
            format!("{stem} ({number}){extension}")
        }
        _ => format!("{target} ({number})"),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;

    /// A device that can be unplugged or misbehave at an exact byte.
    #[derive(Default)]
    struct Phone {
        files: BTreeMap<String, Vec<u8>>,
        unplug_at: Option<u64>,
        stop_short_at: Option<u64>,
        change_after_read: bool,
        first_offset: Option<u64>,
        clock: i64,
    }

    impl Source for Phone {
        fn list(&mut self, _: &str) -> Result<Vec<String>, SourceError> {
            Ok(self.files.keys().cloned().collect())
        }

        fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
            let data = self.files.get(path).ok_or(SourceError::NotFound)?;
            Ok(Meta {
                size: data.len() as u64,
                modified_ns: 1_700_000_000_000_000_000 + self.clock,
                is_dir: false,
            })
        }

        fn read(
            &mut self,
            path: &str,
            offset: u64,
            sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
        ) -> Result<(), SourceError> {
            self.first_offset = Some(offset);
            let data = self.files.get(path).ok_or(SourceError::NotFound)?;
            let mut at = offset;
            for chunk in data[usize::try_from(offset).unwrap()..].chunks(1000) {
                if self.unplug_at.is_some_and(|limit| at >= limit) {
                    return Err(SourceError::Gone);
                }
                if self.stop_short_at.is_some_and(|limit| at >= limit) {
                    return Ok(());
                }
                if sink(chunk).is_break() {
                    return Ok(());
                }
                at += chunk.len() as u64;
            }
            if self.change_after_read {
                self.clock += 1;
            }
            Ok(())
        }
    }

    const PATH: &str = "DCIM/100APPLE/IMG_0001.HEIC";
    static GO: AtomicBool = AtomicBool::new(false);

    fn phone(size: usize) -> Phone {
        let data = (0..size).map(|i| (i * 7 % 251) as u8).collect();
        Phone {
            files: BTreeMap::from([(PATH.to_owned(), data)]),
            ..Phone::default()
        }
    }

    fn archive(dir: &Path) -> Archive {
        Archive::create(dir, "test").unwrap()
    }

    fn run(
        phone: &mut Phone,
        archive: &Archive,
        on_conflict: OnConflict,
    ) -> Result<Copied, CopyError> {
        let meta = phone.stat(PATH).unwrap();
        let job = Job {
            device: "d",
            path: PATH,
            meta,
            target: PATH,
            on_conflict,
        };
        copy(phone, archive, &job, &GO, &mut |_| {})
    }

    fn visible(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir.join("DCIM/100APPLE"))
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn leftovers(dir: &Path) -> usize {
        std::fs::read_dir(dir.join(PARTIALS)).unwrap().count()
    }

    #[test]
    fn contents_and_date_arrive_and_nothing_is_left_over() {
        let dir = tempfile::tempdir().unwrap();
        let mut phone = phone(5500);
        let done = run(&mut phone, &archive(dir.path()), OnConflict::KeepBoth).unwrap();
        assert_eq!(done.outcome, Outcome::Imported);
        assert_eq!(done.sha256, hex(&Sha256::digest(&phone.files[PATH])));
        let file = dir.path().join(PATH);
        assert_eq!(std::fs::read(&file).unwrap(), phone.files[PATH]);
        let modified = file.metadata().unwrap().modified().unwrap();
        assert_eq!(
            modified.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_700_000_000
        );
        assert_eq!(leftovers(dir.path()), 0);
    }

    #[test]
    fn an_unplugged_copy_is_invisible_and_continues_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(9500);
        phone.unplug_at = Some(4000);
        let error = run(&mut phone, &archive, OnConflict::KeepBoth).unwrap_err();
        assert!(matches!(error, CopyError::Source(SourceError::Gone)));
        assert!(visible(dir.path()).is_empty());

        phone.unplug_at = None;
        run(&mut phone, &archive, OnConflict::KeepBoth).unwrap();
        assert_eq!(phone.first_offset, Some(4000));
        assert_eq!(
            std::fs::read(dir.path().join(PATH)).unwrap(),
            phone.files[PATH]
        );
    }

    #[test]
    fn a_damaged_partial_is_not_continued() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(9500);
        phone.unplug_at = Some(4000);
        run(&mut phone, &archive, OnConflict::KeepBoth).unwrap_err();
        for entry in std::fs::read_dir(dir.path().join(PARTIALS)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none() {
                let mut data = std::fs::read(&path).unwrap();
                data[17] ^= 1;
                std::fs::write(&path, data).unwrap();
            }
        }
        phone.unplug_at = None;
        run(&mut phone, &archive, OnConflict::KeepBoth).unwrap();
        assert_eq!(phone.first_offset, Some(0));
        assert_eq!(
            std::fs::read(dir.path().join(PATH)).unwrap(),
            phone.files[PATH]
        );
    }

    #[test]
    fn a_short_or_changing_source_is_never_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(5000);
        phone.stop_short_at = Some(3000);
        assert!(matches!(
            run(&mut phone, &archive, OnConflict::KeepBoth),
            Err(CopyError::Truncated {
                got: 3000,
                expected: 5000
            })
        ));
        phone.stop_short_at = None;
        phone.change_after_read = true;
        assert!(matches!(
            run(&mut phone, &archive, OnConflict::KeepBoth),
            Err(CopyError::SourceChanged)
        ));
        assert!(visible(dir.path()).is_empty());
    }

    #[test]
    fn a_replaced_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(3000);
        std::fs::create_dir_all(dir.path().join("DCIM/100APPLE")).unwrap();
        std::fs::write(dir.path().join(PATH), "older").unwrap();
        let done = run(&mut phone, &archive, OnConflict::Replace).unwrap();
        assert_eq!(
            (done.path.as_str(), done.outcome),
            (PATH, Outcome::Imported)
        );
        assert_eq!(visible(dir.path()).len(), 1);
        let aside = std::fs::read_dir(dir.path().join(".orchard/displaced"));
        let aside = aside.unwrap().next().unwrap().unwrap().path().join(PATH);
        assert_eq!(std::fs::read(aside).unwrap(), b"older");
        // The same contents again replace nothing.
        let again = run(&mut phone, &archive, OnConflict::Replace).unwrap();
        assert_eq!(again.outcome, Outcome::AlreadyPresent);
        // A folder is never moved away.
        std::fs::remove_file(dir.path().join(PATH)).unwrap();
        std::fs::create_dir(dir.path().join(PATH)).unwrap();
        let beside = run(&mut phone, &archive, OnConflict::Replace).unwrap();
        assert_eq!(beside.path, "DCIM/100APPLE/IMG_0001 (2).HEIC");
        assert_eq!(leftovers(dir.path()), 0);
    }

    #[test]
    fn existing_files_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(3000);
        std::fs::create_dir_all(dir.path().join("DCIM/100APPLE")).unwrap();
        let mut other = phone.files[PATH].clone();
        // Same size, one different byte: only the contents tell them apart.
        other[2000] ^= 1;
        std::fs::write(dir.path().join(PATH), &other).unwrap();

        let skipped = run(&mut phone, &archive, OnConflict::Skip).unwrap();
        assert_eq!(skipped.outcome, Outcome::Skipped);
        assert_eq!(visible(dir.path()).len(), 1);

        let kept = run(&mut phone, &archive, OnConflict::KeepBoth).unwrap();
        assert_eq!(kept.path, "DCIM/100APPLE/IMG_0001 (2).HEIC");
        assert_eq!(std::fs::read(dir.path().join(PATH)).unwrap(), other);

        let again = run(&mut phone, &archive, OnConflict::KeepBoth).unwrap();
        assert_eq!(again.outcome, Outcome::AlreadyPresent);
        assert_eq!(visible(dir.path()).len(), 2);
        assert_eq!(leftovers(dir.path()), 0);
    }

    #[test]
    fn stopping_keeps_the_partial() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(5000);
        let meta = phone.stat(PATH).unwrap();
        let stop = AtomicBool::new(false);
        let job = Job {
            device: "d",
            path: PATH,
            meta,
            target: PATH,
            on_conflict: OnConflict::Skip,
        };
        let result = copy(&mut phone, &archive, &job, &stop, &mut |at| {
            stop.store(at >= 2000, Ordering::Relaxed);
        });
        assert!(matches!(result, Err(CopyError::Stopped)));
        assert_eq!(leftovers(dir.path()), 2);
    }

    #[test]
    fn hostile_names_cannot_leave_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        for target in ["../out", "/etc/x", "a/../../b", "", "a\0b"] {
            let mut phone = phone(10);
            let meta = phone.stat(PATH).unwrap();
            let job = Job {
                device: "d",
                path: PATH,
                meta,
                target,
                on_conflict: OnConflict::Skip,
            };
            let result = copy(&mut phone, &archive, &job, &GO, &mut |_| {});
            assert!(matches!(result, Err(CopyError::UnsafeName)), "{target:?}");
        }
        std::os::unix::fs::symlink("/tmp", dir.path().join("DCIM")).unwrap();
        assert!(run(&mut phone(10), &archive, OnConflict::Skip).is_err());
    }

    #[test]
    fn a_missing_or_swapped_drive_is_noticed() {
        use crate::archive::ArchiveError;
        let mounted = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        drop(Archive::create(mounted.path(), "one").unwrap());
        assert!(Archive::open(mounted.path(), "one").is_ok());
        assert!(matches!(
            Archive::open(mounted.path(), "two"),
            Err(ArchiveError::Different)
        ));
        assert!(matches!(
            Archive::open(bare.path(), "one"),
            Err(ArchiveError::NotAnArchive)
        ));
        assert_eq!(std::fs::read_dir(bare.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_change_since_the_scan_is_noticed_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(5000);
        let meta = phone.stat(PATH).unwrap();
        phone.clock += 1;
        let job = Job {
            device: "d",
            path: PATH,
            meta,
            target: PATH,
            on_conflict: OnConflict::Skip,
        };
        let result = copy(&mut phone, &archive, &job, &GO, &mut |_| {});
        assert!(matches!(result, Err(CopyError::SourceChanged)));
        assert_eq!(phone.first_offset, None);
    }

    #[test]
    fn a_stop_also_ends_the_check_of_an_earlier_part() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive(dir.path());
        let mut phone = phone(20_000);
        phone.unplug_at = Some(10_000);
        assert!(run(&mut phone, &archive, OnConflict::Skip).is_err());
        phone.first_offset = None;
        let meta = phone.stat(PATH).unwrap();
        let job = Job {
            device: "d",
            path: PATH,
            meta,
            target: PATH,
            on_conflict: OnConflict::Skip,
        };
        assert_eq!(missing_bytes(&archive, &job), 10_000);
        let stop = AtomicBool::new(true);
        let result = copy(&mut phone, &archive, &job, &stop, &mut |_| {});
        assert!(matches!(result, Err(CopyError::Stopped)));
        assert_eq!(phone.first_offset, None);
        discard_partial(&archive, &job);
        assert_eq!(leftovers(dir.path()), 0);
    }
}
