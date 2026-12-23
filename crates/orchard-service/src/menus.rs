//! “Send to iPhone” in the menus of the file managers Dolphin and Nautilus.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use orchard_core::product;
use orchard_core::protocol::Phone;

use crate::desktop::{MANAGED, exec_of, lasting_program, own_entry, replace};
use crate::hub::{Hub, lock};

const TITLE: &str = "Send to iPhone";
const REMADE: &str = "Changes here are lost when the service starts.";

/// `data` is the folder where programs of this user look for such files.
fn places(data: &Path) -> [PathBuf; 2] {
    [
        data.join("kio/servicemenus")
            .join(format!("{}.send.desktop", product::APP_ID)),
        // A script, or a folder with one for each phone.
        data.join("nautilus/scripts").join(TITLE),
    ]
}

/// What is there and was made by Orchard.
fn own(data: &Path) -> io::Result<Vec<PathBuf>> {
    let [menu, scripts] = places(data);
    let mut found = Vec::new();
    if scripts.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        for script in scripts.read_dir()? {
            found.push(script?.path());
        }
    }
    found.extend([menu, scripts]);
    let mut result = Vec::new();
    for entry in found {
        if own_entry(&entry)?.is_some() {
            result.push(entry);
        }
    }
    Ok(result)
}

/// Follows the setting and the phones, until the service ends.
pub async fn run(hub: Arc<Hub>, data: PathBuf) {
    let mut snapshots = hub.subscribe();
    let mut settings = hub.settings_changes();
    // The first time in any case, because the program may have moved.
    let mut shown = None;
    loop {
        let is_on = settings.borrow_and_update().desktop.file_managers;
        let phones = snapshots.borrow_and_update().wireless.phones.clone();
        let wanted = is_on.then(|| labels(&phones));
        if wanted != shown {
            if is_on && let Err(error) = show_in_file_managers(&data, Some(&phones)) {
                tracing::warn!(%error, "the entries in the menus of file managers are out of date");
            }
            shown = wanted;
        }
        tokio::select! {
            changed = snapshots.changed() => if changed.is_err() { return },
            changed = settings.changed() => if changed.is_err() { return },
        }
    }
}

/// The phones that may fetch files, with a name for each that also works as the name of a file.
fn labels(phones: &[Phone]) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for phone in phones.iter().filter(|phone| phone.rights.get_files) {
        let plain = |c: char| if c.is_control() || c == '/' { ' ' } else { c };
        let name: String = phone.name.chars().take(60).map(plain).collect();
        let name = name.trim().trim_start_matches('.');
        let name = if name.is_empty() { "iPhone" } else { name };
        let mut label = name.to_owned();
        for number in 2.. {
            if !found.iter().any(|(_, other)| *other == label) {
                break;
            }
            label = format!("{name} ({number})");
        }
        found.push((phone.id.clone(), label));
    }
    found
}

/// Adds the entries for these phones, or removes all without any. Files of others stay, and are
/// an error only when adding.
pub fn show_in_file_managers(data: &Path, phones: Option<&[Phone]>) -> io::Result<()> {
    // The service follows the phones while a person changes the setting.
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = lock(&TURN);
    let added = match phones {
        Some(phones) => {
            command().and_then(|(command, part)| add(data, &command, part, &labels(phones)))
        }
        None => Ok(()),
    };
    if phones.is_none() || added.is_err() {
        // One without the other, or one that leads nowhere, is worse than none.
        clear(data, &[])?;
    }
    added
}

fn clear(data: &Path, wanted: &[(PathBuf, String)]) -> io::Result<()> {
    for entry in own(data)? {
        if !wanted.iter().any(|(path, _)| *path == entry) {
            std::fs::remove_file(entry)?;
        }
    }
    // Stays if it holds something else.
    let _ = std::fs::remove_dir(&places(data)[1]);
    Ok(())
}

fn add(data: &Path, command: &Path, part: &str, phones: &[(String, String)]) -> io::Result<()> {
    let wanted = entries(data, command, part, phones)?;
    clear(data, &wanted)?;
    for (mut entry, text) in wanted {
        if entry.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            // Somebody put a script of their own into the folder for several phones.
            entry.push(TITLE);
        }
        match own_entry(&entry)? {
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
        replace(&entry, &text, 0o755)?;
    }
    Ok(())
}

/// The command-line program next to this one, or inside the same AppImage.
fn command() -> io::Result<(PathBuf, &'static str)> {
    let (command, part) = lasting_program(product::SLUG, " --command")?;
    if command.is_file() {
        Ok((command, part))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the program `orchard` is not installed next to this one",
        ))
    }
}

