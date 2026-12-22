//! Deterministic devices for tests and explicit development sessions.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use orchard_core::backup::BackupError;
use orchard_core::device::{
    BusEvent, DeviceBus, DeviceError, Facts, Link, Report, SharingApp, Trust,
};
use orchard_core::explore::Computer;
use orchard_core::inspect::InstalledApp;
use orchard_core::source::{Folder, FolderSource, Meta, Source, SourceError};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};

#[derive(Debug, Clone, Deserialize)]
pub struct Device {
    pub udid: String,
    pub trust: Trust,
    /// Shown only once the device is trusted.
    pub facts: Facts,
    /// Answers given to successive trust requests. The last one repeats.
    #[serde(default)]
    pub answers: Vec<Trust>,
    #[serde(default)]
    pub delay_ms: u64,
    /// Folder that stands in for the device's media.
    #[serde(default)]
    pub media: Option<PathBuf>,
    /// Folder that stands in for the backup the device would send.
    #[serde(default)]
    pub backup: Option<PathBuf>,
    /// Folder with one folder for each app that shares its documents.
    #[serde(default)]
    pub apps: Option<PathBuf>,
    /// Folder with `apps.json`, `log.txt`, `screen.png` and a folder `crashes`.
    #[serde(default)]
    pub inspect: Option<PathBuf>,
    /// Pause before every 256 KiB, to make copies observable.
    #[serde(default)]
    pub chunk_delay_ms: u64,
}

struct Simulated {
    device: Device,
    asked: usize,
    attached: bool,
}

pub struct SimulatedBus {
    /// In the order they were attached.
    devices: Arc<Mutex<Vec<Simulated>>>,
    events: broadcast::Sender<BusEvent>,
}

impl Default for SimulatedBus {
    fn default() -> Self {
        Self {
            devices: Arc::default(),
            events: broadcast::channel(64).0,
        }
    }
}

