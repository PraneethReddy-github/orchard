//! An HTTPS interface for the iOS Shortcuts app. It reaches the rest of the program only through [`Backend`].
#![forbid(unsafe_code)]

mod api;
mod backend;
mod clipboard;
mod config;
mod error;
mod files;
mod gateway;
mod handoff;
mod input;
mod limiter;
mod names;
mod pair;
mod pairing;
mod replay;
mod serve;
mod stall;
mod tls;

pub use axum::body::Bytes;
pub use backend::{
    Action, Backend, BackendError, Clip, Device, Download, ImageFormat, NoteKind, OfferFile,
    OfferState, OutNote, OutboxItem, Scope, Sink, TokenHash, Upload,
};
pub use clipboard::is_link;
pub use config::{Config, Limits};
pub use error::Error;
pub use gateway::{Gateway, Running};
pub use pairing::Pairing;
