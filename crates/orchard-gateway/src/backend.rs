//! Everything the gateway may ask of the rest of the program. Nothing else is reachable.
//!
//! Every method that takes a [`Device`] must answer only for that device's own offers and items.
//!
//! Contract the gateway relies on:
//! - The [`Device`] comes from [`Backend::device`] on every request, so a change of scopes applies
//!   from the next request on. A request that already runs keeps the scopes it started with.
//! - `approve_pairing` may be dropped when the wait ends. Methods that change something
//!   (`clipboard_in`, `enroll`, `Sink::finish`) are not dropped: the gateway runs them to the end
//!   even when the phone has gone.
//! - Upload indexes and ids are only checked for their form. The backend answers `NotFound` for
//!   an index past the end of the offer and for anything else it does not know.
//! - Two uploads of one file at the same time: only one may write. The other gets `Refused`.
//!   A file that is finished stays finished ([`Upload::Finished`]).
//! - The gateway makes the names of one offer different from each other, ignoring case. They do
//!   not collide with files that are already in the folder the backend chooses, so the backend
//!   must still pick a free name there and never overwrite.
//! - The gateway cannot know which offers are still undecided. The backend must allow at most 4
//!   undecided offers per device and refuse more with `Refused`.

use std::net::IpAddr;

use async_trait::async_trait;
use axum::body::Bytes;
use sha2::{Digest, Sha256};
use tokio::io::AsyncRead;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    ClipboardSend,
    ClipboardGet,
    FilesSend,
    FilesGet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub scopes: Vec<Scope>,
}

/// SHA-256 of the token text. The token itself never leaves the gateway.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct TokenHash([u8; 32]);

impl TokenHash {
    pub(crate) fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }

    /// For loading a stored hash.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenHash(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Heic,
}

impl ImageFormat {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Heic => "image/heic",
        }
    }
}

/// Clipboard contents. Deliberately without `Debug`, so they cannot end up in a log.
pub enum Clip {
    Text(String),
    Url(String),
    Image { format: ImageFormat, data: Bytes },
}

/// The name is already safe to use as one path component.
pub struct OfferFile {
    pub name: String,
    /// Not every phone can tell.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferState {
    Accepted,
    Waiting,
    Declined,
}

pub struct OutboxItem {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub content_type: String,
}

pub struct Download {
    pub name: String,
    pub size: u64,
    pub content_type: String,
    pub body: Box<dyn AsyncRead + Send + Unpin>,
}

pub enum Upload {
    /// The file arrived earlier. The body is not read.
    Finished,
    /// Exactly `size` bytes are expected, if it is known.
    Receive {
        size: Option<u64>,
        sink: Box<dyn Sink>,
    },
}

/// Receives one file. Dropping it before `finish` discards the partial file.
#[async_trait]
pub trait Sink: Send {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BackendError>;
    async fn finish(self: Box<Self>) -> Result<(), BackendError>;
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("not found")]
    NotFound,
    /// The text goes to the phone as it is, so it must be written for people.
    #[error("{0}")]
    Refused(&'static str),
    #[error("failed")]
    Failed,
}

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    fn computer_name(&self) -> String;

    /// `None` for unknown and revoked devices alike.
    async fn device(&self, token: &TokenHash) -> Option<Device>;

    /// Completes when the device is revoked, at once if it already is.
    async fn revoked(&self, device: &str);

    /// Asks the person at the desktop. `Some` carries the scopes they granted, `None` means declined.
    /// `from` is the address of the phone, for the dialog. Nothing may be stored here.
    async fn approve_pairing(
        &self,
        name: &str,
        from: IpAddr,
    ) -> Result<Option<Vec<Scope>>, BackendError>;

    /// Stores the device after an approval. Only the hash of the token is known.
    ///
    /// If the phone goes away after this call, the device exists but nobody holds its token. The
    /// gateway cannot see that, so the desktop shows such a device as "last used never" and the
    /// person can remove it.
    async fn enroll(
        &self,
        name: &str,
        token: &TokenHash,
        scopes: &[Scope],
    ) -> Result<Device, BackendError>;

    async fn clipboard_in(&self, device: &Device, clip: Clip) -> Result<(), BackendError>;

    /// What the desktop shares with this device right now.
    async fn clipboard_out(&self, device: &Device) -> Result<Option<Clip>, BackendError>;

    async fn offer(
        &self,
        device: &Device,
        files: Vec<OfferFile>,
    ) -> Result<(String, OfferState), BackendError>;

    async fn offer_state(&self, device: &Device, offer: &str) -> Result<OfferState, BackendError>;

    /// `size` is what this request announces. The first file has index 0.
    ///
    /// Refuses with `Refused` while the offer is not accepted. `NotFound` for an index past the end.
    async fn upload(
        &self,
        device: &Device,
        offer: &str,
        index: usize,
        size: Option<u64>,
    ) -> Result<Upload, BackendError>;

    async fn outbox(&self, device: &Device) -> Result<Vec<OutboxItem>, BackendError>;

    async fn download(&self, device: &Device, item: &str) -> Result<Download, BackendError>;

    async fn saved(&self, device: &Device, item: &str) -> Result<(), BackendError>;

    async fn decline(&self, device: &Device, item: &str) -> Result<(), BackendError>;
}
