//! A folder on Linux that holds imported originals.

use std::collections::{BTreeSet, HashSet};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, MetadataExt, OpenOptions};
use rustix::fs::{RenameFlags, StatVfsMountFlags, renameat_with};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

/// Orchard's own files inside an archive. Never part of the imported media.
pub const PRIVATE: &str = ".orchard";
const MAX_RECORD: u64 = 64 * 1024;
const ABANDONED: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MARKER: &str = ".orchard/archive.json";
/// Marks a folder as the replica of one archive, see `replica`.
pub(crate) const REPLICA_MARKER: &str = ".orchard/replica.json";
/// One record per line. Later records about the same path replace earlier ones.
pub(crate) const MANIFEST: &str = ".orchard/manifest.jsonl";
pub(crate) const PARTIALS: &str = ".orchard/partial";
/// Files that others took the place of.
pub(crate) const DISPLACED: &str = ".orchard/displaced";

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("the folder cannot be opened: {0}")]
    Unavailable(io::Error),
    /// Usually an empty mount folder whose drive is not connected.
    #[error("this folder is not the archive that was set up here")]
    NotAnArchive,
    #[error("another archive is mounted at this location")]
    Different,
    #[error("this folder is the second copy of an archive")]
    SecondCopy,
    #[error("the archive folder cannot be written: {0}")]
    Io(#[from] io::Error),
}

/// Proof that a file arrived, kept with the files so that it travels with the drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Relative to the archive.
    pub path: String,
    /// Relative to the device.
    pub source: String,
    pub size: u64,
    pub modified_ns: i64,
    pub sha256: String,
    /// Unix milliseconds.
    pub verified: i64,
}

#[derive(Serialize, Deserialize)]
struct Marker {
    id: String,
}

/// Every path goes through this open folder. If its drive disappears, writes
/// fail instead of landing in the empty mount folder that is left behind, and
/// no name can lead outside of it.
pub struct Archive {
    root: Dir,
    id: String,
}

impl Archive {
    /// Turns an existing folder into an archive, or reopens the one it already is.
    pub fn create(path: &Path, id: &str) -> Result<Self, ArchiveError> {
        let root = open(path)?;
        // Two markers would make a folder both, and a check could not say which.
        if root.symlink_metadata(REPLICA_MARKER).is_ok() {
            return Err(ArchiveError::SecondCopy);
        }
        writes_allowed(&root)?;
        let id = match read_marker(&root, MARKER)? {
            Some(existing) => existing.id,
            None => {
                root.create_dir_all(PARTIALS)?;
                let text =
                    serde_json::to_vec(&Marker { id: id.into() }).map_err(io::Error::from)?;
                root.write(MARKER, text)?;
                root.open(MARKER)?.sync_all()?;
                id.to_owned()
            }
        };
        root.create_dir_all(PARTIALS)?;
        Ok(Self { root, id })
    }

    pub fn open(path: &Path, expected: &str) -> Result<Self, ArchiveError> {
        let root = open(path)?;
        let marker = read_marker(&root, MARKER)?.ok_or(ArchiveError::NotAnArchive)?;
        if marker.id != expected {
            return Err(ArchiveError::Different);
        }
        writes_allowed(&root)?;
        root.create_dir_all(PARTIALS)?;
        let id = marker.id;
        Ok(Self { root, id })
    }

    /// For checks that must work on a write-protected drive and without knowing the ID.
    pub fn read_only(path: &Path) -> Result<Self, ArchiveError> {
        let root = open(path)?;
        // A replica holds evidence too, so it can be checked without its archive.
        let marker = match read_marker(&root, MARKER)? {
            Some(marker) => marker,
            None => read_marker(&root, REPLICA_MARKER)?.ok_or(ArchiveError::NotAnArchive)?,
        };
        Ok(Self {
            root,
            id: marker.id,
        })
    }

    /// Only a real archive, never a replica of one.
    pub(crate) fn read_archive(path: &Path) -> Result<Self, ArchiveError> {
        let root = open(path)?;
        let id = read_marker(&root, MARKER)?
            .ok_or(ArchiveError::NotAnArchive)?
            .id;
        Ok(Self { root, id })
    }

    /// A replica folder as an archive, for its evidence only.
    pub(crate) fn of_replica(root: Dir, id: String) -> Self {
        Self { root, id }
    }

    pub(crate) fn record(&self, evidence: &Evidence) -> io::Result<()> {
        self.record_all(std::slice::from_ref(evidence))
    }

