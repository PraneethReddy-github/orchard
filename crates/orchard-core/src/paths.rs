//! XDG locations, always created private to the current user.

use std::ffi::OsString;
use std::fs::{DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::product::{NAME, SLUG};

#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub cache: PathBuf,
    pub runtime: PathBuf,
    /// Entries here are started with the session.
    pub autostart: PathBuf,
    /// Where systemd looks for units of this user.
    pub units: PathBuf,
    /// Where other programs of this user look for data, such as menu entries.
    pub shared: PathBuf,
    /// Files from phones go here unless the user chooses another folder.
    pub received: PathBuf,
}

/// A Flatpak has a folder of its own in every start, and one that all its starts share.
fn shared_runtime(runtime: PathBuf, flatpak: Option<OsString>) -> PathBuf {
    match flatpak {
        Some(id) => runtime.join("app").join(id),
        None => runtime,
    }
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
        let config = absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let shared = absolute("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
        Ok(Self {
            data: shared.join(SLUG),
            shared,
            cache: absolute("XDG_CACHE_HOME")
                .unwrap_or_else(|| home.join(".cache"))
                .join(SLUG),
            runtime: shared_runtime(runtime, std::env::var_os("FLATPAK_ID")).join(SLUG),
            received: usual_folder(&home, &config),
            autostart: config.join("autostart"),
            units: config.join("systemd/user"),
        })
    }

    pub fn under(root: &Path) -> Self {
        Self {
            data: root.join("data"),
            cache: root.join("cache"),
            runtime: root.join("run"),
            autostart: root.join("autostart"),
            units: root.join("units"),
            shared: root.join("share"),
            received: root.join("received"),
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

    /// A private place for the certificate of the connection for phones.
    pub fn certificate(&self) -> PathBuf {
        self.data.join("certificate")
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

    /// Private copies of files that other programs opened from a device.
    pub fn opened(&self) -> PathBuf {
        self.cache.join("opened")
    }

    /// Folders that wait for a phone, packed.
    pub fn outgoing(&self) -> PathBuf {
        self.data.join("outgoing")
    }

    /// Where devices are mounted.
    pub fn mounts(&self) -> PathBuf {
        self.runtime.join("mounts")
    }

    pub fn log(&self) -> PathBuf {
        self.data.join("service.log")
    }

    pub fn lock(&self) -> PathBuf {
        self.runtime.join("service.lock")
    }
}

/// `Downloads/Orchard`, wherever this desktop keeps its downloads.
fn usual_folder(home: &Path, config: &Path) -> PathBuf {
    let text = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    let line = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="));
    let named = line.map(|value| value.trim().trim_matches('"'));
    let downloads = named.and_then(|value| match value.strip_prefix("$HOME/") {
        Some(rest) => Some(home.join(rest)),
        None => Some(PathBuf::from(value)).filter(|path| path.is_absolute()),
    });
    downloads
        .unwrap_or_else(|| home.join("Downloads"))
        .join(NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn received_files_go_to_the_downloads_of_this_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let home = Path::new("/home/me");
        let usual = |text: &str| {
            std::fs::write(dir.path().join("user-dirs.dirs"), text).unwrap();
            usual_folder(home, dir.path())
        };
        assert_eq!(usual(""), home.join("Downloads/Orchard"));
        let line = "# a comment\nXDG_DOWNLOAD_DIR=\"$HOME/Hämtat\"\n";
        assert_eq!(usual(line), home.join("Hämtat/Orchard"));
        let line = "XDG_DOWNLOAD_DIR=\"/data/new\"";
        assert_eq!(usual(line), Path::new("/data/new/Orchard"));
    }

    #[test]
    fn every_start_of_a_flatpak_meets_the_same_service() {
        let runtime = PathBuf::from("/run/user/1000");
        assert_eq!(shared_runtime(runtime.clone(), None), runtime);
        assert_eq!(
            shared_runtime(runtime, Some("local.orchard.Orchard".into())),
            PathBuf::from("/run/user/1000/app/local.orchard.Orchard")
        );
    }
}