/// One entry if there is no choice, or one for each phone in a menu of its own.
fn entries(
    data: &Path,
    command: &Path,
    part: &str,
    phones: &[(String, String)],
) -> io::Result<Vec<(PathBuf, String)>> {
    let [menu, scripts] = places(data);
    let exec = exec_of(command)?;
    let path = command.to_string_lossy().replace('\'', r"'\''");
    let script = |phone: &str| {
        format!(
            "#!/bin/sh\n# {MANAGED}\n# {REMADE}\nexec '{path}'{part} send --notify{phone} -- \"$@\"\n"
        )
    };
    let action = |id: &str, name: &str, phone: &str| {
        let name = name.replace('\\', r"\\");
        format!(
            "\n[Desktop Action {id}]\nName={name}\nIcon=smartphone\n\
             {exec}{part} send --notify{phone} -- %F\n"
        )
    };
    let (mut ids, mut actions, mut found) = (String::new(), String::new(), Vec::new());
    let submenu = if phones.len() > 1 {
        for (number, (id, name)) in phones.iter().enumerate() {
            // Made here, of letters and digits only.
            let phone = format!(" --phone {id}");
            ids += &format!("phone{number};");
            actions += &action(&format!("phone{number}"), name, &phone);
            found.push((scripts.join(name), script(&phone)));
        }
        format!("X-KDE-Submenu={TITLE}\n")
    } else {
        ids += "send";
        actions += &action("send", TITLE, "");
        found.push((scripts, script("")));
        String::new()
    };
    let text = format!(
        "[Desktop Entry]\nType=Service\nMimeType=all/all;\nActions={ids}\n\
         X-KDE-Priority=TopLevel\n{submenu}{MANAGED}\n# {REMADE}\n{actions}"
    );
    found.push((menu, text));
    Ok(found)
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
        let made = entries(dir.path(), &program, "", &[]).unwrap();
        let [(_, script), (_, menu)] = made.try_into().unwrap();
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
        let both = places(dir.path());
        add(dir.path(), Path::new("/opt/orchard"), "", &[]).unwrap();
        for entry in &both {
            let mode = entry.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        // The program moved.
        add(dir.path(), Path::new("/usr/bin/orchard"), "", &[]).unwrap();
        for entry in &both {
            let text = std::fs::read_to_string(entry).unwrap();
            assert!(text.contains("/usr/bin/orchard") && !text.contains("/opt"));
            let others = entry.parent().unwrap().read_dir().unwrap().count();
            assert_eq!(others, 1);
        }
        // There is no such program next to a test, so what is there leads nowhere.
        assert!(show_in_file_managers(dir.path(), Some(&[])).is_err());
        assert!(!both.iter().any(|entry| entry.exists()));
    }

    #[test]
    fn a_folder_that_cannot_be_written_leaves_no_half() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("nautilus"), "a file").unwrap();
        assert!(add(dir.path(), Path::new("/opt/orchard"), "", &[]).is_err());
        assert!(show_in_file_managers(dir.path(), Some(&[])).is_err());
        assert!(!places(dir.path())[0].exists());
    }

    #[test]
    fn what_others_put_there_stays() {
        let dir = tempfile::tempdir().unwrap();
        let [_, script] = places(dir.path());
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "mine").unwrap();
        assert!(show_in_file_managers(dir.path(), Some(&[])).is_err());
        show_in_file_managers(dir.path(), None).unwrap();
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "mine");
        std::fs::write(&script, format!("#!/bin/sh\n# {MANAGED}\n")).unwrap();
        show_in_file_managers(dir.path(), None).unwrap();
        assert!(!script.exists());
    }

    fn phone(id: &str, name: &str, get_files: bool) -> Phone {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "added": 0, "seen": null,
            "rights": {
                "send_clipboard": true, "get_clipboard": true, "send_files": true,
                "get_files": get_files, "without_asking": false,
            },
        }))
        .unwrap()
    }

    #[test]
    fn several_phones_have_an_entry_each_and_one_needs_no_choice() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let program = Path::new("/usr/bin/orchard");
        let phones = [
            phone("a1", "Mara", true),
            phone("b2", "Mara", true),
            phone("c3", "../x\\\ny", true),
            phone("d4", "May not", false),
        ];
        let [menu, scripts] = places(data);
        add(data, program, "", &labels(&phones[..1])).unwrap();
        assert!(scripts.is_file());
        add(data, program, "", &labels(&phones)).unwrap();
        let mut names: Vec<_> = scripts
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [" x\\ y", "Mara", "Mara (2)"]);
        let second = std::fs::read_to_string(scripts.join("Mara (2)")).unwrap();
        assert!(
            second.contains("send --notify --phone b2 -- \"$@\""),
            "{second}"
        );
        let text = std::fs::read_to_string(&menu).unwrap();
        assert!(text.contains("Actions=phone0;phone1;phone2;\n"), "{text}");
        assert!(text.contains("X-KDE-Submenu=Send to iPhone\n"), "{text}");
        assert!(text.contains("Name= x\\\\ y\n"), "{text}");
        assert!(text.contains("--phone a1 -- %F"), "{text}");
        // One was removed, and a file of somebody else keeps its folder.
        std::fs::write(scripts.join("mine"), "mine").unwrap();
        add(data, program, "", &labels(&phones[..2])).unwrap();
        assert_eq!(scripts.read_dir().unwrap().count(), 3);
        add(data, program, "", &labels(&phones[..1])).unwrap();
        assert!(scripts.join(TITLE).is_file() && scripts.join("mine").is_file());
        assert_eq!(scripts.read_dir().unwrap().count(), 2);
        std::fs::remove_file(scripts.join("mine")).unwrap();
        add(data, program, "", &labels(&phones[1..2])).unwrap();
        assert!(scripts.is_file());
        show_in_file_managers(data, None).unwrap();
        assert!(!menu.exists() && !scripts.exists());
    }
}