impl SimulatedBus {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let bus = Self::default();
        for device in serde_json::from_slice::<Vec<Device>>(&std::fs::read(path)?)? {
            bus.attach(device);
        }
        Ok(bus)
    }

    pub fn attach(&self, device: Device) {
        let udid = device.udid.clone();
        let mut devices = self.lock();
        devices.retain(|d| d.device.udid != udid);
        devices.push(Simulated {
            device,
            asked: 0,
            attached: true,
        });
        drop(devices);
        self.emit(BusEvent::Attached {
            udid,
            link: Link::Usb,
        });
    }

    pub fn trust_of(&self, udid: &str) -> Option<Trust> {
        find(&mut self.lock(), udid).map(|d| d.device.trust)
    }

    pub fn times_asked(&self, udid: &str) -> usize {
        find(&mut self.lock(), udid).map_or(0, |d| d.asked)
    }

    pub fn detach(&self, udid: &str) {
        if let Some(entry) = find(&mut self.lock(), udid) {
            entry.attached = false;
        }
        self.emit(BusEvent::Detached {
            udid: udid.into(),
            link: Link::Usb,
        });
    }

    pub fn set_trust(&self, udid: &str, trust: Trust) {
        if let Some(entry) = find(&mut self.lock(), udid) {
            entry.device.trust = trust;
        }
    }

    /// Announces that the bus itself failed or came back.
    pub fn emit(&self, event: BusEvent) {
        // Nobody listening is fine: a new watcher starts from the current list.
        let _ = self.events.send(event);
    }

    fn attached<T>(
        &self,
        udid: &str,
        with: impl FnOnce(&mut Simulated) -> T,
    ) -> Result<T, DeviceError> {
        find(&mut self.lock(), udid)
            .filter(|d| d.attached)
            .map(with)
            .ok_or(DeviceError::Gone)
    }

    fn folder(
        &self,
        udid: &str,
        which: impl FnOnce(&Device) -> Option<PathBuf>,
    ) -> Result<PathBuf, SourceError> {
        self.attached(udid, |d| {
            (d.device.trust == Trust::Trusted).then(|| which(&d.device))
        })
        .map_err(|_| SourceError::Gone)?
        .ok_or(SourceError::Locked)?
        .ok_or(SourceError::Denied)
    }

    fn media(&self, udid: &str, folder: PathBuf) -> SimulatedMedia {
        SimulatedMedia {
            folder: FolderSource::new(folder),
            devices: self.devices.clone(),
            udid: udid.to_owned(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Simulated>> {
        self.devices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn find<'a>(devices: &'a mut [Simulated], udid: &str) -> Option<&'a mut Simulated> {
    devices.iter_mut().find(|d| d.device.udid == udid)
}

#[async_trait]
impl DeviceBus for SimulatedBus {
    async fn watch(&self, events: mpsc::Sender<BusEvent>) {
        let (mut updates, present) = {
            let devices = self.lock();
            let present: Vec<String> = devices
                .iter()
                .filter(|d| d.attached)
                .map(|d| d.device.udid.clone())
                .collect();
            (self.events.subscribe(), present)
        };
        let _ = events.send(BusEvent::Online).await;
        for udid in present {
            let link = Link::Usb;
            let _ = events.send(BusEvent::Attached { udid, link }).await;
        }
        while let Ok(event) = updates.recv().await {
            if events.send(event).await.is_err() {
                return;
            }
        }
    }

    async fn probe(&self, udid: &str) -> Result<Report, DeviceError> {
        // Read first and answer late, the way a slow device returns stale values.
        let (report, delay) = self.attached(udid, |d| {
            // Real devices reveal these two only in answer to a trust request.
            let trust = match d.device.trust {
                Trust::Pending | Trust::Denied => Trust::Untrusted,
                other => other,
            };
            let facts = (trust == Trust::Trusted).then(|| d.device.facts.clone());
            (Report { trust, facts }, d.device.delay_ms)
        })?;
        tokio::time::sleep(Duration::from_millis(delay)).await;
        Ok(report)
    }

    async fn request_trust(&self, udid: &str) -> Result<Trust, DeviceError> {
        self.attached(udid, |d| {
            let answers = &d.device.answers;
            let answer = answers
                .get(d.asked)
                .or(answers.last())
                .copied()
                .unwrap_or(d.device.trust);
            d.asked += 1;
            if answer == Trust::Trusted {
                d.device.trust = Trust::Trusted;
            }
            answer
        })
    }

    async fn forget(&self, udid: &str) -> Result<(), DeviceError> {
        // Like the real pairing store, this works for absent devices too.
        if let Some(entry) = find(&mut self.lock(), udid) {
            entry.device.trust = Trust::Untrusted;
            entry.asked = 0;
        }
        Ok(())
    }

    async fn open_media(&self, udid: &str) -> Result<Box<dyn Source>, SourceError> {
        let folder = self.folder(udid, |device| device.media.clone())?;
        Ok(Box::new(self.media(udid, folder)))
    }

    async fn apps(&self, udid: &str) -> Result<Vec<SharingApp>, SourceError> {
        let Ok(folder) = self.folder(udid, |device| device.apps.clone()) else {
            return self
                .folder(udid, |_| Some(PathBuf::new()))
                .map(|_| Vec::new());
        };
        let mut names = FolderSource::new(folder).list("")?;
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| SharingApp {
                id: name.clone(),
                name,
            })
            .collect())
    }

    async fn open_app(&self, udid: &str, app: &str) -> Result<Box<dyn Folder>, SourceError> {
        let folder = self.folder(udid, |device| device.apps.clone())?.join(app);
        Ok(Box::new(SimulatedApp {
            computer: Computer::default(),
            media: self.media(udid, folder),
        }))
    }

    async fn installed_apps(&self, udid: &str) -> Result<Vec<InstalledApp>, SourceError> {
        let folder = self.folder(udid, |device| device.inspect.clone())?;
        let list = std::fs::read(folder.join("apps.json")).unwrap_or_else(|_| b"[]".to_vec());
        serde_json::from_slice(&list).map_err(|e| SourceError::Failed(e.to_string()))
    }

    async fn developer_mode(&self, udid: &str) -> Result<Option<bool>, SourceError> {
        let folder = self.folder(udid, |device| device.inspect.clone())?;
        Ok(Some(folder.join("developer").exists()))
    }

    async fn open_crash_reports(&self, udid: &str) -> Result<Box<dyn Source>, SourceError> {
        let folder = self.folder(udid, |device| device.inspect.clone())?;
        Ok(Box::new(self.media(udid, folder.join("crashes"))))
    }

    async fn read_log(
        &self,
        udid: &str,
        _time: Duration,
        sink: &mut (dyn FnMut(String) -> ControlFlow<()> + Send),
    ) -> Result<(), SourceError> {
        let folder = self.folder(udid, |device| device.inspect.clone())?;
        for line in std::fs::read_to_string(folder.join("log.txt"))
            .unwrap_or_default()
            .lines()
        {
            if sink(format!("{line}\n\0")).is_break() {
                break;
            }
        }
        Ok(())
    }

    async fn screenshot(&self, udid: &str) -> Result<Option<Vec<u8>>, SourceError> {
        let folder = self.folder(udid, |device| device.inspect.clone())?;
        Ok(std::fs::read(folder.join("screen.png")).ok())
    }

    async fn encrypts_backups(&self, udid: &str) -> Result<bool, SourceError> {
        let folder = self.folder(udid, |device| device.backup.clone())?;
        let list = std::fs::read_to_string(folder.join("Manifest.plist")).unwrap_or_default();
        Ok(list.contains("<true/>"))
    }

    async fn protect_backups(
        &self,
        udid: &str,
        password: &str,
        on: bool,
        _scratch: &Path,
    ) -> Result<(), BackupError> {
        let folder = self
            .folder(udid, |device| device.backup.clone())
            .map_err(|_| BackupError::Gone)?;
        // The password of a simulated device is always this one.
        if !on && password != "secret" {
            return Err(BackupError::Refused("the password may be wrong".into()));
        }
        let list =
            format!("<plist version=\"1.0\"><dict><key>IsEncrypted</key><{on}/></dict></plist>");
        Ok(std::fs::write(folder.join("Manifest.plist"), list)?)
    }

    /// Puts what it gets into a folder next to the one with its backup.
    async fn restore(
        &self,
        udid: &str,
        from: &Path,
        source: &str,
        password: Option<&str>,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        _stop: &AtomicBool,
    ) -> Result<(), BackupError> {
        let gone = |_| BackupError::Gone;
        let folder = self
            .folder(udid, |device| device.backup.clone())
            .map_err(gone)?;
        let media = self.media(udid, folder.clone());
        let home = from.join(source);
        let list = std::fs::read(home.join("Manifest.plist"))?;
        let list = String::from_utf8_lossy(&list);
        if list.contains("<true/>") && password != Some("secret") {
            return Err(BackupError::Refused("the password is wrong".into()));
        }
        let to = folder.with_extension("restored");
        std::fs::create_dir_all(&to)?;
        let (mut bytes, mut waiting) = (0, vec![home]);
        while let Some(inside) = waiting.pop() {
            for entry in std::fs::read_dir(inside)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    waiting.push(entry.path());
                    continue;
                }
                let delay = media.check().map_err(gone)?;
                tokio::time::sleep(Duration::from_millis(delay)).await;
                bytes += std::fs::copy(entry.path(), to.join(entry.file_name()))?;
                progress(bytes, None);
            }
        }
        media.check().map(|_| ()).map_err(gone)
    }

    /// Sends what differs from the files that are there, and then says that it is finished.
    async fn back_up(
        &self,
        udid: &str,
        into: &Path,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError> {
        let refused = |_| BackupError::Refused("it makes no backups".into());
        let folder = self
            .folder(udid, |device| device.backup.clone())
            .map_err(refused)?;
        let media = self.media(udid, folder.clone());
        let home = into.join(udid);
        let mut waiting = vec![PathBuf::new()];
        let mut files = Vec::new();
        while let Some(inside) = waiting.pop() {
            std::fs::create_dir_all(home.join(&inside))?;
            for entry in std::fs::read_dir(folder.join(&inside))? {
                let entry = entry?;
                let path = inside.join(entry.file_name());
                if entry.file_type()?.is_dir() {
                    waiting.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files.sort();
        let (count, mut bytes) = (files.len(), 0);
        for (number, path) in files.into_iter().enumerate() {
            let delay = media.check().map_err(|_| BackupError::Gone)?;
            if stop.load(Ordering::Relaxed) {
                return Err(BackupError::Stopped);
            }
            let content = std::fs::read(folder.join(&path))?;
            let to = home.join(&path);
            if std::fs::read(&to).ok().as_ref() != Some(&content) {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                media.check().map_err(|_| BackupError::Gone)?;
                let _ = std::fs::remove_file(&to);
                std::fs::write(to, &content)?;
                bytes += content.len() as u64;
            }
            #[expect(clippy::cast_precision_loss, reason = "only a share for the screen")]
            let share = (number + 1) as f64 / count as f64;
            progress(bytes, Some(share));
        }
        let status = format!(
            "<plist version=\"1.0\"><dict><key>SnapshotState</key><string>finished</string>\
             <key>UUID</key><string>{}</string></dict></plist>",
            uuid::Uuid::new_v4()
        );
        let to = home.join("Status.plist");
        let _ = std::fs::remove_file(&to);
        Ok(std::fs::write(to, status)?)
    }
}

/// Stops answering in the middle of a file once its device is detached.
struct SimulatedMedia {
    folder: FolderSource,
    devices: Arc<Mutex<Vec<Simulated>>>,
    udid: String,
}

impl SimulatedMedia {
    fn check(&self) -> Result<u64, SourceError> {
        let mut devices = self
            .devices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        find(&mut devices, &self.udid)
            .filter(|d| d.attached)
            .map(|d| d.device.chunk_delay_ms)
            .ok_or(SourceError::Gone)
    }
}

impl Source for SimulatedMedia {
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
        self.check()?;
        self.folder.list(folder)
    }

    fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
        self.check()?;
        self.folder.stat(path)
    }

    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError> {
        let delay = self.check()?;
        let mut cut = None;
        let mut folder = FolderSource::new(self.folder.root());
        folder.read(path, offset, &mut |chunk| {
            std::thread::sleep(Duration::from_millis(delay));
            if let Err(error) = self.check() {
                cut = Some(error);
                return ControlFlow::Break(());
            }
            sink(chunk)
        })?;
        cut.map_or(Ok(()), Err)
    }
}

struct SimulatedApp {
    computer: Computer,
    media: SimulatedMedia,
}

impl SimulatedApp {
    fn real(&self, path: &str) -> Result<String, SourceError> {
        let delay = self.media.check()?;
        std::thread::sleep(Duration::from_millis(delay));
        let path = self.media.folder.root().join(path);
        Ok(path.to_string_lossy().trim_start_matches('/').to_owned())
    }
}

impl Source for SimulatedApp {
    fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
        self.media.list(folder)
    }

    fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
        self.media.stat(path)
    }

    fn read(
        &mut self,
        path: &str,
        offset: u64,
        sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
    ) -> Result<(), SourceError> {
        self.media.read(path, offset, sink)
    }
}

impl Folder for SimulatedApp {
    fn make_folder(&mut self, path: &str) -> Result<(), SourceError> {
        self.computer.make_folder(&self.real(path)?)
    }

    fn create(&mut self, path: &str) -> Result<(), SourceError> {
        self.computer.create(&self.real(path)?)
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), SourceError> {
        self.real("")?;
        self.computer.append(bytes)
    }

    fn finish(&mut self, modified_ns: i64) -> Result<(), SourceError> {
        self.computer.finish(modified_ns)
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), SourceError> {
        self.computer.rename(&self.real(from)?, &self.real(to)?)
    }

    fn remove(&mut self, path: &str) -> Result<(), SourceError> {
        let real = PathBuf::from(format!("/{}", self.real(path)?));
        let removed = if real.is_dir() {
            std::fs::remove_dir_all(real)
        } else {
            std::fs::remove_file(real)
        };
        removed.map_err(|error| SourceError::Failed(error.to_string()))
    }
}
