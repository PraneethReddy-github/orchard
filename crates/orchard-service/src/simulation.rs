//! Deterministic devices for tests and explicit development sessions.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use orchard_core::device::{BusEvent, DeviceBus, DeviceError, Facts, Link, Report, Trust};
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
}

struct Simulated {
    device: Device,
    asked: usize,
    attached: bool,
}

pub struct SimulatedBus {
    /// In the order they were attached.
    devices: Mutex<Vec<Simulated>>,
    events: broadcast::Sender<BusEvent>,
}

impl Default for SimulatedBus {
    fn default() -> Self {
        Self {
            devices: Mutex::default(),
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
}
