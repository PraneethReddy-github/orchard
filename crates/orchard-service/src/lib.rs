//! The per-user service, plus the client the CLI and desktop app share.

pub mod client;
pub mod hub;
pub mod server;
#[cfg(feature = "simulation")]
pub mod simulation;
