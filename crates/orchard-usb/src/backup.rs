//! Lets a device write its backup into a folder.
//!
//! The device decides what is sent, moved and removed. [`Files`] keeps all of that inside the
//! folder of the device, through a handle that stays on its drive even if another folder
//! appears at the same path. It never writes into an existing file, because that can be shared
//! with an earlier backup.

use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, OpenOptions, OpenOptionsExt};
use idevice::lockdown::LockdownClient;
use idevice::mobilebackup2::{
    BackupDelegate, BackupProgress, DirEntryInfo, MobileBackup2Client, RestoreOptions,
};
use idevice::provider::IdeviceProvider;
use idevice::{IdeviceError, IdeviceService};
use orchard_core::backup::{BackupError, free_bytes};
use orchard_core::source::SourceError;
use plist::{Dictionary, Value};

use crate::UsbBus;
use crate::media::answer;

/// Connecting and the first questions.
const START: Duration = Duration::from_secs(30);
/// A device can take long to prepare a large backup, and somebody has to enter the passcode.
const SILENCE: Duration = Duration::from_secs(30 * 60);
const PASSCODE: Duration = Duration::from_secs(180);
const LOOK: Duration = Duration::from_millis(250);

type Fault = Arc<Mutex<Option<io::Error>>>;
type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl UsbBus {
    pub(crate) async fn will_encrypt(&self, udid: &str) -> Result<bool, SourceError> {
        answer(async {
            let provider = self.provider(udid).await?;
            let mut lockdown = LockdownClient::connect(&provider).await?;
            lockdown
                .start_session(&provider.get_pairing_file().await?)
                .await?;
            let domain = Some("com.apple.mobile.backup");
            let all = lockdown.get_value(None, domain).await?;
            // Absent on a device that never had a password for its backups.
            let set = all.as_dictionary().and_then(|all| all.get("WillEncrypt"));
            Ok(set.and_then(Value::as_boolean).unwrap_or(false))
        })
        .await
    }

    /// Sets a password for all backups of the device, or removes it with the present one.
    pub(crate) async fn protect_backups(
        &self,
        udid: &str,
        password: &str,
        on: bool,
        scratch: &Path,
    ) -> Result<(), BackupError> {
        static NEVER: AtomicBool = AtomicBool::new(false);
        let files = Files::new(scratch, udid, &|_, _| {}, &NEVER)?;
        let ask = async {
            let provider = self.provider(udid).await?;
            let mut client = MobileBackup2Client::connect(&provider).await?;
            let (old, new) = if on {
                (None, Some(password))
            } else {
                (Some(password), None)
            };
            client
                .change_password_from_path(scratch, old, new, &files)
                .await
        };
        // Somebody has to enter the passcode on the device.
        let asked = match tokio::time::timeout(PASSCODE, ask).await {
            Ok(done) => done.map_err(|error| from_device(&error)),
            Err(_) => Err(BackupError::Silent),
        };
        // The protocol does not tell whether the device agreed, so look. That also counts if
        // the answer was lost.
        match (self.will_encrypt(udid).await, asked) {
            (Ok(now), _) if now == on => Ok(()),
            (_, Err(error)) => Err(error),
            (Ok(_), _) if on => Err(BackupError::Refused("it did not take the password".into())),
            (Ok(_), _) => Err(BackupError::Refused("the password may be wrong".into())),
            (Err(error), _) => Err(BackupError::Refused(error.to_string())),
        }
    }

    pub(crate) async fn receive_backup(
        &self,
        udid: &str,
        into: &Path,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError> {
        let files = Files::new(into, udid, progress, stop)?;
        let start = async {
            let provider = self.provider(udid).await?;
            let mut lockdown = LockdownClient::connect(&provider).await?;
            lockdown
                .start_session(&provider.get_pairing_file().await?)
                .await?;
            let facts = lockdown.get_value(None, None).await?;
            let client = MobileBackup2Client::connect(&provider).await?;
            Ok::<_, IdeviceError>((facts, client))
        };
        let (facts, mut client) = tokio::time::timeout(START, start)
            .await
            .map_err(|_| BackupError::Silent)?
            .map_err(|error| from_device(&error))?;
        let info = describe(udid, facts.as_dictionary());
        files.dir.create_dir_all(udid)?;
        let mut file = replace(&files.dir, &Path::new(udid).join("Info.plist"))?;
        plist::to_writer_xml(&mut file, &info).map_err(io::Error::other)?;

        let ended = tokio::select! {
            ended = client.backup_from_path(into, Some(udid), None, &files) => ended,
            reason = files.given_up() => return Err(reason),
        };
        files.conclude(ended)
    }

    pub(crate) async fn send_backup(
        &self,
        udid: &str,
        from: &Path,
        source: &str,
        password: Option<&str>,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError> {
        let files = Files::new(from, source, progress, stop)?;
        let start = async {
            let provider = self.cable(udid).await?;
            MobileBackup2Client::connect(&provider).await
        };
        let mut client = tokio::time::timeout(START, start)
            .await
            .map_err(|_| BackupError::Silent)?
            .map_err(|error| from_device(&error))?;
        let mut options = RestoreOptions::new()
            .with_preserve_settings(false)
            .with_system_files(true);
        options.password = password.map(str::to_owned);
        let ended = tokio::select! {
            ended = client.restore_from_path(from, Some(source), Some(options), &files) => ended,
            reason = files.given_up() => return Err(reason),
        };
        files.conclude(ended)
    }
}

fn from_device(error: &IdeviceError) -> BackupError {
    match error {
        IdeviceError::DeviceNotFound | IdeviceError::Socket(_) | IdeviceError::Usbmuxd(_) => {
            BackupError::Gone
        }
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => {
            BackupError::Refused("it is locked. Unlock it and try again".into())
        }
        other => BackupError::Refused(other.to_string()),
    }
}

/// What other programs expect to find about the device next to its files.
fn describe(udid: &str, facts: Option<&Dictionary>) -> Dictionary {
    let mut info = Dictionary::new();
    for (name, key) in [
        ("Build Version", "BuildVersion"),
        ("Device Name", "DeviceName"),
        ("Display Name", "DeviceName"),
        ("Product Type", "ProductType"),
        ("Product Version", "ProductVersion"),
        ("Serial Number", "SerialNumber"),
    ] {
        if let Some(value) = facts.and_then(|facts| facts.get(key)) {
            info.insert(name.into(), value.clone());
        }
    }
    // Other programs cannot read a date with parts of a second.
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = UNIX_EPOCH + Duration::from_secs(now.map_or(0, |now| now.as_secs()));
    info.insert("Last Backup Date".into(), Value::Date(now.into()));
    info.insert("Target Identifier".into(), udid.into());
    info.insert("Target Type".into(), "Device".into());
    info.insert("Unique Identifier".into(), udid.to_uppercase().into());
    info
}

/// Makes a new file in place of an old one, which stays what it was where else it is linked.
fn replace(dir: &Dir, path: &Path) -> io::Result<File> {
    match dir.remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut options = OpenOptions::new();
    dir.open_with(path, options.write(true).create_new(true).mode(0o600))
}

struct Files<'a> {
    /// The folder of the backup, as the protocol names it.
    base: PathBuf,
    dir: Dir,
    /// The only thing in that folder that the device may change.
    udid: &'a str,
    progress: &'a (dyn Fn(u64, Option<f64>) + Send + Sync),
    stop: &'a AtomicBool,
    /// The first thing that could not be written.
    fault: Fault,
    heard: Mutex<Instant>,
}

impl<'a> Files<'a> {
    fn new(
        base: &Path,
        udid: &'a str,
        progress: &'a (dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &'a AtomicBool,
    ) -> io::Result<Self> {
        Ok(Self {
            base: base.to_owned(),
            dir: Dir::open_ambient_dir(base, ambient_authority())?,
            udid,
            progress,
            stop,
            fault: Arc::default(),
            heard: Mutex::new(Instant::now()),
        })
    }

    /// The path below the folder of the backup, if the device may touch it. Anything else does
    /// not exist for it, which only ends the backup if it wanted to write there.
    fn own<'p>(&self, path: &'p Path) -> io::Result<&'p Path> {
        path.strip_prefix(&self.base)
            .ok()
            .filter(|path| path.starts_with(self.udid))
            .ok_or_else(|| {
                let text = "the device named a file outside its own folder";
                io::Error::new(io::ErrorKind::NotFound, text)
            })
    }

    /// Ends when the person stops the backup, or when nothing was heard for too long.
    async fn given_up(&self) -> BackupError {
        loop {
            tokio::time::sleep(LOOK).await;
            if self.stop.load(Ordering::Relaxed) {
                return BackupError::Stopped;
            }
            if self.heard.lock().is_ok_and(|at| at.elapsed() > SILENCE) {
                return BackupError::Silent;
            }
        }
    }

    /// What the end of the conversation means.
    fn conclude(&self, ended: Result<Option<Dictionary>, IdeviceError>) -> Result<(), BackupError> {
        // What went wrong here explains more than what the protocol made of it.
        if let Some(error) = self.fault.lock().ok().and_then(|mut fault| fault.take()) {
            return Err(error.into());
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(BackupError::Stopped);
        }
        let ended = ended.map_err(|error| from_device(&error))?;
        let ended = ended.ok_or_else(|| BackupError::Refused("it gave no reason".into()))?;
        match ended.get("ErrorCode").and_then(Value::as_signed_integer) {
            None | Some(0) => Ok(()),
            Some(code) => {
                let said = ended.get("ErrorDescription").and_then(Value::as_string);
                let said = said.unwrap_or("it gave no reason");
                Err(BackupError::Refused(format!("{said} ({code})")))
            }
        }
    }

    fn hear(&self) {
        if let Ok(mut heard) = self.heard.lock() {
            *heard = Instant::now();
        }
    }

    /// The device may ask for what is not there. Everything else that fails ends the backup.
    fn told<T>(&self, done: io::Result<T>) -> Result<T, IdeviceError> {
        self.hear();
        done.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => IdeviceError::NotFound,
            _ => IdeviceError::InternalError(keep(&self.fault, error)),
        })
    }
}

