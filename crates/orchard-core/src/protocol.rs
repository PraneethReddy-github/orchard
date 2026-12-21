//! Versioned JSON lines spoken over the per-user socket.

use serde::{Deserialize, Serialize};

use crate::device::{Facts, Link, Trust};
use crate::store::{RememberedDevice, Settings};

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
    Hello { protocol: u32, version: String },
    Health(Health),
    Snapshot(Snapshot),
    Settings(Settings),
    Trust(Trust),
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    IncompatibleProtocol,
    UnknownDevice,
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
