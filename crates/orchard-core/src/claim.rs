//! Keeps two computers that share a folder from changing the backups of one device at once.
//!
//! Locks of the system do not reach other computers on every network drive. So a small file says
//! who works there, and changes every few seconds. Only a file that stands still may be taken.
//! Clocks are never compared, because those of two computers can differ.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};

use crate::backup::{BackupError, unique};

const NAME: &str = ".in-use";

/// A computer, or one account on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Computer {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Pace {
    /// Between two signs of life.
    pub beat: Duration,
    /// Without one for this long, the other computer is taken to be gone. Network drives show
    /// changes up to a minute late.
    pub silence: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            beat: Duration::from_secs(20),
            silence: Duration::from_secs(150),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Mark {
    computer: Computer,
    token: String,
    beat: u64,
}

/// Held as long as it lives.
pub(crate) struct Claim {
    device: Dir,
    token: String,
    end: Option<mpsc::Sender<()>>,
    beating: Option<JoinHandle<()>>,
}

impl Claim {
    /// Waits only if the file of another computer has to prove that nobody is there any more.
    pub fn take(
        device: &Dir,
        me: &Computer,
        pace: Pace,
        stop: &AtomicBool,
    ) -> Result<Self, BackupError> {
        let mark = Mark {
            computer: me.clone(),
            token: format!("{:016x}", unique()),
            beat: 0,
        };
        while !create(device, &mark)? {
            let Some(seen) = read(device)? else { continue };
            let other = serde_json::from_slice::<Mark>(&seen).ok();
            // One of this computer is left from a crash, because only one service runs here.
            if other.as_ref().is_none_or(|other| other.computer != *me) {
                let name = other.map_or_else(|| "?".into(), |other| other.computer.name);
                outwait(device, &seen, &name, pace, stop)?;
            }
            take_away(device, &seen)?;
        }
        let (end, ended) = mpsc::channel();
        let (folder, token) = (device.try_clone()?, mark.token.clone());
        let beating = std::thread::spawn(move || {
            let mut mark = mark;
            while ended.recv_timeout(pace.beat) == Err(RecvTimeoutError::Timeout) {
                match is_held(&folder, &mark.token) {
                    Ok(true) => {
                        mark.beat += 1;
                        // A drive that does not answer now may do so the next time.
                        let _ = renew(&folder, &mark);
                    }
                    Ok(false) => return,
                    Err(_) => {}
                }
            }
        });
        Ok(Self {
            device: device.try_clone()?,
            token,
            end: Some(end),
            beating: Some(beating),
        })
    }