/// Remembers why writing failed, because the protocol only passes on the words.
struct Kept {
    file: File,
    fault: Fault,
}

fn keep(fault: &Fault, error: io::Error) -> String {
    let text = error.to_string();
    if let Ok(mut fault) = fault.lock() {
        fault.get_or_insert(error);
    }
    text
}

impl Write for Kept {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.write(bytes).map_err(|error| {
            let kind = error.kind();
            // `write_all` tries again after this one.
            if kind != io::ErrorKind::Interrupted {
                keep(&self.fault, error);
            }
            kind.into()
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn remove(dir: &Dir, path: &Path) -> io::Result<()> {
    if dir.symlink_metadata(path)?.is_dir() {
        dir.remove_dir_all(path)
    } else {
        dir.remove_file(path)
    }
}

fn copy(dir: &Dir, from: &Path, to: &Path) -> io::Result<()> {
    if dir.symlink_metadata(from)?.is_dir() {
        dir.create_dir_all(to)?;
        for entry in dir.read_dir(from)? {
            let name = entry?.file_name();
            copy(dir, &from.join(&name), &to.join(&name))?;
        }
        return Ok(());
    }
    io::copy(&mut dir.open(from)?, &mut replace(dir, to)?).map(|_| ())
}

fn list(dir: &Dir, path: &Path) -> io::Result<Vec<DirEntryInfo>> {
    dir.read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            let meta = entry.metadata()?;
            Ok(DirEntryInfo {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir: meta.is_dir(),
                is_file: meta.is_file(),
                size: meta.len(),
                modified: meta.modified().ok().map(|at| at.into_std()),
            })
        })
        .collect()
}

/// All of this blocks. The whole backup runs on a thread for that.
impl BackupDelegate for Files<'_> {
    fn get_free_disk_space(&self, path: &Path) -> u64 {
        self.hear();
        free_bytes(path).unwrap_or(0)
    }

