//! Access to the files on a device. Only `Folder` can change anything.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub size: u64,
    pub modified_ns: i64,
    pub is_dir: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("the device was disconnected")]
    Gone,
    #[error("the device is locked")]
    Locked,
    #[error("the file is no longer on the device")]
    NotFound,
    #[error("the device does not allow reading this file")]
    Denied,
    #[error("there is something with that name already")]
    Exists,
    #[error("there is no space left")]
    Full,
    #[error("the device could not read this file: {0}")]
    Failed(String),
}

impl SourceError {
    /// The session itself is unusable, so trying the next file is pointless.
    pub fn ends_session(&self) -> bool {
        matches!(self, Self::Gone | Self::Locked)
    }
}

/// Paths are relative to the media root and separated by `/`.
pub trait Source: Send {
    /// Names in a folder, without `.` and `..`.
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError>;
    fn stat(&mut self, path: &str) -> Result<Meta, SourceError>;
    /// Streams a file from `offset`. The sink can stop early.
    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError>;
}

/// A place that Orchard may change: this computer, or the documents of an app. The photos of
/// a device never implement this.
pub trait Folder: Source {
    fn make_folder(&mut self, path: &str) -> Result<(), SourceError>;
    /// Starts a new file, which `append` and `finish` then belong to.
    fn create(&mut self, path: &str) -> Result<(), SourceError>;
    fn append(&mut self, bytes: &[u8]) -> Result<(), SourceError>;
    fn finish(&mut self, modified_ns: i64) -> Result<(), SourceError>;
    /// Moves inside the same place. Never replaces anything.
    fn rename(&mut self, from: &str, to: &str) -> Result<(), SourceError>;
    /// Removes for good. On a device also a folder with everything in it.
    fn remove(&mut self, path: &str) -> Result<(), SourceError>;
}

/// A folder that already holds device media, such as an existing mount.
pub struct FolderSource {
    root: PathBuf,
}

impl FolderSource {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn resolve(&self, path: &str) -> Result<PathBuf, SourceError> {
        is_safe(path)
            .then(|| self.root.join(path))
            .ok_or(SourceError::Denied)
    }
}

impl Source for FolderSource {
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(self.resolve(folder)?).map_err(refused)? {
            let name = entry.map_err(refused)?.file_name();
            names.push(name.into_string().map_err(|name| {
                SourceError::Failed(format!("{} is not valid text", name.to_string_lossy()))
            })?);
        }
        Ok(names)
    }

    fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
        let meta = std::fs::symlink_metadata(self.resolve(path)?).map_err(refused)?;
        if meta.is_symlink() {
            return Err(SourceError::Denied);
        }
        let modified = meta.modified().map_err(refused)?;
        Ok(Meta {
            size: meta.len(),
            modified_ns: modified
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            is_dir: meta.is_dir(),
        })
    }

    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError> {
        let mut file = File::open(self.resolve(path)?).map_err(refused)?;
        file.seek(SeekFrom::Start(offset)).map_err(refused)?;
        let mut buffer = vec![0; 256 * 1024];
        loop {
            let count = file.read(&mut buffer).map_err(refused)?;
            if count == 0 || sink(&buffer[..count]).is_break() {
                return Ok(());
            }
        }
    }
}

/// Accepts only plain relative paths, so a hostile name cannot leave its folder.
pub fn is_safe(path: &str) -> bool {
    !path.contains('\0')
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

pub(crate) fn refused(error: io::Error) -> SourceError {
    // A FUSE mount whose device left answers with these codes.
    const ENXIO: i32 = 6;
    const EIO: i32 = 5;
    const ENODEV: i32 = 19;
    const ENOTCONN: i32 = 107;
    match (error.kind(), error.raw_os_error()) {
        (_, Some(ENXIO | EIO | ENODEV | ENOTCONN)) => SourceError::Gone,
        (io::ErrorKind::NotFound, _) => SourceError::NotFound,
        (io::ErrorKind::PermissionDenied, _) => SourceError::Denied,
        (io::ErrorKind::AlreadyExists, _) => SourceError::Exists,
        (io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded, _) => SourceError::Full,
        _ => SourceError::Failed(error.to_string()),
    }
}
