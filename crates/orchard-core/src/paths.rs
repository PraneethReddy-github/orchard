//! XDG locations, always created private to the current user.

use std::fs::{DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::product::SLUG;

#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub cache: PathBuf,
    pub runtime: PathBuf,
    /// Entries here are started with the session.
    pub autostart: PathBuf,
}

impl Paths {
    /// Resolves locations from the environment without touching the disk.
    pub fn from_env() -> io::Result<Self> {
        let absolute = |key: &str| {
            std::env::var_os(key)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let home = absolute("HOME")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
        // Without a per-user runtime directory there is no safe place for the socket.
        let runtime = absolute("XDG_RUNTIME_DIR")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "XDG_RUNTIME_DIR is not set"))?;
        Ok(Self {
            data: absolute("XDG_DATA_HOME")
                .unwrap_or_else(|| home.join(".local/share"))
                .join(SLUG),
            cache: absolute("XDG_CACHE_HOME")
                .unwrap_or_else(|| home.join(".cache"))
                .join(SLUG),
            runtime: runtime.join(SLUG),
            autostart: absolute("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("autostart"),
        })
    }

    pub fn under(root: &Path) -> Self {
        Self {
            data: root.join("data"),
            cache: root.join("cache"),
            runtime: root.join("run"),
            autostart: root.join("autostart"),
        }
    }

    pub fn create(&self) -> io::Result<()> {
        for dir in [&self.data, &self.cache, &self.runtime] {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    pub fn database(&self) -> PathBuf {
        self.data.join("orchard.db")
    }

    /// Exists only while the clipboard history is kept on disk.
    pub fn clips(&self) -> PathBuf {
        self.data.join("clips.db")
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.join("service.sock")
    }

    pub fn scratch(&self) -> PathBuf {
        self.data.join("scratch")
    }

    pub fn pictures(&self) -> PathBuf {
        self.cache.join("pictures")
    }

    pub fn log(&self) -> PathBuf {
        self.data.join("service.log")
    }

    pub fn lock(&self) -> PathBuf {
        self.runtime.join("service.lock")
    }
}
