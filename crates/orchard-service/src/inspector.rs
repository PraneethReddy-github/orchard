//! Tools to look into a device when something is wrong. Everything here only reads.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_core::device::{DeviceBus, Facts, Trust, mask};
use orchard_core::inspect::{
    CrashReport, Inspected, InstalledApp, LeftOut, crash_reports, new_folder, read_report,
    sanitize, save, spellings,
};
use orchard_core::output::OutputError;
use orchard_core::product;
use orchard_core::protocol::{ErrorCode, Failure, LogPage};
use orchard_core::source::SourceError;
use tokio::runtime::Handle;

use crate::hub::{Hub, lock};

const LONGEST: u16 = 60;
const MOST_LINES: usize = 50_000;
const MOST_BYTES: usize = 16 * 1024 * 1024;
/// What one answer carries. The whole log is in the saved file.
const SHOWN_LINES: usize = 1000;
const LONGEST_SHOWN: usize = 500;
const SHOWN_BYTES: usize = 512 * 1024;
const MOST_LOGS: usize = 4;
const LOG_LASTS: Duration = Duration::from_secs(15 * 60);
const MOST_CRASHES: usize = 200;

struct Log {
    id: u64,
    udid: String,
    lines: Arc<Vec<String>>,
}

pub struct Inspector {
    hub: Arc<Hub>,
    bus: Arc<dyn DeviceBus>,
    /// Only in memory, and only until the person is done with them.
    logs: Mutex<Vec<Log>>,
    next_log: AtomicU64,
}

