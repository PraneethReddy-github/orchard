//! The per-user service, plus the client the CLI and desktop app share.

mod addons;
mod api;
pub mod applock;
pub mod away;
pub mod backups;
pub mod client;
pub mod controls;
pub mod desktop;
pub mod diagnose;
pub mod exchange;
pub mod explorer;
pub mod exporter;
pub mod extend;
pub mod gallery;
mod hooks;
pub mod hub;
pub mod importer;
pub mod inspector;
pub mod keeper;
pub mod menus;
pub mod mirror;
pub mod notes;
mod pack;
pub mod pasteboard;
pub mod rules;
mod screen;
pub mod server;
#[cfg(feature = "simulation")]
pub mod simulation;
pub mod space;
pub mod units;
pub mod update;
pub mod wireless;
