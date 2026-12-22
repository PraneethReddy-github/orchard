//! Devices as Orchard understands them, independent of how they are reached.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::backup::BackupError;
use crate::inspect::InstalledApp;
use crate::source::{Folder, Source, SourceError};

/// A reading that may legitimately be absent. Never collapse this to zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum Reading<T> {
    Known(T),
    /// The device answered and does not offer this value.
    Unsupported,
    /// The value could not be read this time.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Link {
    Usb,
    Network,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Attached, not asked yet.
    Checking,
    /// This computer has no valid pairing with the device.
    Untrusted,
    /// The Trust prompt is on the device's screen.
    Pending,
    Denied,
    /// The device must be unlocked with its passcode.
    Locked,
    Trusted,
    /// The device stopped answering or answered with an unexpected error.
    Unreachable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Battery {
    pub percent: Reading<u8>,
    pub charging: Reading<bool>,
    pub health_percent: Reading<u8>,
    pub cycles: Reading<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Facts {
    pub name: String,
    pub product_type: String,
    pub os_version: String,
    pub serial: Reading<String>,
    pub battery: Battery,
    pub capacity_bytes: Reading<u64>,
    pub free_bytes: Reading<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Report {
    pub trust: Trust,
    /// Present only when the device is trusted and answered.
    pub facts: Option<Facts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusEvent {
    /// The bus is reachable; every device present is announced after this.
    Online,
    /// The bus cannot be reached, so nothing is known about attached devices.
    Offline(String),
    Attached {
        udid: String,
        link: Link,
    },
    Detached {
        udid: String,
        link: Link,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("the device is no longer connected")]
    Gone,
    #[error("the USB device service is unavailable: {0}")]
    Bus(String),
    #[error("the device answered unexpectedly: {0}")]
    Protocol(String),
    #[error("the device did not answer in time")]
    Timeout,
}

/// A way of discovering devices and talking to them.
#[async_trait]
pub trait DeviceBus: Send + Sync {
    /// Streams events until the receiver is dropped, reconnecting as needed.
    async fn watch(&self, events: mpsc::Sender<BusEvent>);
    async fn probe(&self, udid: &str) -> Result<Report, DeviceError>;
    /// Asks once for trust. `Trust::Pending` means the person must answer on the device.
    async fn request_trust(&self, udid: &str) -> Result<Trust, DeviceError>;
    /// Removes this computer's pairing with the device.
    async fn forget(&self, udid: &str) -> Result<(), DeviceError>;
    /// Opens the device's media for reading. The source blocks, so use it on a blocking thread.
    async fn open_media(&self, udid: &str) -> Result<Box<dyn Source>, SourceError>;
    /// Apps that share their documents, by name.
    async fn apps(&self, udid: &str) -> Result<Vec<SharingApp>, SourceError>;
    /// Opens the documents of one of them. Blocks like `open_media`.
    async fn open_app(&self, udid: &str, app: &str) -> Result<Box<dyn Folder>, SourceError>;
    async fn installed_apps(&self, udid: &str) -> Result<Vec<InstalledApp>, SourceError>;
    /// Whether the device lets itself be used for development. `None` if it knows no such mode.
    async fn developer_mode(&self, udid: &str) -> Result<Option<bool>, SourceError>;
    /// Opens the folder with crash reports for reading. Blocks like `open_media`.
    async fn open_crash_reports(&self, udid: &str) -> Result<Box<dyn Source>, SourceError>;
    /// Hands on what the device writes into its log for some time, or until the sink stops it.
    async fn read_log(
        &self,
        udid: &str,
        time: Duration,
        sink: &mut (dyn FnMut(String) -> ControlFlow<()> + Send),
    ) -> Result<(), SourceError>;
    /// What is on the screen. `None` if the device does not offer that.
    async fn screenshot(&self, udid: &str) -> Result<Option<Vec<u8>>, SourceError>;
    /// Whether the device encrypts its backups. It keeps the password itself.
    async fn encrypts_backups(&self, udid: &str) -> Result<bool, SourceError>;
    /// Turns the encryption of all backups of the device on or off with a password. `scratch`
    /// is an empty folder.
    async fn protect_backups(
        &self,
        udid: &str,
        password: &str,
        on: bool,
        scratch: &Path,
    ) -> Result<(), BackupError>;
    /// Lets the device write a backup into a folder, which can hold an earlier one. Existing
    /// files are replaced and never written into. Blocks while it writes, so run it on a
    /// blocking thread. `progress` gets the bytes so far and the share that is done.
    async fn back_up(
        &self,
        udid: &str,
        into: &Path,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError>;
    /// Replaces what is on the device by a backup. `from` holds the folder `source`, which the
    /// device may change. Blocks like `back_up`.
    async fn restore(
        &self,
        udid: &str,
        from: &Path,
        source: &str,
        password: Option<&str>,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct SharingApp {
    pub id: String,
    pub name: String,
}

/// Hides all but the last four characters of an identifier.
pub fn mask(identifier: &str) -> String {
    let count = identifier.chars().count();
    if count <= 4 {
        return "••••".into();
    }
    let tail: String = identifier.chars().skip(count - 4).collect();
    format!("••••{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_never_reveals_short_identifiers() {
        assert_eq!(mask("abcd"), "••••");
        assert_eq!(mask("00008110-000A1111"), "••••1111");
    }

    #[test]
    fn unsupported_is_distinct_from_zero_on_the_wire() {
        assert_eq!(
            serde_json::to_string(&Reading::Known(0u32)).unwrap(),
            r#"{"state":"known","value":0}"#
        );
        assert_eq!(
            serde_json::to_string(&Reading::<u32>::Unsupported).unwrap(),
            r#"{"state":"unsupported"}"#
        );
    }
}
