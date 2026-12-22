//! Puts a folder into one ZIP file, because a phone fetches files and not folders.

use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use chrono::{DateTime, Datelike, Local, Timelike};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, openat2, statat};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Beyond these a file would need extensions of the format that not everything can open.
const MAX_BYTES: u64 = 4_000_000_000;
const MAX_ENTRIES: usize = 60_000;

/// Writes everything in a folder to a new file, below the name of the folder. Links are left
/// out, because they can lead to anything. Fails if a part cannot be read, so that nothing is
/// missing without a word. `may_go_on` is asked again and again.
pub(crate) fn pack(
    folder: &Path,
    name: &str,
    to: &Path,
    may_go_on: &dyn Fn() -> Result<(), String>,
) -> Result<(), String> {
    let new = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(|error| format!("The ZIP file could not be made: {error}."))?;
    let mut zip = ZipWriter::new(new);
    let could_not = |error: &dyn std::fmt::Display| format!("Packing failed: {error}.");
    let unreadable = |inner: &str, error: &dyn std::fmt::Display| {
        let path = folder.join(inner);
        format!(
            "{} cannot be read, so nothing was sent: {error}.",
            path.display()
        )
    };
    let root = File::open(folder).map_err(|error| unreadable("", &error))?;
    let mut waiting = vec![String::new()];
    let (mut bytes, mut entries) = (0, 0);
    while let Some(inside) = waiting.pop() {
        let list = list(&root, &inside).map_err(|error| unreadable(&inside, &error))?;
        let shown = |inner: &str| match inner {
            "" => name.to_owned(),
            inner => format!("{name}/{inner}"),
        };
        zip.add_directory(shown(&inside), SimpleFileOptions::default())
            .map_err(|error| could_not(&error))?;
        for (own, kind) in list {
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(format!(
                    "The folder holds more than {MAX_ENTRIES} files. Send a part of it."
                ));
            }
            let Ok(own) = own.into_string() else {
                return Err(format!(
                    "A name in {} is not valid text. Rename it first.",
                    folder.join(&inside).display()
                ));
            };
            let path = if inside.is_empty() {
                own
            } else {
                format!("{inside}/{own}")
            };
            if kind == FileType::Directory {
                waiting.push(path);
            } else if kind == FileType::RegularFile {
                may_go_on()?;
                let file = open(&root, &path).map_err(|error| unreadable(&path, &error))?;
                zip.start_file(shown(&path), options(&file))
                    .map_err(|error| could_not(&error))?;
                copy(file, &mut zip, &mut bytes, may_go_on, &|error| {
                    unreadable(&path, error)
                })?;
            }
        }
    }
    let file = zip.finish().map_err(|error| could_not(&error))?;
    file.sync_all().map_err(|error| could_not(&error))
}

/// Opens something in the folder. A link at any step is an error, also one that took the place
/// of a folder since that was listed, so nothing from outside gets in.
fn open_in(root: &File, path: &str, flags: OFlags) -> io::Result<OwnedFd> {
    let path = if path.is_empty() { "." } else { path };
    let flags = flags | OFlags::RDONLY | OFlags::CLOEXEC;
    let within = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
    Ok(openat2(root, path, flags, Mode::empty(), within)?)
}

fn list(root: &File, folder: &str) -> io::Result<Vec<(CString, FileType)>> {
    let folder = open_in(root, folder, OFlags::DIRECTORY)?;
    let mut found = Vec::new();
    for entry in Dir::read_from(&folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        // Some file systems do not tell the kind in the list.
        let kind = match entry.file_type() {
            FileType::Unknown => {
                let stat = statat(&folder, name, AtFlags::SYMLINK_NOFOLLOW)?;
                FileType::from_raw_mode(stat.st_mode)
            }
            kind => kind,
        };
        found.push((name.to_owned(), kind));
    }
    Ok(found)
}

/// Never waits for a pipe that took the place of a file.
fn open(root: &File, path: &str) -> io::Result<File> {
    let file = File::from(open_in(root, path, OFlags::NONBLOCK)?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::other("it is no file any more"))
    }
}

/// Without compression: photos, videos and documents hardly get smaller.
fn options(file: &File) -> SimpleFileOptions {
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let changed = file.metadata().and_then(|meta| meta.modified()).ok();
    let time = changed.map(DateTime::<Local>::from).and_then(|time| {
        zip::DateTime::from_date_and_time(
            u16::try_from(time.year()).ok()?,
            u8::try_from(time.month()).ok()?,
            u8::try_from(time.day()).ok()?,
            u8::try_from(time.hour()).ok()?,
            u8::try_from(time.minute()).ok()?,
            u8::try_from(time.second()).ok()?,
        )
        .ok()
    });
    options.last_modified_time(time.unwrap_or_default())
}

fn copy(
    mut from: File,
    to: &mut impl Write,
    bytes: &mut u64,
    may_go_on: &dyn Fn() -> Result<(), String>,
    unreadable: &dyn Fn(&io::Error) -> String,
) -> Result<(), String> {
    let mut buffer = vec![0; 1 << 20];
    let mut since = 0;
    loop {
        let count = match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(unreadable(&error)),
        };
        *bytes += count as u64;
        if *bytes > MAX_BYTES {
            return Err("The folder is larger than 4 GB. Send a part of it.".into());
        }
        since += count;
        if since >= 64 << 20 {
            since = 0;
            may_go_on()?;
        }
        to.write_all(&buffer[..count])
            .map_err(|error| format!("Packing failed: {error}."))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_packed_whole_and_without_what_links_lead_to() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Trip");
        std::fs::create_dir_all(folder.join("Day 1/empty")).unwrap();
        std::fs::write(folder.join("Day 1/Straße.txt"), b"left, then right").unwrap();
        std::fs::write(folder.join(".notes"), b"hidden").unwrap();
        std::fs::write(dir.path().join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), folder.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path(), folder.join("up")).unwrap();
        let to = dir.path().join("out.zip");
        pack(&folder, "Trip", &to, &|| Ok(())).unwrap();
        let mut zip = zip::ZipArchive::new(File::open(&to).unwrap()).unwrap();
        let mut names: Vec<_> = zip
            .file_names()
            .map(|name| name.unwrap().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "Trip/",
                "Trip/.notes",
                "Trip/Day 1/",
                "Trip/Day 1/Straße.txt",
                "Trip/Day 1/empty/"
            ]
        );
        let mut text = String::new();
        let mut file = zip.by_name("Trip/Day 1/Straße.txt").unwrap();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "left, then right");
        assert!(file.last_modified().unwrap().year() >= 2024);
    }

    #[test]
    fn a_full_drive_ends_the_packing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"a").unwrap();
        let to = tempfile::tempdir().unwrap();
        let full = || Err("full".to_owned());
        let done = pack(dir.path(), "a", &to.path().join("a.zip"), &full);
        assert_eq!(done, Err("full".into()));
    }

    #[test]
    fn a_folder_that_became_a_link_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Trip");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::create_dir(dir.path().join("private")).unwrap();
        std::fs::write(dir.path().join("private/key"), b"key").unwrap();
        std::fs::write(folder.join("a"), b"a").unwrap();
        // The root is listed before the first file asks, and the folder in it is read later.
        let swap = || {
            std::fs::remove_dir(folder.join("sub")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("private"), folder.join("sub")).unwrap();
            Ok(())
        };
        let done = pack(&folder, "Trip", &dir.path().join("out.zip"), &swap);
        assert!(done.unwrap_err().contains("sub cannot be read"));
    }
}
