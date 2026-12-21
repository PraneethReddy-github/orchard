//! The folder that receives derived files, which must never be, or lie inside, an archive.

use std::collections::HashSet;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, MetadataExt as _, OpenOptions};

use crate::archive::publish_in;
use crate::source::is_safe;

/// Orchard's folder inside archives and replicas.
const PRIVATE: &str = ".orchard";
pub(crate) const PARTIAL: &str = ".orchard-partial-";
const STALE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    #[error("this folder is, or lies inside, an archive or a copy of one: {}", .0.display())]
    InsideArchive(PathBuf),
    #[error("the folder was replaced while it was in use")]
    Changed,
    #[error("the folder cannot be used: {0}")]
    Unusable(#[from] io::Error),
}

/// By the last change of any kind, because an unfinished file already has the date of its original.
fn is_stale(changed: i64) -> bool {
    let changed = Duration::from_secs(changed.max(0).unsigned_abs());
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.is_ok_and(|now| now.saturating_sub(changed) > STALE)
}

type Id = (u64, u64);

fn id(meta: &std::fs::Metadata) -> Id {
    (meta.dev(), meta.ino())
}

/// Folders from each source up to the archive it is in. A bind mount of any of them
/// has the same identity under another name.
/// shortcut: a mount of a folder that no source is in is not noticed, look at the list of mounts
/// if people mount parts of archives.
fn archive_folders(sources: &[&Path]) -> Vec<Id> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for source in sources {
        let Some(parent) = source.parent().and_then(|p| p.canonicalize().ok()) else {
            continue;
        };
        if !seen.insert(parent.clone()) {
            continue;
        }
        let mut chain = Vec::new();
        for at in parent.ancestors() {
            chain.extend(std::fs::metadata(at).map(|m| id(&m)));
            if at.join(PRIVATE).symlink_metadata().is_ok() {
                found.append(&mut chain);
                break;
            }
        }
    }
    found
}

fn refuse_archive(folder: &Path, archive_folders: &[Id]) -> Result<(), OutputError> {
    for at in folder.ancestors() {
        let same = std::fs::metadata(at).is_ok_and(|m| archive_folders.contains(&id(&m)));
        if same || at.join(PRIVATE).symlink_metadata().is_ok() {
            return Err(OutputError::InsideArchive(at.into()));
        }
    }
    Ok(())
}

/// Checks without writing anything. The folder must exist; it is never made here.
/// `sources` are files that will be read, so that a second name for their archive is found too.
pub fn check_output(folder: &Path, sources: &[&Path]) -> Result<PathBuf, OutputError> {
    let path = folder.canonicalize()?;
    if !path.is_dir() {
        return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
    }
    refuse_archive(&path, &archive_folders(sources))?;
    Ok(path)
}

/// The open folder. Everything is written through this one handle.
pub(crate) struct Output {
    path: PathBuf,
    dir: Dir,
    id: Id,
    archive_folders: Vec<Id>,
}

/// A file that is not finished. It disappears when dropped, unless it was published.
pub(crate) struct Partial {
    pub name: String,
    pub file: cap_std::fs::File,
    dir: Dir,
    path: PathBuf,
}

impl Partial {
    /// For programs that write by path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(&self.name);
    }
}

impl Output {
    pub fn open(folder: &Path, sources: &[&Path]) -> Result<Self, OutputError> {
        let path = check_output(folder, sources)?;
        let dir = Dir::open_ambient_dir(&path, ambient_authority())?;
        let id = id(&path.metadata()?);
        let output = Self {
            archive_folders: archive_folders(sources),
            path,
            dir,
            id,
        };
        output.sweep();
        Ok(output)
    }

    pub fn dir(&self) -> &Dir {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes what an earlier run left when it was killed.
    fn sweep(&self) {
        let Ok(entries) = self.dir.entries() else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry.file_name().to_string_lossy().starts_with(PARTIAL)
                && entry
                    .metadata()
                    .is_ok_and(|m| m.is_file() && is_stale(m.ctime()));
            if old {
                let _ = entry.remove_file();
            }
        }
    }

