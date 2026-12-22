//! Measures the drives of archives from time to time and explains what uses the space.

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orchard_core::archive::Archive;
use orchard_core::protocol::{DriveSpace, Failure, PlaceUsage, UsageReport};
use orchard_core::store::{ArchiveRecord, Store, StoreError};
use orchard_core::usage::{Space, Usage};
use tokio::sync::Notify;

use crate::hub::{Hub, lock, now, storage};

const PAUSE: Duration = Duration::from_secs(600);
/// A network drive that takes longer is looked at again in the next round.
const PATIENCE: Duration = Duration::from_secs(10);
/// Days of history that are sent, besides the first one.
const RECENT: usize = 30;

/// What is known about the drive of an archive.
#[derive(Default)]
struct Asked {
    /// An answer that is still to come.
    answer: Option<Receiver<Option<DriveSpace>>>,
    last: Option<DriveSpace>,
}

type Waiting = HashMap<String, Asked>;

pub struct Drives {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    waiting: Mutex<Waiting>,
    wake: Notify,
}

impl Drives {
    pub fn new(hub: Arc<Hub>, store: Arc<Mutex<Store>>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            store,
            waiting: Mutex::default(),
            wake: Notify::new(),
        })
    }

    /// Runs until the service ends.
    pub async fn run(self: Arc<Self>) {
        loop {
            let drives = self.clone();
            let measured = tokio::task::spawn_blocking(move || drives.measure()).await;
            if let Ok(Err(error)) = measured {
                tracing::error!(%error, "could not measure the drives");
            }
            tokio::select! {
                () = tokio::time::sleep(PAUSE) => {}
                () = self.wake.notified() => {}
            }
        }
    }

    fn measure(&self) -> Result<(), StoreError> {
        let archives = lock(&self.store).archives()?;
        let drives = ask(&mut lock(&self.waiting), archives, drive, PATIENCE);
        {
            let store = lock(&self.store);
            for drive in &drives {
                store.record_space(&drive.archive, &drive.space)?;
            }
        }
        self.hub.set_drives(drives);
        Ok(())
    }

    /// Every device that is remembered and every archive, as far as it is known already.
    /// Drives are measured again soon after, which the next snapshot tells.
    pub fn report(&self) -> Result<UsageReport, Failure> {
        self.wake.notify_one();
        let (devices, archives) = {
            let store = lock(&self.store);
            let devices = store.remembered().map_err(storage)?;
            (devices, store.archives().map_err(storage)?)
        };
        let mut report = UsageReport::default();
        for device in devices {
            let id = device.udid;
            let (files, history, scan) = {
                let store = lock(&self.store);
                let files = store.device_files(&id).map_err(storage)?;
                let history = store.space_history(&id).map_err(storage)?;
                (files, history, store.last_scan(&id).map_err(storage)?)
            };
            // The store is free here, because others wait for it.
            report.devices.push(PlaceUsage {
                usage: Usage::new(files, now()),
                history: shortened(history),
                scan,
                id,
                name: device.name,
            });
        }
        for archive in archives {
            let (files, history) = {
                let store = lock(&self.store);
                let files = store.archive_files(&archive.id).map_err(storage)?;
                (files, store.space_history(&archive.id).map_err(storage)?)
            };
            report.archives.push(PlaceUsage {
                usage: Usage::new(files, now()),
                history: shortened(history),
                scan: None,
                id: archive.id,
                name: archive.path,
            });
        }
        Ok(report)
    }
}

fn shortened(mut history: Vec<Space>) -> Vec<Space> {
    if history.len() > RECENT + 1 {
        history.drain(1..history.len() - RECENT);
    }
    history
}

/// Asks every drive at the same time. One that hangs keeps its one thread, and neither the
/// others nor the end of the service wait for it. Until it answers, it counts as it was
/// known last. Drives that are away are left out.
fn ask(
    waiting: &mut Waiting,
    archives: Vec<ArchiveRecord>,
    measure: fn(&ArchiveRecord) -> Option<DriveSpace>,
    patience: Duration,
) -> Vec<DriveSpace> {
    waiting.retain(|id, _| archives.iter().any(|a| a.id == *id));
    let ids: Vec<String> = archives.iter().map(|a| a.id.clone()).collect();
    for archive in archives {
        let asked = waiting.entry(archive.id.clone()).or_default();
        if asked.answer.is_none() {
            let (tell, answer) = channel();
            std::thread::spawn(move || tell.send(measure(&archive)));
            asked.answer = Some(answer);
        }
    }
    let until = Instant::now() + patience;
    let mut found = Vec::new();
    for id in ids {
        let Some(asked) = waiting.get_mut(&id) else {
            continue;
        };
        if let Some(answer) = &asked.answer {
            match answer.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Err(RecvTimeoutError::Timeout) => {}
                answered => {
                    *asked = Asked {
                        answer: None,
                        last: answered.ok().flatten(),
                    }
                }
            }
        }
        found.extend(asked.last.clone());
    }
    found
}

fn drive(archive: &ArchiveRecord) -> Option<DriveSpace> {
    // The folder can exist without its drive, so the marker inside decides.
    let opened = Archive::read_only(Path::new(&archive.path)).ok()?;
    if opened.id() != archive.id {
        return None;
    }
    let (total, free) = opened.space().ok()?;
    Some(DriveSpace {
        archive: archive.id.clone(),
        path: archive.path.clone(),
        space: Space {
            at: now(),
            total,
            free,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_that_hangs_holds_up_nobody_and_is_not_asked_twice() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static ASKED: AtomicU32 = AtomicU32::new(0);
        fn measure(archive: &ArchiveRecord) -> Option<DriveSpace> {
            if archive.id == "slow" {
                ASKED.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_secs(3600));
            }
            Some(DriveSpace {
                archive: archive.id.clone(),
                path: String::new(),
                space: Space {
                    at: 0,
                    total: 1,
                    free: 1,
                },
            })
        }
        let mut waiting = Waiting::new();
        for _ in 0..2 {
            let archives = ["slow", "good"].map(|id| ArchiveRecord {
                id: id.into(),
                path: String::new(),
            });
            let found = ask(
                &mut waiting,
                archives.into(),
                measure,
                Duration::from_millis(300),
            );
            let found: Vec<_> = found.iter().map(|d| d.archive.as_str()).collect();
            assert!(!found.contains(&"slow"));
        }
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);

        // A slow answer does not make a drive that was there disappear.
        let slow = || ArchiveRecord {
            id: "slow".into(),
            path: String::new(),
        };
        let known = Asked {
            answer: None,
            last: measure(&ArchiveRecord {
                id: "known".into(),
                path: String::new(),
            }),
        };
        let mut waiting = Waiting::from([("slow".to_owned(), known)]);
        let patience = Duration::from_millis(50);
        assert_eq!(ask(&mut waiting, vec![slow()], measure, patience).len(), 1);
        // One that answers that it is away does.
        waiting.clear();
        waiting.insert("slow".into(), Asked::default());
        assert!(ask(&mut waiting, vec![slow()], |_| None, PATIENCE).is_empty());
    }

    #[test]
    fn a_long_history_keeps_its_first_day() {
        let day = |at| Space {
            at,
            total: 1,
            free: 1,
        };
        let short = shortened((0..100).map(day).collect());
        assert_eq!((short.len(), short[0].at, short[1].at), (31, 0, 70));
        assert_eq!(shortened((0..31).map(day).collect()).len(), 31);
    }
}
