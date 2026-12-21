//! Looks at this computer for the usual reasons a device does not show up or
//! import. Reads only, starts nothing, and reports no identifiers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use orchard_core::archive::{Archive, ArchiveError};
use orchard_core::protocol::{Bus, Check, Finding};
use orchard_core::store::ArchiveRecord;

const APPLE: &str = "05ac";
/// Programs that may hold the same media connection open.
const COMPETITORS: [&str; 5] = ["gvfsd-afc", "gvfsd-gphoto2", "ifuse", "shotwell", "digikam"];
/// Devices that wait for a repair speak another protocol.
const RECOVERY: [&str; 4] = ["1222", "1227", "1280", "1281"];
/// A dead mount can block forever, so it only gets this long to answer.
pub(crate) const MOUNT: Duration = Duration::from_secs(2);

pub struct System {
    pub sys: PathBuf,
    pub proc: PathBuf,
}

impl Default for System {
    fn default() -> Self {
        Self {
            sys: "/sys".into(),
            proc: "/proc".into(),
        }
    }
}

/// `seen` is the number of USB devices the device service reports.
pub async fn diagnose(
    system: &System,
    bus: &Bus,
    seen: usize,
    archives: &[ArchiveRecord],
) -> Vec<Check> {
    let mut checks = vec![match bus {
        Bus::Online => good(Finding::DeviceService),
        Bus::Starting => unknown(Finding::DeviceService, "still starting"),
        Bus::Offline { reason } => bad(Finding::DeviceService, reason),
    }];
    checks.extend(cable(&system.sys, bus, seen));
    checks.push(competitors(&system.proc));
    checks.push(mounts(&system.proc).await);
    // Older folders may rest in a drawer for good reason.
    if let Some(archive) = archives.first() {
        checks.push(reachable(archive).await);
    }
    checks
}

struct Plugged {
    /// Megabits per second.
    speed: Option<f64>,
    configured: bool,
}

fn cable(sys: &Path, bus: &Bus, seen: usize) -> Vec<Check> {
    let plugged = match plugged(sys) {
        Ok(plugged) => plugged,
        Err(error) => return vec![unknown(Finding::Cable, &error.to_string())],
    };
    if plugged.is_empty() {
        return vec![if seen == 0 {
            bad(Finding::Cable, "no Apple device on any USB port")
        } else {
            unknown(Finding::Cable, "")
        }];
    }
    let mut checks = Vec::new();
    if plugged.iter().any(|d| !d.configured) {
        checks.push(bad(Finding::Cable, "a device is plugged in but not set up"));
    } else if *bus == Bus::Online && seen < plugged.len() {
        checks.push(bad(
            Finding::Cable,
            "a device is plugged in but the device service does not list it",
        ));
    } else {
        checks.push(good(Finding::Cable));
    }
    for speed in plugged.iter().filter_map(|d| d.speed) {
        let text = if speed >= 1000.0 {
            format!("{} Gbit/s", speed / 1000.0)
        } else {
            format!("{speed} Mbit/s")
        };
        checks.push(if speed < 480.0 {
            bad(Finding::Speed, &text)
        } else {
            Check {
                detail: Some(text),
                ..good(Finding::Speed)
            }
        });
    }
    checks
}

fn plugged(sys: &Path) -> std::io::Result<Vec<Plugged>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(sys.join("bus/usb/devices"))? {
        let folder = entry?.path();
        let read = |name: &str| {
            std::fs::read_to_string(folder.join(name))
                .ok()
                .map(|text| text.trim().to_owned())
        };
        // Phones and tablets, not keyboards, hubs or displays from the same maker.
        let is_mobile = read("idVendor").as_deref() == Some(APPLE)
            && read("idProduct")
                .is_some_and(|id| id.starts_with("12") && !RECOVERY.contains(&id.as_str()));
        if is_mobile {
            found.push(Plugged {
                speed: read("speed").and_then(|s| s.parse().ok()),
                configured: read("bConfigurationValue").is_some_and(|v| !v.is_empty() && v != "0"),
            });
        }
    }
    Ok(found)
}

fn competitors(proc: &Path) -> Check {
    let entries = match std::fs::read_dir(proc) {
        Ok(entries) => entries,
        Err(error) => return unknown(Finding::OtherPrograms, &error.to_string()),
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| COMPETITORS.contains(&name.as_str()))
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        good(Finding::OtherPrograms)
    } else {
        bad(Finding::OtherPrograms, &names.join(", "))
    }
}

async fn mounts(proc: &Path) -> Check {
    let text = match std::fs::read_to_string(proc.join("self/mountinfo")) {
        Ok(text) => text,
        Err(error) => return unknown(Finding::DeadMounts, &error.to_string()),
    };
    let mut dead = 0;
    for path in device_mounts(&text) {
        let look = tokio::task::spawn_blocking(move || std::fs::metadata(path));
        if !matches!(tokio::time::timeout(MOUNT, look).await, Ok(Ok(Ok(_)))) {
            dead += 1;
        }
    }
    if dead == 0 {
        good(Finding::DeadMounts)
    } else {
        bad(Finding::DeadMounts, &dead.to_string())
    }
}

/// Mount points of file systems that show a phone's contents.
pub(crate) fn device_mounts(mountinfo: &str) -> Vec<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            right
                .starts_with("fuse.ifuse ")
                .then(|| left.split(' ').nth(4).map(unescape))?
        })
        .collect()
}

