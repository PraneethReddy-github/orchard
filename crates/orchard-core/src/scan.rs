//! Finds everything on a device that an import could copy.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::source::{Source, SourceError, is_safe};

/// Where iOS keeps camera files and edited versions.
pub const ROOTS: [&str; 2] = ["DCIM", "PhotoData/Mutations"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: String,
    pub size: u64,
    pub modified_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub files: Vec<Found>,
    /// Entries that exist but could not be examined. While any remain, the scan
    /// says nothing about what is missing from the device.
    pub unread: Vec<Unread>,
}

impl Scan {
    pub fn is_complete(&self) -> bool {
        self.unread.is_empty()
    }
}

/// Fails only when the session ends. Everything else is reported per entry.
pub fn scan(
    source: &mut dyn Source,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize),
) -> Result<Scan, SourceError> {
    let mut result = Scan::default();
    let mut folders: Vec<(String, bool)> = ROOTS
        .iter()
        .rev()
        .map(|r| ((*r).to_owned(), true))
        .collect();
    while let Some((folder, is_root)) = folders.pop() {
        let names = match source.list(&folder) {
            Ok(names) => names,
            Err(error) if error.ends_session() => return Err(error),
            // Only the edits folder may be absent. A device always has a camera folder,
            // so its absence means that the media area is not readable.
            Err(SourceError::NotFound) if is_root && folder != ROOTS[0] => continue,
            Err(error) => {
                result.unread.push(Unread {
                    path: folder,
                    reason: error.to_string(),
                });
                continue;
            }
        };
        for name in names {
            if stop.load(Ordering::Relaxed) {
                return Ok(stopped(result, folder));
            }
            let path = format!("{folder}/{name}");
            let looked_up = if name.contains('/') || !is_safe(&path) {
                Err(SourceError::Denied)
            } else {
                source.stat(&path)
            };
            match looked_up {
                Ok(meta) if meta.is_dir => folders.push((path, false)),
                Ok(meta) => {
                    result.files.push(Found {
                        path,
                        size: meta.size,
                        modified_ns: meta.modified_ns,
                    });
                    if result.files.len().is_multiple_of(100) {
                        progress(result.files.len());
                    }
                }
                Err(error) if error.ends_session() => return Err(error),
                // Deleted on the device since it was listed.
                Err(SourceError::NotFound) => {}
                Err(error) => result.unread.push(Unread {
                    path,
                    reason: error.to_string(),
                }),
            }
        }
    }
    progress(result.files.len());
    result.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}

fn stopped(mut result: Scan, folder: String) -> Scan {
    result.unread.push(Unread {
        path: folder,
        reason: "stopped".into(),
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::FolderSource;
    use std::fs;
    use std::path::Path;

    static GO: AtomicBool = AtomicBool::new(false);

    fn write(root: &Path, path: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    fn run(root: &Path) -> Scan {
        scan(&mut FolderSource::new(root), &GO, &mut |_| {}).unwrap()
    }

    #[test]
    fn originals_and_edits_are_found_and_thumbnails_are_not() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "DCIM/100APPLE/IMG_0001.HEIC");
        write(
            dir.path(),
            "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic",
        );
        write(dir.path(), "PhotoData/Thumbnails/V2/x.jpg");
        let scan = run(dir.path());
        assert!(scan.is_complete());
        assert_eq!(scan.files.len(), 2);
    }

    #[test]
    fn an_unreadable_device_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!run(dir.path()).is_complete());
        fs::create_dir(dir.path().join("DCIM")).unwrap();
        assert!(run(dir.path()).is_complete());
    }

    #[test]
    fn links_are_reported_and_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "DCIM/100APPLE/IMG_0001.JPG");
        std::os::unix::fs::symlink("/etc", dir.path().join("DCIM/link")).unwrap();
        let scan = run(dir.path());
        assert_eq!(scan.files.len(), 1);
        assert_eq!(scan.unread[0].path, "DCIM/link");
    }
}
