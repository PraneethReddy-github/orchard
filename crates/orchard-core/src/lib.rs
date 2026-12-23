//! Domain types, storage and the local protocol shared by every Orchard process.

pub mod archive;
pub mod backup;
pub mod catalog;
pub mod claim;
pub mod clips;
pub mod contents;
pub mod convert;
pub mod copy;
pub mod device;
mod exif;
pub mod explore;
pub mod extend;
pub mod extract;
pub mod inspect;
pub mod media;
pub mod organize;
pub mod output;
pub mod paths;
pub mod personal;
pub mod photos;
pub mod preview;
pub mod product;
pub mod protocol;
pub mod replica;
pub mod restore;
pub mod rules;
pub mod scan;
pub mod source;
pub mod store;
pub mod usage;
pub mod verify;

/// Some tests fill the only small file system there is, so its users take turns.
#[cfg(test)]
pub(crate) fn small_drive_turn() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}