    /// Makes files that were placed without a flush survive a power loss, and only then writes
    /// down that they are there. One flush for many small files saves most of their time.
    pub fn settle(&self, records: &[Evidence]) -> io::Result<()> {
        let folders: BTreeSet<&str> = records
            .iter()
            .map(|record| {
                record
                    .path
                    .rsplit_once('/')
                    .map_or(".", |(folder, _)| folder)
            })
            .collect();
        for folder in folders {
            flush(&self.root, Path::new(folder))?;
        }
        self.record_all(records)
    }

    fn record_all(&self, records: &[Evidence]) -> io::Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
        let mut file = self.root.open_with(MANIFEST, &options)?;
        let mut lines = Vec::new();
        for record in records {
            serde_json::to_writer(&mut lines, record)?;
            lines.push(b'\n');
        }
        // A crash can leave half a line, which must not swallow this one.
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                lines.insert(0, b'\n');
            }
        }
        file.write_all(&lines)?;
        file.sync_data()
    }

    /// Returns every readable record and how many could not be read.
    pub fn evidence(&self) -> io::Result<(Vec<Evidence>, u64)> {
        let file = match self.root.open(MANIFEST) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            file => file?,
        };
        let mut file = BufReader::new(file);
        let mut records: Vec<Evidence> = Vec::new();
        // Only the path, because a damaged file can be long.
        let mut damaged: Vec<Option<String>> = Vec::new();
        loop {
            let mut line = Vec::new();
            // Longer than any real record, so that a damaged file cannot fill the memory.
            if (&mut file).take(MAX_RECORD).read_until(b'\n', &mut line)? == 0 {
                break;
            }
            match serde_json::from_slice(&line) {
                Ok(record) => records.push(record),
                Err(_) => damaged.push(torn_path(&line)),
            }
        }
        // A crash cuts off the last record. The import then writes it once more.
        let known: HashSet<&str> = records.iter().map(|r| r.path.as_str()).collect();
        let lost = damaged
            .iter()
            .filter(|path| !path.as_ref().is_some_and(|p| known.contains(p.as_str())))
            .count();
        Ok((records, lost as u64))
    }

    /// Removes what imports left behind that nobody continued for a month.
    pub fn sweep(&self) {
        let Ok(entries) = self.root.read_dir(PARTIALS) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|at| at.into_std().elapsed().is_ok_and(|age| age > ABANDONED));
            if old {
                let _ = entry.remove_file();
            }
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn root(&self) -> &Dir {
        &self.root
    }

    /// Bytes in total and free on its drive.
    pub fn space(&self) -> io::Result<(u64, u64)> {
        let stats = rustix::fs::fstatvfs(&self.root)?;
        let size = stats.f_frsize;
        Ok((stats.f_blocks * size, stats.f_bavail * size))
    }

    pub fn free_bytes(&self) -> io::Result<u64> {
        let stats = rustix::fs::fstatvfs(&self.root)?;
        Ok(stats.f_bavail * stats.f_frsize)
    }

    /// Moves a finished partial into place. Fails with `AlreadyExists` rather
    /// than replacing anything, also on file systems that ignore case.
    /// The new name survives a power loss only after `settle`.
    pub(crate) fn publish(&self, partial: &str, target: &str) -> io::Result<()> {
        place_in(&self.root, partial, target)
    }

    /// Moves a file to where it can be found again. Returns `false` for anything else.
    pub(crate) fn set_aside(&self, path: &str) -> io::Result<bool> {
        if !self.root.symlink_metadata(path)?.is_file() {
            return Ok(false);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let run = now.map_or(0, |since| since.as_nanos());
        publish_in(
            &self.root,
            path,
            &format!("{DISPLACED}/import-{run}/{path}"),
        )?;
        // Where a move is made of a second name, the first one is still there.
        match self.root.remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(true),
        }
    }

    /// Opens a partial file for writing, and creates it if needed.
    pub(crate) fn writable(&self, path: &str) -> io::Result<cap_std::fs::File> {
        // A second name means that a crash came right after publishing it as a link.
        // Writing here would then change the finished file.
        if self
            .root
            .symlink_metadata(path)
            .is_ok_and(|meta| meta.nlink() > 1)
        {
            self.root.remove_file(path)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        self.root.open_with(path, &options)
    }
}

/// Moves a finished partial of `root` to `target` in the same folder tree. Never replaces.
pub(crate) fn publish_in(root: &Dir, partial: &str, target: &str) -> io::Result<()> {
    place_in(root, partial, target)?;
    // The new name must survive power loss as well as the contents do.
    let folder = target.rsplit_once('/').map_or(".", |(folder, _)| folder);
    flush(root, Path::new(folder))
}