    fn open_file_read<'a>(
        &'a self,
        path: &'a Path,
    ) -> Work<'a, Result<Box<dyn Read + Send>, IdeviceError>> {
        Box::pin(async move {
            let file = self.told(self.own(path).and_then(|path| self.dir.open(path)))?;
            Ok(Box::new(file) as Box<dyn Read + Send>)
        })
    }

    fn create_file_write<'a>(
        &'a self,
        path: &'a Path,
    ) -> Work<'a, Result<Box<dyn Write + Send>, IdeviceError>> {
        Box::pin(async move {
            self.hear();
            // A missing folder means here that the drive went away.
            let file = self
                .own(path)
                .and_then(|path| replace(&self.dir, path))
                .map_err(|error| IdeviceError::InternalError(keep(&self.fault, error)))?;
            let fault = self.fault.clone();
            Ok(Box::new(Kept { file, fault }) as Box<dyn Write + Send>)
        })
    }

    fn create_dir_all<'a>(&'a self, path: &'a Path) -> Work<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            self.told(
                self.own(path)
                    .and_then(|path| self.dir.create_dir_all(path)),
            )
        })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> Work<'a, Result<(), IdeviceError>> {
        Box::pin(async move { self.told(self.own(path).and_then(|path| remove(&self.dir, path))) })
    }

    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> Work<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            let (from, to) = (self.told(self.own(from))?, self.told(self.own(to))?);
            // What is in the way goes, but only for something that is there.
            self.told(self.dir.symlink_metadata(from))?;
            if from != to && self.dir.is_dir(to) {
                self.told(remove(&self.dir, to))?;
            }
            self.told(self.dir.rename(from, &self.dir, to))
        })
    }

    fn copy<'a>(&'a self, from: &'a Path, to: &'a Path) -> Work<'a, Result<(), IdeviceError>> {
        Box::pin(async move {
            let (from, to) = (self.told(self.own(from))?, self.told(self.own(to))?);
            self.told(copy(&self.dir, from, to))
        })
    }

    fn exists<'a>(&'a self, path: &'a Path) -> Work<'a, bool> {
        Box::pin(async move {
            self.own(path)
                .is_ok_and(|path| self.dir.symlink_metadata(path).is_ok())
        })
    }

    fn is_dir<'a>(&'a self, path: &'a Path) -> Work<'a, bool> {
        Box::pin(async move { self.own(path).is_ok_and(|path| self.dir.is_dir(path)) })
    }

    fn list_dir<'a>(&'a self, path: &'a Path) -> Work<'a, Result<Vec<DirEntryInfo>, IdeviceError>> {
        Box::pin(async move { self.told(self.own(path).and_then(|path| list(&self.dir, path))) })
    }

    fn on_progress(&self, progress: BackupProgress) {
        self.hear();
        let share = progress.overall_progress;
        let share = (share >= 0.0).then(|| (share / 100.0).min(1.0));
        (self.progress)(progress.session_bytes_done, share);
    }
}
