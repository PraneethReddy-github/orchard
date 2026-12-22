//! “Send to iPhone” in the menus of the file managers Dolphin and Nautilus.

use std::io;
use std::path::{Path, PathBuf};

use orchard_core::product;

use crate::desktop::{MANAGED, exec_of, own_entry, own_program, replace};

const TITLE: &str = "Send to iPhone";
const REMADE: &str = "Changes here are lost when the service starts.";

/// `data` is the folder where programs of this user look for such files.
fn entries(data: &Path) -> [PathBuf; 2] {
    [
        data.join("kio/servicemenus")
            .join(format!("{}.send.desktop", product::APP_ID)),
        data.join("nautilus/scripts").join(TITLE),
    ]
}

/// Adds or removes the entries. Files of others stay, and are an error only when adding.
pub fn show_in_file_managers(data: &Path, on: bool) -> io::Result<()> {
    let added = if on {
        command().and_then(|command| add(data, &command))
    } else {
        Ok(())
    };
    if !on || added.is_err() {
        // One without the other, or one that leads nowhere, is worse than none.
        for entry in entries(data) {
            if own_entry(&entry)?.is_some() {
                std::fs::remove_file(entry)?;
            }
        }
    }
    added
}

fn add(data: &Path, command: &Path) -> io::Result<()> {
    for (entry, text) in entries(data).iter().zip(texts(command)?) {
        match own_entry(entry)? {
            Some(old) if old == text => continue,
            None if entry.symlink_metadata().is_ok() => {
                return Err(io::Error::other(format!(
                    "{} was not made by {}",
                    entry.display(),
                    product::NAME
                )));
            }
            _ => {}
        }
        if let Some(folder) = entry.parent() {
            std::fs::create_dir_all(folder)?;
        }
        // Both file managers ignore an entry that is not a program.
        replace(entry, &text, 0o755)?;
    }
    Ok(())
}

/// The command-line program next to this one.
fn command() -> io::Result<PathBuf> {
    // shortcut: an AppImage has no lasting path for it, until the package takes the name of a
    // program as an argument.
    let own = own_program()?;
    if own != std::env::current_exe()? {
        return Err(io::Error::other("the AppImage cannot do this yet"));
    }
    let command = own.with_file_name("orchard");
    if command.is_file() {
        Ok(command)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the program `orchard` is not installed next to this one",
        ))
    }
}

fn texts(command: &Path) -> io::Result<[String; 2]> {
    let exec = exec_of(command)?;
    let path = command.to_string_lossy().replace('\'', r"'\''");
    Ok([
        format!(
            "[Desktop Entry]\nType=Service\nMimeType=all/all;\nActions=send\n\
             X-KDE-Priority=TopLevel\n{MANAGED}\n# {REMADE}\n\n\
             [Desktop Action send]\nName={TITLE}\nIcon=smartphone\n\
             {exec} send --notify -- %F\n"
        ),
        format!("#!/bin/sh\n# {MANAGED}\n# {REMADE}\nexec '{path}' send --notify -- \"$@\"\n"),
    ])
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use super::*;

    #[test]
    fn the_entries_run_the_program_with_the_files_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("it's 100% $HOME");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s|' \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let [menu, script] = texts(&program).unwrap();
        let entry = dir.path().join("script");
        std::fs::write(&entry, script).unwrap();
        let run = Command::new("sh")
            .arg(&entry)
            .args(["-x", "a b;c", "$(d)"])
            .output();
        let told = String::from_utf8(run.unwrap().stdout).unwrap();
        assert_eq!(told, "send|--notify|--|-x|a b;c|$(d)|");
        let exec = menu.lines().find(|l| l.starts_with("Exec=")).unwrap();
        assert!(
            exec.ends_with("100%% \\\\$HOME\" send --notify -- %F"),
            "{exec}"
        );
    }

    #[test]
    fn both_entries_come_and_go_together() {
        let dir = tempfile::tempdir().unwrap();
        let both = entries(dir.path());
        add(dir.path(), Path::new("/opt/orchard")).unwrap();
        for entry in &both {
            let mode = entry.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        // The program moved.
        add(dir.path(), Path::new("/usr/bin/orchard")).unwrap();
        for entry in &both {
            let text = std::fs::read_to_string(entry).unwrap();
            assert!(text.contains("/usr/bin/orchard") && !text.contains("/opt"));
            let others = entry.parent().unwrap().read_dir().unwrap().count();
            assert_eq!(others, 1);
        }
        // There is no such program next to a test, so what is there leads nowhere.
        assert!(show_in_file_managers(dir.path(), true).is_err());
        assert!(!both.iter().any(|entry| entry.exists()));
    }

    #[test]
    fn a_folder_that_cannot_be_written_leaves_no_half() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("nautilus"), "a file").unwrap();
        assert!(add(dir.path(), Path::new("/opt/orchard")).is_err());
        assert!(show_in_file_managers(dir.path(), true).is_err());
        assert!(!entries(dir.path())[0].exists());
    }

    #[test]
    fn what_others_put_there_stays() {
        let dir = tempfile::tempdir().unwrap();
        let [_, script] = entries(dir.path());
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "mine").unwrap();
        assert!(show_in_file_managers(dir.path(), true).is_err());
        show_in_file_managers(dir.path(), false).unwrap();
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "mine");
        std::fs::write(&script, format!("#!/bin/sh\n# {MANAGED}\n")).unwrap();
        show_in_file_managers(dir.path(), false).unwrap();
        assert!(!script.exists());
    }
}