    /// An error if another computer took over, for example because this one slept.
    pub fn check(&self) -> Result<(), BackupError> {
        if is_held(&self.device, &self.token)? {
            Ok(())
        } else {
            Err(BackupError::TakenOver)
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        drop(self.end.take());
        if let Some(beating) = self.beating.take() {
            let _ = beating.join();
        }
        if self.check().is_ok() {
            let _ = self.device.remove_file(NAME);
        }
    }
}

fn create(device: &Dir, mark: &Mark) -> io::Result<bool> {
    let mut options = OpenOptions::new();
    match device.open_with(NAME, options.write(true).create_new(true)) {
        Ok(mut file) => {
            let written = file
                .write_all(&serde_json::to_vec(mark)?)
                .and_then(|()| file.sync_all());
            if let Err(error) = written {
                // On a full drive, half of it would only make everybody wait.
                let _ = device.remove_file(NAME);
                return Err(error);
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

fn read(device: &Dir) -> io::Result<Option<Vec<u8>>> {
    match device.read(NAME) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_held(device: &Dir, token: &str) -> io::Result<bool> {
    let mark = read(device)?.and_then(|text| serde_json::from_slice::<Mark>(&text).ok());
    Ok(mark.is_some_and(|mark| mark.token == token))
}

/// In one step, so that nobody reads half of it.
fn renew(device: &Dir, mark: &Mark) -> io::Result<()> {
    let next = format!("{NAME}-{}", mark.token);
    let mut options = OpenOptions::new();
    let mut file = device.open_with(&next, options.write(true).create(true).truncate(true))?;
    file.write_all(&serde_json::to_vec(mark)?)?;
    file.sync_all()?;
    device.rename(&next, device, NAME)
}

fn outwait(
    device: &Dir,
    seen: &[u8],
    name: &str,
    pace: Pace,
    stop: &AtomicBool,
) -> Result<(), BackupError> {
    let began = Instant::now();
    while began.elapsed() < pace.silence {
        if stop.load(Ordering::Relaxed) {
            return Err(BackupError::Stopped);
        }
        std::thread::sleep(pace.beat.min(Duration::from_millis(500)));
        match read(device)? {
            None => return Ok(()),
            Some(now) if now == seen => {}
            Some(_) => return Err(BackupError::InUse(name.into())),
        }
    }
    Ok(())
}

/// Removes the file only if it still is what was seen.
fn take_away(device: &Dir, seen: &[u8]) -> Result<(), BackupError> {
    let aside = format!("{NAME}-{:016x}", unique());
    match device.rename(NAME, device, &aside) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        done => done?,
    }
    let found = device.read(&aside)?;
    if found != seen {
        // Somebody was faster. A link does not replace what came meanwhile.
        let linked = device.hard_link(&aside, device, NAME).is_ok();
        if !linked && !device.exists(NAME) {
            // Not every drive has links.
            device.rename(&aside, device, NAME)?;
        } else {
            device.remove_file(&aside)?;
        }
        let mark = serde_json::from_slice::<Mark>(&found);
        let name = mark.map_or_else(|_| "?".into(), |mark| mark.computer.name);
        return Err(BackupError::InUse(name));
    }
    Ok(device.remove_file(&aside)?)
}

#[cfg(test)]
mod tests {
    use cap_std::ambient_authority;

    use super::*;

    static GO: AtomicBool = AtomicBool::new(false);
    const FAST: Pace = Pace {
        beat: Duration::from_millis(20),
        silence: Duration::from_millis(400),
    };

    fn computer(name: &str) -> Computer {
        Computer {
            id: name.into(),
            name: name.into(),
        }
    }

    fn folder() -> (tempfile::TempDir, Dir) {
        let dir = tempfile::tempdir().unwrap();
        let open = Dir::open_ambient_dir(dir.path(), ambient_authority()).unwrap();
        (dir, open)
    }

    #[test]
    fn only_one_computer_works_there_and_leaves_nothing_behind() {
        let (dir, open) = folder();
        let desk = Claim::take(&open, &computer("desk"), FAST, &GO).unwrap();
        let refused = Claim::take(&open, &computer("laptop"), FAST, &GO);
        assert!(matches!(refused, Err(BackupError::InUse(name)) if name == "desk"));
        desk.check().unwrap();
        drop(desk);
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        Claim::take(&open, &computer("laptop"), FAST, &GO).unwrap();
    }

    #[test]
    fn what_a_crash_left_is_taken_after_a_silence_or_at_once_by_its_own_computer() {
        let (_dir, open) = folder();
        let left = |name| Mark {
            computer: computer(name),
            token: "gone".into(),
            beat: 7,
        };
        create(&open, &left("desk")).unwrap();
        let began = Instant::now();
        drop(Claim::take(&open, &computer("desk"), FAST, &GO).unwrap());
        assert!(began.elapsed() < FAST.silence);
        create(&open, &left("desk")).unwrap();
        let began = Instant::now();
        drop(Claim::take(&open, &computer("laptop"), FAST, &GO).unwrap());
        assert!(began.elapsed() >= FAST.silence);
        // Half of a file, from a computer that lost its power.
        open.write(NAME, "{").unwrap();
        drop(Claim::take(&open, &computer("laptop"), FAST, &GO).unwrap());
    }

    #[test]
    fn a_computer_that_slept_notices_that_another_took_over() {
        let (_dir, open) = folder();
        let slow = Pace {
            beat: Duration::from_secs(60),
            ..FAST
        };
        let asleep = Claim::take(&open, &computer("laptop"), slow, &GO).unwrap();
        let desk = Claim::take(&open, &computer("desk"), FAST, &GO).unwrap();
        assert!(matches!(asleep.check(), Err(BackupError::TakenOver)));
        drop(asleep);
        desk.check().unwrap();
    }

    #[test]
    fn waiting_can_be_stopped() {
        let (_dir, open) = folder();
        let _laptop = Claim::take(&open, &computer("laptop"), FAST, &GO).unwrap();
        let stop = AtomicBool::new(true);
        let stopped = Claim::take(&open, &computer("desk"), FAST, &stop);
        assert!(matches!(stopped, Err(BackupError::Stopped)));
    }
}
