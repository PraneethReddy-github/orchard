//! Checks an archive against the evidence stored next to its files, without a
//! device, the service or a network.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::archive::{Archive, ArchiveError};
use crate::copy::{CopyError, hash_existing};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Compares sizes only. Cannot notice changed contents.
    Size,
    /// Reads every file and compares its SHA-256.
    Hash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    Missing,
    /// Another size, or in a full check other contents.
    Changed,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub path: String,
    pub problem: Problem,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Checked {
    /// Files whose contents were read and match.
    pub verified: u64,
    /// Files that were only compared by size.
    pub size_matches: u64,
    pub bytes: u64,
    pub problems: Vec<Finding>,
    /// Damaged lines in the evidence. Files they described were not checked.
    pub lost_records: u64,
}

impl Checked {
    /// An archive without any evidence proves nothing, so it is not sound either.
    pub fn is_sound(&self) -> bool {
        self.verified + self.size_matches > 0 && self.problems.is_empty() && self.lost_records == 0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error(transparent)]
    Archive(#[from] ArchiveError),
    #[error("the evidence of this archive cannot be read: {0}")]
    Evidence(io::Error),
    /// The rest was not checked, so there is no result.
    #[error("stopped before every file was checked")]
    Stopped,
}

pub fn verify(
    folder: &Path,
    depth: Depth,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Checked, VerifyError> {
    let archive = Archive::read_only(folder)?;
    let (records, lost) = archive.evidence().map_err(VerifyError::Evidence)?;
    // A file that was imported twice is described by its last record.
    let files: BTreeMap<_, _> = records.into_iter().map(|r| (r.path.clone(), r)).collect();
    let mut checked = Checked {
        lost_records: lost,
        ..Checked::default()
    };
    for (index, record) in files.values().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(VerifyError::Stopped);
        }
        progress(index, files.len());
        let found = match depth {
            Depth::Hash => hash_existing(&archive, &record.path, record.size, stop)
                .map(|hash| hash.as_deref() == Some(record.sha256.as_str())),
            Depth::Size => archive
                .root()
                .symlink_metadata(&record.path)
                .map(|meta| meta.is_file() && meta.len() == record.size)
                .map_err(CopyError::Destination),
        };
        let (problem, detail) = match found {
            Ok(true) => {
                checked.bytes += record.size;
                match depth {
                    Depth::Hash => checked.verified += 1,
                    Depth::Size => checked.size_matches += 1,
                }
                continue;
            }
            Ok(false) => (Problem::Changed, None),
            Err(CopyError::Stopped) => return Err(VerifyError::Stopped),
            Err(CopyError::Destination(e)) if e.kind() == io::ErrorKind::NotFound => {
                (Problem::Missing, None)
            }
            Err(CopyError::Destination(error)) => (Problem::Unreadable, Some(error.to_string())),
            Err(error) => (Problem::Unreadable, Some(error.to_string())),
        };
        checked.problems.push(Finding {
            path: record.path.clone(),
            problem,
            detail,
        });
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::Evidence;

    static NEVER: AtomicBool = AtomicBool::new(false);
    const MANIFEST: &str = ".orchard/manifest.jsonl";
    /// SHA-256 of "hello".
    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn archive(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::create(dir.path(), "a").unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), "hello").unwrap();
            archive.record(&evidence(name)).unwrap();
        }
        dir
    }

    fn evidence(path: &str) -> Evidence {
        Evidence {
            path: path.into(),
            source: format!("DCIM/{path}"),
            size: 5,
            modified_ns: 0,
            sha256: HELLO.into(),
            verified: 0,
        }
    }

    fn check(dir: &tempfile::TempDir, depth: Depth) -> Checked {
        verify(dir.path(), depth, &NEVER, &mut |_, _| {}).unwrap()
    }

    #[test]
    fn a_record_that_was_cut_off_and_written_again_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        drop(Archive::create(dir.path(), "a").unwrap());
        std::fs::write(dir.path().join("a"), "hello").unwrap();
        let record = format!(
            r#"{{"path":"a","source":"a","size":5,"modified_ns":1,"sha256":"{HELLO}","verified":1}}"#
        );
        let manifest = dir.path().join(MANIFEST);
        std::fs::write(&manifest, format!("{}\n{record}\n", &record[..30])).unwrap();
        assert!(check(&dir, Depth::Hash).is_sound());
        std::fs::write(&manifest, format!("{{\"path\":\"b\",\n{record}\n")).unwrap();
        assert_eq!(check(&dir, Depth::Hash).lost_records, 1);
        let mut endless = vec![b'x'; 200_000];
        endless.extend(format!("\n{record}\n").as_bytes());
        std::fs::write(&manifest, endless).unwrap();
        assert!(!check(&dir, Depth::Hash).is_sound());
    }

    #[test]
    fn an_untouched_archive_is_sound() {
        let dir = archive(&["a", "b"]);
        let full = check(&dir, Depth::Hash);
        assert!(full.is_sound());
        assert_eq!((full.verified, full.size_matches, full.bytes), (2, 0, 10));
        let quick = check(&dir, Depth::Size);
        assert_eq!((quick.verified, quick.size_matches), (0, 2));
    }

    #[test]
    fn damage_is_named_and_a_quick_check_does_not_hide_its_limits() {
        let dir = archive(&["gone", "resized", "same size", "fine"]);
        std::fs::remove_file(dir.path().join("gone")).unwrap();
        std::fs::write(dir.path().join("resized"), "hello!").unwrap();
        std::fs::write(dir.path().join("same size"), "jello").unwrap();
        let full = check(&dir, Depth::Hash);
        let found: Vec<_> = full
            .problems
            .iter()
            .map(|f| (f.path.as_str(), f.problem))
            .collect();
        assert_eq!(
            found,
            [
                ("gone", Problem::Missing),
                ("resized", Problem::Changed),
                ("same size", Problem::Changed)
            ]
        );
        assert!(!full.is_sound());
        assert_eq!(check(&dir, Depth::Size).problems.len(), 2);
    }

    #[test]
    fn an_interrupted_last_record_does_not_spoil_the_next_one() {
        let dir = archive(&["a"]);
        let manifest = dir.path().join(MANIFEST);
        let mut text = std::fs::read(&manifest).unwrap();
        text.extend(br#"{"path":"b","sou"#);
        std::fs::write(&manifest, text).unwrap();
        assert_eq!(check(&dir, Depth::Hash).lost_records, 1);
        std::fs::write(dir.path().join("c"), "hello").unwrap();
        let archive = Archive::open(dir.path(), "a").unwrap();
        archive.record(&evidence("c")).unwrap();
        assert_eq!(check(&dir, Depth::Hash).verified, 2);
    }

    #[test]
    fn an_archive_without_evidence_is_not_called_sound() {
        let dir = archive(&[]);
        assert!(!check(&dir, Depth::Hash).is_sound());
        let plain = tempfile::tempdir().unwrap();
        assert!(matches!(
            verify(plain.path(), Depth::Hash, &NEVER, &mut |_, _| {}),
            Err(VerifyError::Archive(ArchiveError::NotAnArchive))
        ));
    }

    #[test]
    fn evidence_cannot_point_outside_the_archive() {
        let dir = archive(&["a"]);
        let archive = Archive::open(dir.path(), "a").unwrap();
        archive.record(&evidence("../../etc/hostname")).unwrap();
        let checked = check(&dir, Depth::Hash);
        assert_eq!(checked.problems[0].problem, Problem::Unreadable);
    }
}