    /// A new empty file. `suffix` is the extension that programs may need to see.
    pub fn partial(&self, suffix: &str) -> io::Result<Partial> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        loop {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let name = format!(
                "{PARTIAL}{:x}-{:x}-{nanos:x}{suffix}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            match self.dir.open_with(&name, &options) {
                Ok(file) => {
                    return Ok(Partial {
                        path: self.path.join(&name),
                        dir: self.dir.try_clone()?,
                        file,
                        name,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Looks again at the folder and at the way to the target, then moves the finished
    /// file into place. Fails with `AlreadyExists` rather than replacing anything.
    pub fn publish(&self, partial: &Partial, target: &str) -> Result<(), OutputError> {
        let unsafe_name = || io::Error::from(io::ErrorKind::InvalidInput);
        if !is_safe(target) || target.is_empty() {
            return Err(unsafe_name().into());
        }
        if self.path.metadata().map(|m| id(&m))? != self.id {
            return Err(OutputError::Changed);
        }
        refuse_archive(&self.path, &self.archive_folders)?;
        let mut folder = String::new();
        let names: Vec<&str> = target.split('/').collect();
        for name in &names[..names.len() - 1] {
            folder.push_str(name);
            // Where it really leads, because a link or a mount can lead into an archive.
            match self.path.join(&folder).canonicalize() {
                Ok(real) => refuse_archive(&real, &self.archive_folders)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            folder.push('/');
        }
        Ok(publish_in(&self.dir, &partial.name, target)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    fn id_of(path: &Path) -> Id {
        id(&path.metadata().unwrap())
    }

    #[test]
    fn the_folder_is_looked_at_again_right_before_publishing() {
        let (base, source) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let out = base.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let file = source.path().join("a.jpg");
        let output = Output::open(&out, &[&file]).unwrap();
        let make = |content: &[u8]| {
            let mut partial = output.partial(".jpg").unwrap();
            partial.file.write_all(content).unwrap();
            partial
        };
        let one = make(b"one");
        output.publish(&one, "a/one.jpg").unwrap();
        assert_eq!(std::fs::read(out.join("a/one.jpg")).unwrap(), b"one");
        // Never replaces.
        let again = make(b"again");
        let taken = output.publish(&again, "a/one.jpg");
        assert!(
            matches!(taken, Err(OutputError::Unusable(e)) if e.kind() == io::ErrorKind::AlreadyExists)
        );
        // Names that could lead out are refused.
        for bad in ["../x.jpg", "/x.jpg", "a/../../x.jpg", ""] {
            assert!(output.publish(&again, bad).is_err(), "{bad}");
        }
        // The folder turns into an archive while the file is being written.
        std::fs::create_dir(out.join(".orchard")).unwrap();
        assert!(matches!(
            output.publish(&again, "two.jpg"),
            Err(OutputError::InsideArchive(_))
        ));
        std::fs::remove_dir(out.join(".orchard")).unwrap();
        // A folder below it turns into one.
        std::fs::create_dir_all(out.join("b/.orchard")).unwrap();
        assert!(matches!(
            output.publish(&again, "b/two.jpg"),
            Err(OutputError::InsideArchive(_))
        ));
        // A link on the way leads into one.
        std::fs::create_dir_all(out.join("b/DCIM")).unwrap();
        std::os::unix::fs::symlink("b/DCIM", out.join("latest")).unwrap();
        assert!(matches!(
            output.publish(&again, "latest/new/two.jpg"),
            Err(OutputError::InsideArchive(_))
        ));
        assert!(
            std::fs::read_dir(out.join("b/DCIM"))
                .unwrap()
                .next()
                .is_none()
        );
        // The folder is replaced by another one with the same name.
        let moved = base.path().join("moved");
        std::fs::rename(&out, &moved).unwrap();
        std::fs::create_dir(&out).unwrap();
        assert!(matches!(
            output.publish(&again, "three.jpg"),
            Err(OutputError::Changed)
        ));
        assert!(!out.join("three.jpg").exists() && !moved.join("three.jpg").exists());
        drop((one, again));
        assert!(std::fs::read_dir(&moved).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(PARTIAL)
        }));
    }

    #[test]
    fn only_files_that_nobody_touched_for_a_day_are_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let running = dir.path().join(format!("{PARTIAL}1.mov"));
        // It has the date of its original already.
        let old = SystemTime::now() - STALE * 30;
        File::create(&running).unwrap().set_modified(old).unwrap();
        Output::open(dir.path(), &[]).unwrap();
        assert!(running.exists());
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let now = now.as_secs().cast_signed();
        assert!(!is_stale(now) && is_stale(now - 25 * 3600));
    }

    #[test]
    fn a_second_name_for_the_archive_is_found_by_what_the_folders_are() {
        // A bind mount cannot be made here, so the identities stand in for it.
        let base = tempfile::tempdir().unwrap();
        let archive = base.path().join("archive");
        std::fs::create_dir_all(archive.join(".orchard")).unwrap();
        std::fs::create_dir_all(archive.join("DCIM/100APPLE")).unwrap();
        let photo = archive.join("DCIM/100APPLE/a.jpg");
        std::fs::write(&photo, b"x").unwrap();
        let elsewhere = base.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let chain = archive_folders(&[&photo]);
        assert!(chain.contains(&id_of(&archive)) && chain.contains(&id_of(&archive.join("DCIM"))));
        // Only up to the archive: the folders above it are shared with everything.
        assert!(!chain.contains(&id_of(base.path())));
        assert!(refuse_archive(&elsewhere, &chain).is_ok());
        let renamed = [id_of(&elsewhere)];
        assert!(matches!(
            refuse_archive(&elsewhere, &renamed),
            Err(OutputError::InsideArchive(_))
        ));
        assert!(matches!(
            refuse_archive(&elsewhere.join("sub"), &renamed),
            Err(OutputError::InsideArchive(_))
        ));
        // A source that is in no archive says nothing about its folders.
        let loose = elsewhere.join("loose.jpg");
        std::fs::write(&loose, b"x").unwrap();
        assert!(archive_folders(&[&loose]).is_empty());
    }
}
