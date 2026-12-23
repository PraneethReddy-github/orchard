//! Locks the screen a while after one chosen device was unplugged. Nothing here ever unlocks it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use orchard_core::device::Link;
use orchard_core::protocol::{Bus, Locking, Snapshot};

use crate::hub::{Hub, now};
use crate::screen;

/// Only a cable counts. A phone that is silent on the network can be anywhere.
fn is_plugged(snapshot: &Snapshot, udid: &str) -> bool {
    let mut connected = snapshot.connected.iter();
    connected.any(|device| device.udid == udid && device.link == Link::Usb)
}

/// Runs until the service ends.
pub async fn run(hub: Arc<Hub>) {
    let mut snapshots = hub.subscribe();
    let mut settings = hub.settings_changes();
    // The device that was plugged in since it was chosen.
    let mut present: Option<String> = None;
    // This does not go on while the computer sleeps, and a phone that is still there is found
    // again when it wakes up.
    let mut due: Option<Instant> = None;
    let mut chosen: Option<String> = None;
    loop {
        let wanted = settings.borrow_and_update().desktop.clone();
        let snapshot = snapshots.borrow_and_update().clone();
        if chosen != wanted.lock_with {
            chosen.clone_from(&wanted.lock_with);
            due = None;
        }
        match &wanted.lock_with {
            None => {
                present = None;
                due = None;
            }
            Some(udid) if is_plugged(&snapshot, udid) => {
                present = Some(udid.clone());
                due = None;
            }
            Some(udid) => {
                let has_left = present.take().as_ref() == Some(udid);
                // Without the program that sees devices, a missing one says nothing.
                if has_left && snapshot.bus == Bus::Online {
                    let grace = Duration::from_secs(wanted.lock_after.clamp(5, 600).into());
                    let known = snapshot.remembered.iter().find(|d| d.udid == *udid);
                    let device = known.map_or_else(String::new, |d| d.name.clone());
                    let at = now() + i64::try_from(grace.as_millis()).unwrap_or(i64::MAX);
                    hub.change_handoff(|handoff| {
                        handoff.lock_problem = None;
                        handoff.locking = Some(Locking { device, at });
                    });
                    due = Some(Instant::now() + grace);
                } else if due.is_some() && snapshot.handoff.locking.is_none() {
                    // Somebody said no.
                    due = None;
                }
            }
        }
        if due.is_none() && snapshot.handoff.locking.is_some() {
            hub.change_handoff(|handoff| handoff.locking = None);
        }
        let is_due = async {
            match due {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = snapshots.changed() => if changed.is_err() {
                return;
            },
            changed = settings.changed() => if changed.is_err() {
                return;
            },
            () = is_due => {
                due = None;
                // Unless somebody said no just now.
                if hub.change_handoff(|handoff| handoff.locking.take()).is_none() {
                    continue;
                }
                let is_done = screen::is_locked().await == Some(true) || screen::lock_screen().await;
                if !is_done {
                    tracing::warn!("the screen could not be locked");
                    let problem = "This desktop did not lock the screen. Lock it by hand.";
                    hub.change_handoff(|handoff| handoff.lock_problem = Some(problem.into()));
                }
            }
        }
    }
}
