//! The places whose files can be looked at, and the files of this computer.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::ControlFlow;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::catalog::Asset;
use crate::source::{Folder, FolderSource, Meta, Source, SourceError, refused};

/// Paths in a place start with `/`, which is the place itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FilePlace {
    Computer,
    /// The photos and other media of a device. Never changed by Orchard.
    Media {
        udid: String,
    },
    /// The documents that an app shares.
    App {
        udid: String,
        app: String,
    },
}

impl FilePlace {
    pub fn device(&self) -> Option<&str> {
        match self {
            Self::Computer => None,
            Self::Media { udid } | Self::App { udid, .. } => Some(udid),
        }
    }

    pub fn is_writable(&self) -> bool {
        !matches!(self, Self::Media { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Folder,
    File,
    /// Neither, or it could not be looked at.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Unix milliseconds.
    pub modified: Option<i64>,
    /// Points somewhere else, and is never followed while copying.
    pub link: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// Entries of a very large folder that are not in this list.
    pub left_out: usize,
    /// Whether files can be put here.
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Match {
    pub path: String,
    pub entry: Entry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Contents {
    pub files: u64,
    pub bytes: u64,
    /// False if counting took too long or something could not be read.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct FileDetails {
    pub path: String,
    pub entry: Entry,
    /// Only for folders.
    pub contents: Option<Contents>,
    /// A small JPEG in Base64.
    pub picture: Option<String>,
    /// The beginning of a text file.
    pub text: Option<String>,
    /// The photo or video that this file belongs to.
    pub asset: Option<Asset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Bookmark {
    pub place: FilePlace,
    pub path: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Mount {
    pub place: FilePlace,
    /// On this computer.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct NotCopied {
    pub path: String,
    pub reason: String,
}

/// The copy between two places that runs now or ran last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct FileCopy {
    pub to: FilePlace,
    pub folder: String,
    pub running: bool,
    pub files: u64,
    pub total: u64,
    pub bytes: u64,
    pub total_bytes: u64,
    /// The first ones of `failures`.
    pub failed: Vec<NotCopied>,
    pub failures: u64,
    /// Why it ended early.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ExplorerState {
    /// The user's folder on this computer.
    pub home: String,
    /// Grows whenever Orchard changed files, so that lists are read again.
    pub changes: u32,
    pub copy: Option<FileCopy>,
    pub mounts: Vec<Mount>,
    pub bookmarks: Vec<Bookmark>,
}

/// Every file of this computer that the user can reach. Paths are relative to `/`.
/// Links are not followed at the end of a path, so that a copy never leaves its folder.
pub struct Computer {
    files: FolderSource,
    writing: Option<File>,
}

impl Default for Computer {
    fn default() -> Self {
        Self {
            files: FolderSource::new("/"),
            writing: None,
        }
    }
}

impl Source for Computer {
    /// A name that is not text comes back changed, and looking at it then fails. That way
    /// it is reported instead of being left out silently.
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
        std::fs::read_dir(self.files.resolve(folder)?)
            .map_err(refused)?
            .map(|entry| {
                let name = entry.map_err(refused)?.file_name();
                Ok(name.to_string_lossy().into_owned())
            })
            .collect()
    }

    fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
        self.files.stat(path)
    }

    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError> {
        // Opening a pipe would wait for its other end forever.
        let kind = std::fs::metadata(self.files.resolve(path)?).map_err(refused)?;
        if !kind.is_file() {
            return Err(SourceError::Denied);
        }
        self.files.read(path, offset, sink)
    }
}

impl Folder for Computer {
    fn make_folder(&mut self, path: &str) -> Result<(), SourceError> {
        std::fs::create_dir(self.files.resolve(path)?).map_err(refused)
    }

    fn create(&mut self, path: &str) -> Result<(), SourceError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(self.files.resolve(path)?)
            .map_err(refused)?;
        self.writing = Some(file);
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), SourceError> {
        let file = self.writing.as_mut().ok_or(SourceError::NotFound)?;
        file.write_all(bytes).map_err(refused)
    }

    fn finish(&mut self, modified_ns: i64) -> Result<(), SourceError> {
        let file = self.writing.take().ok_or(SourceError::NotFound)?;
        if let Ok(ns) = u64::try_from(modified_ns)
            && ns > 0
        {
            // Some file systems refuse old dates, which is not worth a failure.
            let _ = file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_nanos(ns));
        }
        file.sync_all().map_err(refused)
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), SourceError> {
        let (from, to) = (self.files.resolve(from)?, self.files.resolve(to)?);
        match renameat_with(CWD, &from, CWD, &to, RenameFlags::NOREPLACE) {
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
                // shortcut: another program could create the file between these two steps, on
                // file systems that cannot refuse to replace.
                if to.symlink_metadata().is_ok() {
                    return Err(SourceError::Exists);
                }
                std::fs::rename(from, to).map_err(refused)
            }
            result => result.map_err(|error| refused(error.into())),
        }
    }

    /// Only files. Everything else goes to the trash of the desktop.
    fn remove(&mut self, path: &str) -> Result<(), SourceError> {
        std::fs::remove_file(self.files.resolve(path)?).map_err(refused)
    }
}

/// Follows a link, unlike `Computer::stat`, because a person looking at a list expects that.
pub fn local_entry(path: &Path, name: String) -> Entry {
    let own = path.symlink_metadata().ok();
    let link = own.as_ref().is_some_and(std::fs::Metadata::is_symlink);
    let meta = if link { path.metadata().ok() } else { own };
    let kind = match &meta {
        Some(meta) if meta.is_dir() => EntryKind::Folder,
        Some(meta) if meta.is_file() => EntryKind::File,
        _ => EntryKind::Other,
    };
    let modified = meta.as_ref().and_then(|m| m.modified().ok());
    Entry {
        name,
        kind,
        size: meta.as_ref().map_or(0, std::fs::Metadata::len),
        modified: modified
            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
            .and_then(|at| i64::try_from(at.as_millis()).ok()),
        link,
    }
}

pub type Visit<'a> = dyn FnMut(&str, Result<Meta, SourceError>) -> ControlFlow<()> + 'a;

/// Visits everything below a folder, each folder before what is in it. Errors about single
/// entries go to `visit`; only the end of the session stops the walk by itself.
pub fn walk(
    source: &mut dyn Source,
    folder: &str,
    visit: &mut Visit<'_>,
) -> Result<(), SourceError> {
    let mut waiting = vec![folder.to_owned()];
    while let Some(folder) = waiting.pop() {
        let mut names = match source.list(&folder) {
            Err(error) if !error.ends_session() => {
                if visit(&folder, Err(error)).is_break() {
                    return Ok(());
                }
                continue;
            }
            names => names?,
        };
        names.sort_unstable();
        let mut folders = Vec::new();
        for name in names {
            let path = join(&folder, &name);
            let meta = match source.stat(&path) {
                Err(error) if error.ends_session() => return Err(error),
                meta => meta,
            };
            let is_folder = matches!(&meta, Ok(meta) if meta.is_dir);
            if visit(&path, meta).is_break() {
                return Ok(());
            }
            if is_folder {
                folders.push(path);
            }
        }
        waiting.extend(folders.into_iter().rev());
    }
    Ok(())
}

pub fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.into()
    } else {
        format!("{folder}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative(path: &Path) -> String {
        path.to_str().unwrap()[1..].into()
    }

    #[test]
    fn nothing_on_the_computer_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| relative(&dir.path().join(name));
        let mut computer = Computer::default();
        std::fs::write(dir.path().join("taken"), "old").unwrap();

        assert!(matches!(
            computer.create(&at("taken")),
            Err(SourceError::Exists)
        ));
        computer.create(&at("new")).unwrap();
        computer.append(b"abc").unwrap();
        computer.finish(1_700_000_000_000_000_000).unwrap();
        assert!(matches!(
            computer.rename(&at("new"), &at("taken")),
            Err(SourceError::Exists)
        ));
        assert_eq!(std::fs::read(dir.path().join("taken")).unwrap(), b"old");
        computer.rename(&at("new"), &at("other")).unwrap();
        let meta = computer.stat(&at("other")).unwrap();
        assert_eq!(meta.modified_ns, 1_700_000_000_000_000_000);
        assert_eq!(meta.size, 3);
        assert!(computer.make_folder(&at("other")).is_err());
        assert!(computer.stat("../etc/passwd").is_err());
    }

    #[test]
    fn a_walk_reports_links_and_does_not_follow_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("a/deep")).unwrap();
        std::fs::write(root.join("a/deep/one"), "1").unwrap();
        std::fs::write(root.join("b"), "22").unwrap();
        std::os::unix::fs::symlink(root, root.join("a/loop")).unwrap();
        let base = relative(root);
        let mut seen = Vec::new();
        walk(&mut Computer::default(), &base, &mut |path, meta| {
            seen.push((path[base.len() + 1..].to_owned(), meta.is_ok()));
            ControlFlow::Continue(())
        })
        .unwrap();
        let expected = [
            ("a", true),
            ("b", true),
            ("a/deep", true),
            ("a/loop", false),
            ("a/deep/one", true),
        ];
        assert_eq!(seen, expected.map(|(path, ok)| (path.to_owned(), ok)));
        assert!(local_entry(&root.join("a/loop"), "loop".into()).link);
    }

    #[test]
    fn a_pipe_is_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let read = Computer::default().read(&relative(&pipe), 0, &mut |_| ControlFlow::Break(()));
        assert!(matches!(read, Err(SourceError::Denied)));
        assert_eq!(local_entry(&pipe, "pipe".into()).kind, EntryKind::Other);
    }
}