impl Inspector {
    pub fn new(hub: Arc<Hub>, bus: Arc<dyn DeviceBus>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            bus,
            logs: Mutex::default(),
            next_log: AtomicU64::new(1),
        })
    }

    pub fn apps(&self, udid: &str) -> Result<Vec<InstalledApp>, Failure> {
        self.trusted(udid)?;
        Handle::current()
            .block_on(self.bus.installed_apps(udid))
            .map_err(|e| unread(&e))
    }

    pub fn developer_mode(&self, udid: &str) -> Result<Option<bool>, Failure> {
        self.trusted(udid)?;
        Handle::current()
            .block_on(self.bus.developer_mode(udid))
            .map_err(|e| unread(&e))
    }

    pub fn crashes(&self, udid: &str) -> Result<Vec<CrashReport>, Failure> {
        self.trusted(udid)?;
        let source = Handle::current().block_on(self.bus.open_crash_reports(udid));
        let mut source = source.map_err(|e| unread(&e))?;
        crash_reports(source.as_mut()).map_err(|e| unread(&e))
    }

    /// Reads what the device writes into its log from now on.
    pub fn read_log(
        self: &Arc<Self>,
        udid: &str,
        seconds: u16,
        confirmed: bool,
    ) -> Result<LogPage, Failure> {
        self.trusted(udid)?;
        if !confirmed {
            return Err(Failure {
                code: ErrorCode::NeedsConfirmation,
                message: "The log can hold names, addresses and what apps are used for. It is only read if you confirm that.".into(),
            });
        }
        if !(1..=LONGEST).contains(&seconds) {
            return Err(refused(format!("Read between 1 and {LONGEST} seconds.")));
        }
        let (mut lines, mut bytes) = (Vec::new(), 0);
        let mut is_cut = false;
        let mut take = |line: String| {
            bytes += line.len();
            let line = line.trim_end_matches(['\n', '\0', '\r']);
            lines.push(line.to_owned());
            if lines.len() == MOST_LINES || bytes > MOST_BYTES {
                is_cut = true;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        };
        let time = Duration::from_secs(seconds.into());
        Handle::current()
            .block_on(self.bus.read_log(udid, time, &mut take))
            .map_err(|e| unread(&e))?;
        let mut room = SHOWN_BYTES;
        let mut shown: Vec<String> = lines
            .iter()
            .rev()
            .take(SHOWN_LINES)
            .map(|line| line.chars().take(LONGEST_SHOWN).collect())
            .take_while(|line: &String| {
                // As it travels, where one character can take six.
                let size = serde_json::to_string(line).map_or(usize::MAX, |text| text.len() + 1);
                let fits = size <= room;
                room = room.saturating_sub(size);
                fits
            })
            .collect();
        shown.reverse();
        let id = self.next_log.fetch_add(1, Ordering::Relaxed);
        let page = LogPage {
            id,
            total: lines.len(),
            is_cut,
            lines: shown,
        };
        let mut logs = lock(&self.logs);
        if logs.len() == MOST_LOGS {
            logs.remove(0);
        }
        logs.push(Log {
            id,
            udid: udid.to_owned(),
            lines: Arc::new(lines),
        });
        drop(logs);
        // A window that ended without a word leaves its log here.
        let inspector = Arc::downgrade(self);
        Handle::current().spawn(async move {
            tokio::time::sleep(LOG_LASTS).await;
            if let Some(inspector) = inspector.upgrade() {
                inspector.forget_log(id);
            }
        });
        Ok(page)
    }

    pub fn forget_log(&self, id: u64) {
        lock(&self.logs).retain(|log| log.id != id);
    }

    /// Also tells which reports are missing from the folder. `plain` leaves in what tells who somebody is.
    pub fn save(
        &self,
        udid: &str,
        what: &Inspected,
        folder: &str,
        plain: bool,
    ) -> Result<(PathBuf, Vec<LeftOut>), Failure> {
        let facts = self.trusted(udid)?;
        let folder = Path::new(folder);
        let put = |name: &str, content: &[u8]| {
            let saved = save(folder, name, content).map_err(unwritten)?;
            Ok((saved, Vec::new()))
        };
        if !folder.is_absolute() {
            return Err(refused("The folder needs a full path.".into()));
        }
        let time = chrono::Local::now().format("%Y-%m-%d %H-%M-%S");
        let clean = |text: &str| match plain {
            true => text.to_owned(),
            false => sanitize(text, &self.known()),
        };
        match what {
            Inspected::Log { id } => {
                let lines = lock(&self.logs)
                    .iter()
                    .find(|log| log.id == *id && log.udid == udid)
                    .map(|log| log.lines.clone())
                    .ok_or_else(|| refused("This log is gone. Read it again.".into()))?;
                let text = clean(&(lines.join("\n") + "\n"));
                put(&format!("Device log {time}.txt"), text.as_bytes())
            }
            Inspected::Crashes { paths } => {
                if paths.is_empty() || paths.len() > MOST_CRASHES {
                    return Err(refused(format!("Choose 1 to {MOST_CRASHES} reports.")));
                }
                let source = Handle::current().block_on(self.bus.open_crash_reports(udid));
                let mut source = source.map_err(|e| unread(&e))?;
                let to = new_folder(folder, &format!("Crash reports {time}")).map_err(unwritten)?;
                let mut left_out = Vec::new();
                for path in paths {
                    let content = match read_report(source.as_mut(), path) {
                        Err(error) if error.ends_session() => return Err(unread(&error)),
                        Err(error) => Err(error.to_string()),
                        Ok(content) if plain => Ok(content),
                        // Nobody can tell what is in other files, so they are not called clean.
                        Ok(content) => String::from_utf8(content)
                            .map(|text| clean(&text).into_bytes())
                            .map_err(|_| {
                                "it is no text, so names cannot be removed from it".into()
                            }),
                    };
                    let content = match content {
                        Ok(content) => content,
                        Err(reason) => {
                            left_out.push(LeftOut {
                                path: path.clone(),
                                reason,
                            });
                            continue;
                        }
                    };
                    save(&to, &clean(&path.replace('/', " ")), &content).map_err(unwritten)?;
                }
                if left_out.len() == paths.len() {
                    // Only goes if it is empty.
                    let _ = std::fs::remove_dir(&to);
                    let reason = left_out.pop().map(|one| one.reason).unwrap_or_default();
                    return Err(refused(format!(
                        "None of these reports could be saved. The last: {reason}."
                    )));
                }
                Ok((to, left_out))
            }
            Inspected::Screenshot => {
                let picture = Handle::current().block_on(self.bus.screenshot(udid));
                let picture = picture.map_err(|e| unread(&e))?.ok_or_else(|| {
                    refused("This device does not offer pictures of its screen. It can only do so up to iOS 16, and only while it is prepared for development. Press its side button and volume up instead.".into())
                })?;
                let ending = match &picture[..] {
                    [0x89, b'P', b'N', b'G', ..] => "png",
                    [b'I', b'I', 42, 0, ..] | [b'M', b'M', 0, 42, ..] => "tiff",
                    _ => {
                        return Err(refused(
                            "The device sent something else than a picture.".into(),
                        ));
                    }
                };
                put(&format!("Screen {time}.{ending}"), &picture)
            }
            Inspected::Summary => {
                let developer = Handle::current().block_on(self.bus.developer_mode(udid));
                let mut about = serde_json::to_value(&facts).unwrap_or_default();
                if let orchard_core::device::Reading::Known(serial) = &facts.serial {
                    about["serial"] = mask(serial).into();
                }
                if !plain {
                    about["name"] = "<device>".into();
                }
                let summary = serde_json::json!({
                    "made_by": format!("{} {}", product::NAME, env!("CARGO_PKG_VERSION")),
                    "at": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "device": mask(udid),
                    "developer_mode": developer.ok().flatten(),
                    "facts": about,
                });
                let text = serde_json::to_string_pretty(&summary).unwrap_or_default() + "\n";
                put(&format!("Device summary {time}.json"), text.as_bytes())
            }
        }
    }

    fn trusted(&self, udid: &str) -> Result<Facts, Failure> {
        let snapshot = self.hub.snapshot();
        let device = snapshot.connected.into_iter().find(|d| d.udid == udid);
        let device = device.ok_or_else(|| Failure {
            code: ErrorCode::UnknownDevice,
            message: "That device is not connected.".into(),
        })?;
        let is_trusted = device.trust == Trust::Trusted;
        device.facts.filter(|_| is_trusted).ok_or_else(|| Failure {
            code: ErrorCode::DeviceGone,
            message: "The device has to trust this computer and be unlocked first.".into(),
        })
    }

    /// Names and identifiers that this computer knows to be somebody's.
    fn known(&self) -> Vec<(String, &'static str)> {
        let snapshot = self.hub.snapshot();
        let (mut known, mut names) = (Vec::new(), Vec::new());
        for device in &snapshot.connected {
            if let Some(facts) = &device.facts {
                names.push((facts.name.clone(), "<device>"));
                if let orchard_core::device::Reading::Known(serial) = &facts.serial {
                    known.push((serial.clone(), "<serial number>"));
                }
            }
        }
        let udids = snapshot.connected.iter().map(|d| &d.udid);
        for udid in udids.chain(snapshot.remembered.iter().map(|d| &d.udid)) {
            known.push((udid.clone(), "<identifier>"));
            known.push((udid.replace('-', ""), "<identifier>"));
        }
        for device in &snapshot.remembered {
            names.push((device.name.clone(), "<device>"));
        }
        for phone in &snapshot.wireless.phones {
            names.push((phone.name.clone(), "<device>"));
        }
        if let Ok(user) = std::env::var("USER") {
            names.push((user, "<user>"));
        }
        if let Ok(host) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            names.push((host.trim().to_owned(), "<computer>"));
        }
        for (name, label) in names {
            known.extend(spellings(&name).into_iter().map(|name| (name, label)));
        }
        known
    }
}

fn refused(message: String) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message,
    }
}

fn unread(error: &SourceError) -> Failure {
    Failure {
        code: match error {
            SourceError::Gone | SourceError::Locked => ErrorCode::DeviceGone,
            _ => ErrorCode::BadRequest,
        },
        message: format!("This could not be read: {error}."),
    }
}

fn unwritten(error: OutputError) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: format!("This could not be saved: {error}."),
    }
}
