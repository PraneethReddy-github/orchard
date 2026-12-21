//! Versioned JSON lines spoken over the per-user socket.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::catalog::{Asset, Filter, Outline, Piece};
use crate::copy::OnConflict;
use crate::device::{Facts, Link, Trust};
use crate::store::{
    ArchiveRecord, Failed, JobSummary, Library, RememberedDevice, Selection, Settings,
};

pub const PROTOCOL: u32 = 1;
/// Longest accepted line. Bulk data never travels over this socket.
pub const MAX_LINE: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// Must be the first request on a connection.
    Hello {
        protocol: u32,
    },
    Health,
    Snapshot,
    /// Streams an event after every state change until the connection closes.
    Subscribe,
    Refresh,
    RequestTrust {
        udid: String,
    },
    Forget {
        udid: String,
    },
    Settings,
    SaveSettings {
        settings: Settings,
    },
    /// Looks for common reasons why devices or imports do not work.
    Diagnose,
    /// Reads the device's media list again.
    Scan {
        udid: String,
    },
    /// Uses an existing folder as an archive for imported originals.
    AddArchive {
        path: String,
    },
    StartImport {
        udid: String,
        archive: String,
        selection: Selection,
        on_conflict: OnConflict,
    },
    /// Imports everything new into the latest archive whenever the device connects.
    ImportOnConnect {
        udid: String,
        on: bool,
    },
    PauseImport {
        job: i64,
    },
    ResumeImport {
        job: i64,
    },
    CancelImport {
        job: i64,
    },
    RetryFailed {
        job: i64,
    },
    Failures {
        job: i64,
    },
    /// The outline of everything that matches.
    Browse {
        filter: Filter,
    },
    /// Part of a view. At most 500 items are returned.
    Assets {
        filter: Filter,
        offset: usize,
        limit: usize,
    },
    Pieces {
        udid: String,
        key: String,
    },
    /// Makes a picture for the screen and answers where it is.
    Picture {
        udid: String,
        key: String,
        size: PictureSize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PictureSize {
    Small,
    Large,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Call {
    pub id: u64,
    #[serde(flatten)]
    pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Reply {
    Hello {
        protocol: u32,
        version: String,
    },
    Health(Health),
    Snapshot(Snapshot),
    Settings(Settings),
    Trust(Trust),
    Archive(ArchiveRecord),
    Import(Started),
    Failures(Vec<Failed>),
    Diagnosis(Vec<Check>),
    Outline(Outline),
    Assets {
        revision: u64,
        assets: Vec<Asset>,
    },
    Pieces(Vec<Piece>),
    /// A JPEG file in the private cache.
    Picture {
        path: String,
    },
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    IncompatibleProtocol,
    UnknownDevice,
    UnknownImport,
    UnknownArchive,
    NotScanned,
    NoPicture,
    ArchiveUnavailable,
    DeviceGone,
    DeviceTimeout,
    BusUnavailable,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[error("{message}")]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Finding {
    DeviceService,
    Cable,
    Speed,
    OtherPrograms,
    DeadMounts,
    ImportFolder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Check {
    pub finding: Finding,
    /// Absent if it could not be found out.
    pub ok: Option<bool>,
    pub detail: Option<String>,
}

/// One line from the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerLine {
    Ok { id: u64, reply: Reply },
    Error { id: u64, error: Failure },
    Event { snapshot: Snapshot },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Bus {
    Starting,
    Online,
    Offline { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ConnectedDevice {
    pub udid: String,
    pub masked_id: String,
    pub link: Link,
    pub trust: Trust,
    pub facts: Option<Facts>,
}

/// Complete device state. Sent whole so a client that reconnects cannot drift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Snapshot {
    pub revision: u64,
    /// True when the service was started with simulated devices.
    pub simulated: bool,
    pub bus: Bus,
    pub connected: Vec<ConnectedDevice>,
    pub remembered: Vec<RememberedDevice>,
    pub imports: Imports,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Started {
    Queued {
        job: i64,
    },
    /// The archive has everything the last scan found.
    NothingNew,
    /// Unfinished imports already cover all of it.
    AlreadyQueued,
    /// Nothing new was found, but the device could not be read completely.
    ScanIncomplete,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Imports {
    pub archives: Vec<ArchiveRecord>,
    /// Whether the folder that is used now can be read.
    pub reachable: bool,
    /// The most recent imports, newest first.
    pub jobs: Vec<JobSummary>,
    /// Keyed by device identifier.
    pub media: BTreeMap<String, DeviceMedia>,
    pub active: Vec<Active>,
    /// Changes whenever browsing would show something else.
    pub catalog: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct DeviceMedia {
    /// Files found so far while a scan runs.
    pub scanning: Option<u64>,
    /// Why the device's files could not be listed the last time.
    pub problem: Option<String>,
    pub library: Option<Library>,
}

/// The file an import copies right now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Active {
    pub job: i64,
    pub path: String,
    pub size: u64,
    pub copied: u64,
    pub bytes_per_second: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Health {
    pub version: String,
    pub uptime_seconds: u64,
    pub simulated: bool,
    pub bus: Bus,
    pub connected: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_stable() {
        let call = Call {
            id: 7,
            request: Request::RequestTrust { udid: "u".into() },
        };
        let text = r#"{"id":7,"method":"request_trust","params":{"udid":"u"}}"#;
        assert_eq!(serde_json::to_string(&call).unwrap(), text);
        assert_eq!(serde_json::from_str::<Call>(text).unwrap(), call);
        assert_eq!(
            serde_json::from_str::<Call>(r#"{"id":1,"method":"health"}"#)
                .unwrap()
                .request,
            Request::Health
        );
    }
}