/// The kernel writes spaces and a few other characters as three octal digits.
pub(crate) fn unescape(text: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let code = (first == b'\\')
            .then(|| tail.get(..3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        bytes.push(code.unwrap_or(first));
        rest = if code.is_some() { &tail[3..] } else { tail };
    }
    std::ffi::OsString::from_vec(bytes).into()
}

/// Only reads, unlike opening an archive for an import.
pub(crate) fn look_at(archive: &ArchiveRecord) -> Result<(), ArchiveError> {
    let found = Archive::read_only(Path::new(&archive.path))?;
    if found.id() == archive.id {
        Ok(())
    } else {
        Err(ArchiveError::Different)
    }
}

async fn reachable(archive: &ArchiveRecord) -> Check {
    let archive = archive.clone();
    let look = tokio::task::spawn_blocking(move || look_at(&archive));
    match tokio::time::timeout(MOUNT, look).await {
        Ok(Ok(Ok(()))) => good(Finding::ImportFolder),
        Ok(Ok(Err(error))) => bad(Finding::ImportFolder, &error.to_string()),
        Ok(Err(error)) => unknown(Finding::ImportFolder, &error.to_string()),
        Err(_) => bad(Finding::ImportFolder, "it does not answer"),
    }
}

fn good(finding: Finding) -> Check {
    Check {
        finding,
        ok: Some(true),
        detail: None,
    }
}

fn bad(finding: Finding, detail: &str) -> Check {
    Check {
        finding,
        ok: Some(false),
        detail: Some(detail.into()),
    }
}

fn unknown(finding: Finding, detail: &str) -> Check {
    Check {
        finding,
        ok: None,
        detail: (!detail.is_empty()).then(|| detail.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(tempfile::TempDir);

    impl Fake {
        fn new() -> Self {
            let fake = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(fake.system().sys.join("bus/usb/devices")).unwrap();
            std::fs::create_dir_all(fake.system().proc.join("self")).unwrap();
            fake.mounts("");
            fake
        }

        fn system(&self) -> System {
            System {
                sys: self.0.path().join("sys"),
                proc: self.0.path().join("proc"),
            }
        }

        fn usb(&self, name: &str, vendor: &str, product: &str, speed: &str, configuration: &str) {
            let folder = self.system().sys.join("bus/usb/devices").join(name);
            std::fs::create_dir(&folder).unwrap();
            for (file, text) in [
                ("idVendor", vendor),
                ("idProduct", product),
                ("speed", speed),
                ("bConfigurationValue", configuration),
            ] {
                std::fs::write(folder.join(file), format!("{text}\n")).unwrap();
            }
        }

        fn program(&self, id: &str, name: &str) {
            let folder = self.system().proc.join(id);
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("comm"), format!("{name}\n")).unwrap();
        }

        fn mounts(&self, text: &str) {
            std::fs::write(self.system().proc.join("self/mountinfo"), text).unwrap();
        }

        async fn state(&self, finding: Finding, seen: usize) -> (Option<bool>, String) {
            let checks = diagnose(&self.system(), &Bus::Online, seen, &[]).await;
            let check = checks.into_iter().find(|c| c.finding == finding).unwrap();
            (check.ok, check.detail.unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn nothing_plugged_in_is_told_apart_from_an_unlisted_device() {
        let fake = Fake::new();
        fake.usb("1-1", APPLE, "0250", "12", "1");
        assert!(
            fake.state(Finding::Cable, 0)
                .await
                .1
                .starts_with("no Apple")
        );
        fake.usb("1-2", APPLE, "12a8", "480", "4");
        assert!(
            fake.state(Finding::Cable, 0)
                .await
                .1
                .contains("does not list it")
        );
        assert_eq!(fake.state(Finding::Cable, 1).await.0, Some(true));
        assert_eq!(
            fake.state(Finding::Speed, 1).await,
            (Some(true), "480 Mbit/s".into())
        );
    }

    #[tokio::test]
    async fn an_unconfigured_or_slow_connection_is_reported() {
        let fake = Fake::new();
        fake.usb("1-2", APPLE, "12a8", "12", "");
        assert!(fake.state(Finding::Cable, 0).await.1.contains("not set up"));
        assert_eq!(fake.state(Finding::Speed, 0).await.0, Some(false));
    }

    #[tokio::test]
    async fn competing_programs_are_named_once() {
        let fake = Fake::new();
        assert_eq!(fake.state(Finding::OtherPrograms, 0).await.0, Some(true));
        fake.program("10", "bash");
        fake.program("11", "ifuse");
        fake.program("12", "ifuse");
        let found = fake.state(Finding::OtherPrograms, 0).await;
        assert_eq!(found, (Some(false), "ifuse".into()));
    }

    #[tokio::test]
    async fn only_device_mounts_that_stopped_answering_count() {
        let fake = Fake::new();
        let alive = fake.0.path().join("my phone");
        std::fs::create_dir(&alive).unwrap();
        let alive = alive.to_str().unwrap().replace(' ', "\\040");
        let line = |path: &str, kind: &str| format!("30 1 0:50 / {path} rw - {kind} ifuse rw\n");
        fake.mounts(&(line(&alive, "fuse.ifuse") + &line("/gone/elsewhere", "ext4")));
        assert_eq!(fake.state(Finding::DeadMounts, 0).await.0, Some(true));
        fake.mounts(&line("/gone/phone", "fuse.ifuse"));
        let found = fake.state(Finding::DeadMounts, 0).await;
        assert_eq!(found, (Some(false), "1".into()));
    }

    #[tokio::test]
    async fn an_unreadable_system_is_unknown_and_not_fine() {
        let missing = System {
            sys: "/does/not/exist".into(),
            proc: "/does/not/exist".into(),
        };
        let checks = diagnose(&missing, &Bus::Online, 0, &[]).await;
        assert!(checks.iter().skip(1).all(|c| c.ok.is_none()));
    }
}
