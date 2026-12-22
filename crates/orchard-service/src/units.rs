//! Units that let systemd keep the service ready for this user, without administrator rights.

use std::io;
use std::path::Path;
use std::process::Command;

use orchard_core::product;

use crate::desktop::{MANAGED, own_entry, replace};

/// Runs `systemctl --user` with these arguments. Another one takes its place in tests.
pub type Control<'a> = &'a dyn Fn(&[&str]) -> io::Result<()>;

pub fn systemctl(arguments: &[&str]) -> io::Result<()> {
    let done = Command::new("systemctl")
        .arg("--user")
        .args(arguments)
        .output()?;
    if done.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&done.stderr);
    let why = why.trim();
    Err(io::Error::other(format!("systemctl refused: {why}")))
}

fn names() -> [String; 2] {
    ["service", "timer"].map(|kind| format!("{}.{kind}", product::APP_ID))
}

fn texts(program: &Path) -> io::Result<[String; 2]> {
    let name = product::NAME;
    let exec = quoted(program)?;
    Ok([
        // It ends by itself if the service was started in another way. Outside a graphical
        // session it would find no display and keep a better one from starting. Windows that it
        // opened stay when it ends.
        format!(
            "# {MANAGED}\n[Unit]\nDescription={name}\nAfter=graphical-session.target\nRequisite=graphical-session.target\nPartOf=graphical-session.target\n\n[Service]\nExecStart={exec}\nRestart=on-failure\nRestartSec=10\nKillMode=process\nRestartPreventExitStatus=1\n\n[Install]\nWantedBy=graphical-session.target\n"
        ),
        // Rules with a time need the service even if it was ended before.
        format!(
            "# {MANAGED}\n[Unit]\nDescription={name}, for rules with a time\n\n[Timer]\nOnCalendar=hourly\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n"
        ),
    ])
}

/// systemd replaces `%` and `$` in a command and reads escapes inside the quotes.
fn quoted(program: &Path) -> io::Result<String> {
    let path = program
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("the program's folder has no readable name"))?;
    let mut text = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '\\' => text.extend(['\\', c]),
            // The first word is no place for variables, so `$` stays as it is.
            '%' => text.push_str("%%"),
            c => text.push(c),
        }
    }
    text.push('"');
    Ok(text)
}

/// Whether both units are there, belong to this program and are enabled.
pub fn are_on(folder: &Path, control: Control) -> io::Result<bool> {
    for name in names() {
        if own_entry(&folder.join(&name))?.is_none() || control(&["is-enabled", &name]).is_err() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The service starts with the next session, and the timer from now on.
pub fn turn_on(folder: &Path, program: &Path, control: Control) -> io::Result<()> {
    let entries = names().map(|name| folder.join(name));
    for entry in &entries {
        refuse_other(entry)?;
    }
    let was_on = are_on(folder, control)?;
    std::fs::create_dir_all(folder)?;
    for (entry, text) in entries.iter().zip(texts(program)?) {
        replace(entry, &text, 0o644)?;
    }
    let [service, timer] = names();
    let enabled = control(&["daemon-reload"])
        .and_then(|()| control(&["enable", &service]))
        .and_then(|()| control(&["enable", "--now", &timer]));
    if enabled.is_err() && !was_on {
        // Half of it would look as if it were on.
        let _ = turn_off(folder, control);
    }
    enabled
}

/// A service that is running goes on until the session ends.
pub fn turn_off(folder: &Path, control: Control) -> io::Result<()> {
    let [service, timer] = names();
    let (mut first, mut removed) = (Ok(()), false);
    for (name, now) in [(&timer, true), (&service, false)] {
        let entry = folder.join(name);
        if own_entry(&entry)?.is_none() {
            continue;
        }
        let done = match now {
            true => control(&["disable", "--now", name]),
            false => control(&["disable", name]),
        };
        // Without its file nothing starts it, even if systemd did not answer.
        first = first.and(done);
        std::fs::remove_file(entry)?;
        removed = true;
    }
    match removed {
        true => first.and(control(&["daemon-reload"])),
        false => first,
    }
}

/// Other programs that run as an AppImage hand the same variable on.
pub fn is_in_image(program: &Path) -> bool {
    std::env::var_os("APPDIR").is_some_and(|mounted| program.starts_with(mounted))
}

fn refuse_other(entry: &Path) -> io::Result<()> {
    if own_entry(entry)?.is_none() && entry.symlink_metadata().is_ok() {
        return Err(io::Error::other(format!(
            "{} was not made by {}",
            entry.display(),
            product::NAME
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn units_come_and_go_and_a_failure_leaves_none() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("systemd/user");
        let asked = RefCell::new(Vec::new());
        let works = |arguments: &[&str]| {
            asked.borrow_mut().push(arguments.join(" "));
            Ok(())
        };
        let program = Path::new("/opt/My $tools/100%/\"o\"/orchardd");
        turn_on(&folder, program, &works).unwrap();
        turn_on(&folder, program, &works).unwrap();
        assert!(are_on(&folder, &works).unwrap());
        // Somebody may switch them off without this program.
        let not_enabled = |_: &[&str]| Err(io::Error::other("disabled"));
        assert!(!are_on(&folder, &not_enabled).unwrap());
        let broken = |arguments: &[&str]| match arguments[0] {
            "enable" => Err(io::Error::other("no")),
            _ => Ok(()),
        };
        assert!(turn_on(&folder, program, &broken).is_err());
        assert!(are_on(&folder, &works).unwrap());
        let [service, timer] = names();
        assert!(asked.borrow().contains(&format!("enable --now {timer}")));
        let text = std::fs::read_to_string(folder.join(&service)).unwrap();
        assert!(text.contains("ExecStart=\"/opt/My $tools/100%%/\\\"o\\\"/orchardd\"\n"));
        turn_off(&folder, &works).unwrap();
        turn_off(&folder, &works).unwrap();
        assert!(!are_on(&folder, &works).unwrap());

        assert!(turn_on(&folder, program, &broken).is_err());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    }

    #[test]
    fn a_unit_of_somebody_else_stays() {
        let dir = tempfile::tempdir().unwrap();
        let [_, timer] = names();
        std::fs::write(dir.path().join(&timer), "[Timer]\n").unwrap();
        let never = |_: &[&str]| panic!("nothing of ours is there");
        assert!(turn_on(dir.path(), Path::new("/o"), &never).is_err());
        turn_off(dir.path(), &never).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