fn place_in(root: &Dir, partial: &str, target: &str) -> io::Result<()> {
    let (folder, name) = target.rsplit_once('/').unwrap_or((".", target));
    if !root.exists(folder) {
        root.create_dir_all(folder)?;
        // A folder that is lost with the power takes its files along.
        for parent in Path::new(folder).ancestors().skip(1) {
            flush(
                root,
                if parent == Path::new("") {
                    Path::new(".")
                } else {
                    parent
                },
            )?;
        }
    }
    // Holding the folder open keeps the file inside the archive, even if someone
    // swaps the folder for a link right now.
    let parent = root.open_dir(folder)?;
    match renameat_with(root, partial, &parent, name, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
            publish_slowly(root, partial, &parent, name)?;
        }
        other => other?,
    }
    Ok(())
}

fn flush(root: &Dir, folder: &Path) -> io::Result<()> {
    match root.open(folder)?.sync_all() {
        // Some file systems offer no way to flush a folder.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        result => result,
    }
}

/// For file systems that cannot refuse to replace while renaming.
fn publish_slowly(root: &Dir, partial: &str, parent: &Dir, name: &str) -> io::Result<()> {
    match root.hard_link(partial, parent, name) {
        // The partial's own name is removed by the caller.
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error),
        Err(_) => {}
    }
    // shortcut: another program could create the file between these two steps,
    // upgrade if a file system without links and NOREPLACE must be shared.
    if parent.symlink_metadata(name).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    root.rename(partial, parent, name)
}

fn open(path: &Path) -> Result<Dir, ArchiveError> {
    Dir::open_ambient_dir(path, ambient_authority()).map_err(ArchiveError::Unavailable)
}

/// The path in a record that was cut off after it.
fn torn_path(line: &[u8]) -> Option<String> {
    let rest = line.strip_prefix(br#"{"path":"#)?;
    serde_json::Deserializer::from_slice(rest)
        .into_iter()
        .next()?
        .ok()
}

/// Creating a folder that exists succeeds even on a read-only drive, so ask directly.
fn writes_allowed(root: &Dir) -> Result<(), ArchiveError> {
    let flags = rustix::fs::fstatvfs(root).map_err(io::Error::from)?.f_flag;
    if flags.contains(StatVfsMountFlags::RDONLY) {
        return Err(ArchiveError::Io(io::ErrorKind::ReadOnlyFilesystem.into()));
    }
    Ok(())
}

fn read_marker(root: &Dir, file: &str) -> Result<Option<Marker>, ArchiveError> {
    match root.read(file) {
        Ok(text) => serde_json::from_slice(&text)
            .map(Some)
            .map_err(|_| ArchiveError::NotAnArchive),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ArchiveError::Unavailable(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_partial(dir: &Path) -> (Archive, String) {
        let archive = Archive::create(dir, "a").unwrap();
        let partial = format!("{PARTIALS}/p");
        std::fs::write(dir.join(&partial), "new").unwrap();
        (archive, partial)
    }

    #[test]
    fn nothing_is_replaced_where_renaming_cannot_refuse_to() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, partial) = with_partial(dir.path());
        std::fs::write(dir.path().join("old"), "old").unwrap();
        let taken = publish_slowly(&archive.root, &partial, &archive.root, "old");
        assert_eq!(taken.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.path().join("old")).unwrap(), b"old");
        publish_slowly(&archive.root, &partial, &archive.root, "free").unwrap();
        assert_eq!(std::fs::read(dir.path().join("free")).unwrap(), b"new");
        // The crash window: both names still belong to the finished file.
        use std::io::Write;
        let mut again = archive.writable(&partial).unwrap();
        again.write_all(b"XX").unwrap();
        assert_eq!(std::fs::read(dir.path().join("free")).unwrap(), b"new");
    }

    #[test]
    fn the_second_copy_of_an_archive_is_not_made_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".orchard")).unwrap();
        std::fs::write(
            dir.path().join(REPLICA_MARKER),
            r#"{"id":"r","archive":"a"}"#,
        )
        .unwrap();
        let refused = Archive::create(dir.path(), "x");
        assert!(matches!(refused, Err(ArchiveError::SecondCopy)));
        assert!(!dir.path().join(MARKER).exists());
    }

    #[test]
    fn only_abandoned_partials_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let (archive, partial) = with_partial(dir.path());
        archive.sweep();
        assert!(dir.path().join(&partial).exists());
        std::fs::File::options()
            .write(true)
            .open(dir.path().join(&partial))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - ABANDONED - Duration::from_secs(60))
            .unwrap();
        archive.sweep();
        assert!(!dir.path().join(&partial).exists());
    }
}
