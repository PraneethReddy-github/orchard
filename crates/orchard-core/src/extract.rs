//! Copies parts of a device backup into a new folder.

use std::collections::HashMap;
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backup::{MARKER, free_bytes};
use crate::contents::{Contents, ContentsError, Kind, Stored};
use crate::copy::numbered;
use crate::organize::safe_name;
use crate::output::{Output, OutputError, Partial, check_output};
use crate::personal::{self, ATTACHMENTS, Chat, Messages, PersonalKind};
use crate::source::is_safe;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum Wanted {
    /// All of one kind, in formats that other programs read.
    Personal { kind: PersonalKind },
    /// One conversation with its attachments.
    Chat { chat: i64 },
    /// A file, or a folder with everything in it. An empty path means the whole domain.
    Files { domain: String, path: String },
}

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error(transparent)]
    Contents(#[from] ContentsError),
    #[error(transparent)]
    Output(#[from] OutputError),
    #[error("this folder belongs to the backups")]
    InsideBackups,
    #[error("there is not enough room: {needed} bytes are needed, and {free} are free")]
    NoRoom { needed: u64, free: u64 },
}

impl From<io::Error> for ExtractError {
    fn from(error: io::Error) -> Self {
        Self::Output(error.into())
    }
}

#[derive(Default)]
struct Plan {
    texts: Vec<(String, String)>,
    files: Vec<(String, Stored)>,
    /// What the backup should hold and does not.
    missing: u64,
    taken: HashMap<String, u32>,
}

impl Plan {
    /// A name that nothing else has, also on drives that take upper and lower case as the same.
    fn free(&mut self, target: &str) -> String {
        let mut name = target.to_owned();
        loop {
            let next = self.taken.entry(name.to_lowercase()).or_insert(0);
            *next += 1;
            if *next == 1 {
                return name;
            }
            name = numbered(target, *next);
        }
    }

    fn text(&mut self, target: &str, text: String) {
        let target = self.free(target);
        self.texts.push((target, text));
    }

    fn file(&mut self, target: &str, stored: Option<Stored>) {
        match stored.filter(|stored| stored.kind == Kind::File && is_safe(target)) {
            Some(stored) => {
                let target = self.free(target);
                self.files.push((target, stored));
            }
            None => self.missing += 1,
        }
    }

    fn chat(
        &mut self,
        contents: &Contents,
        messages: &Messages,
        chat: &Chat,
    ) -> Result<(), ContentsError> {
        let mut found = messages.messages(chat.id, 0, usize::MAX)?;
        found.reverse();
        let title = if chat.name.is_empty() {
            chat.members.join(", ")
        } else {
            chat.name.clone()
        };
        let title: String = title.chars().take(80).collect();
        let title = self.free(&safe_name(&title));
        self.text(&format!("{title}.csv"), personal::messages_csv(&found));
        for attachment in found.iter().flat_map(|message| &message.attachments) {
            let stored = match &attachment.path {
                Some(path) => contents.find(ATTACHMENTS, path)?,
                None => None,
            };
            let name = safe_name(&attachment.name);
            self.file(&format!("{title} attachments/{name}"), stored);
        }
        Ok(())
    }
}

fn plan(contents: &Contents, wanted: &Wanted) -> Result<Plan, ContentsError> {
    let mut plan = Plan::default();
    match wanted {
        Wanted::Personal { kind } => match kind {
            PersonalKind::Contacts => {
                let contacts = personal::contacts(contents)?;
                plan.text("Contacts.vcf", personal::vcard(&contacts));
                plan.text("Contacts.csv", personal::contacts_csv(&contacts));
            }
            PersonalKind::Events => {
                let events = personal::events(contents)?;
                plan.text("Calendar.ics", personal::icalendar(&events));
            }
            PersonalKind::Calls => {
                let calls = personal::calls(contents)?;
                plan.text("Calls.csv", personal::calls_csv(&calls));
            }
            PersonalKind::Messages => {
                let messages = Messages::open(contents)?;
                for chat in messages.chats()? {
                    plan.chat(contents, &messages, &chat)?;
                }
            }
            PersonalKind::Memos => {
                for memo in personal::memos(contents)? {
                    let extension = memo.path.rsplit_once('.').map_or("m4a", |(_, e)| e);
                    let title = memo.title.strip_suffix(&format!(".{extension}"));
                    let title = title.unwrap_or(&memo.title);
                    let target = safe_name(&format!("{title}.{extension}"));
                    plan.file(&target, contents.find(&memo.domain, &memo.path)?);
                }
            }
            PersonalKind::Notes => {
                for note in personal::notes(contents)? {
                    let title: String = note.title.chars().take(80).collect();
                    let name = safe_name(&format!("{title}.txt"));
                    match note.text {
                        Some(text) if note.folder.is_empty() => plan.text(&name, text),
                        Some(text) => {
                            plan.text(&format!("{}/{name}", safe_name(&note.folder)), text);
                        }
                        None => plan.missing += 1,
                    }
                }
            }
        },
        Wanted::Chat { chat } => {
            let messages = Messages::open(contents)?;
            let chats = messages.chats()?;
            let chat = chats.iter().find(|c| c.id == *chat);
            let chat = chat.ok_or_else(|| ContentsError::Missing("this conversation".into()))?;
            plan.chat(contents, &messages, chat)?;
        }
        Wanted::Files { domain, path } => {
            let stored = match path.as_str() {
                "" => None,
                path => contents.find(domain, path)?,
            };
            // Without the folders above the wanted one.
            let above = path.rfind('/').map_or(0, |at| at + 1);
            match stored {
                Some(stored) if stored.kind != Kind::Folder => {
                    plan.file(&path[above..], Some(stored));
                }
                _ => {
                    for stored in contents.below(domain, path)? {
                        plan.file(&stored.path[above..], Some(stored.clone()));
                    }
                }
            }
            if plan.files.is_empty() {
                return Err(ContentsError::Missing("a file there".into()));
            }
        }
    }
    Ok(plan)
}

pub struct Extraction {
    plan: Plan,
    folder: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extracted {
    pub files: u64,
    /// Files that the backup lacks or that are damaged, and notes with a password of their own.
    pub missing: u64,
}

impl Extraction {
    /// Finds out what belongs to it, and makes a new folder that only its owner can open.
    pub fn begin(
        contents: &Contents,
        wanted: &Wanted,
        to: &Path,
        name: &str,
    ) -> Result<Self, ExtractError> {
        let to = check_output(to, &[])?;
        let is_backups = |at: &Path| at.join(MARKER).symlink_metadata().is_ok();
        if to.ancestors().any(is_backups) {
            return Err(ExtractError::InsideBackups);
        }
        let plan = plan(contents, wanted)?;
        let texts = plan.texts.iter().map(|(_, text)| text.len() as u64);
        let files = plan.files.iter().map(|(_, stored)| stored.size);
        let needed = texts.chain(files).fold(0, u64::saturating_add);
        let free = free_bytes(&to)?;
        if needed > free {
            return Err(ExtractError::NoRoom { needed, free });
        }
        let name = safe_name(name);
        let mut number = 1;
        let folder = loop {
            let folder = to.join(match number {
                1 => name.clone(),
                number => format!("{name} {number}"),
            });
            match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
                Ok(()) => break folder,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
                Err(error) => return Err(error.into()),
            }
        };
        Ok(Self {
            plan,
            folder,
            bytes: needed,
        })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// What is damaged is left out and counted. If it ends early, finished files stay.
    pub fn run(
        self,
        contents: &Contents,
        progress: &mut dyn FnMut(u64),
        stop: &AtomicBool,
    ) -> Result<Extracted, ExtractError> {
        let output = Output::open(&self.folder, &[])?;
        let mut done = Extracted {
            files: 0,
            missing: self.plan.missing,
        };
        for (target, text) in &self.plan.texts {
            if stop.load(Ordering::Relaxed) {
                return Err(ContentsError::Stopped.into());
            }
            let mut partial = output.partial("")?;
            partial.file.write_all(text.as_bytes())?;
            partial.file.sync_all()?;
            progress(text.len() as u64);
            match place(&output, &partial, target)? {
                true => done.files += 1,
                false => done.missing += 1,
            }
        }
        for (target, stored) in &self.plan.files {
            let mut partial = output.partial("")?;
            let mut to = Counted {
                inner: &mut partial.file,
                progress,
                failed: false,
            };
            match contents.extract(stored, &mut to, stop) {
                Ok(_) => {}
                Err(ContentsError::Damaged(_) | ContentsError::Missing(_)) => {
                    done.missing += 1;
                    continue;
                }
                // One bad spot on the drive with the backup must not cost everything else.
                Err(ContentsError::Io(_)) if !to.failed => {
                    done.missing += 1;
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
            let modified = Duration::from_millis(stored.modified.max(0).unsigned_abs());
            let file = partial.file.try_clone()?.into_std();
            // Not every file system keeps every date.
            let _ = file.set_modified(UNIX_EPOCH + modified);
            file.sync_all()?;
            match place(&output, &partial, target)? {
                true => done.files += 1,
                false => done.missing += 1,
            }
        }
        Ok(done)
    }
}

/// Gives a file its name, or a similar one if its drive does not take that. Tells whether it
/// got one.
fn place(output: &Output, partial: &Partial, target: &str) -> Result<bool, OutputError> {
    match output.publish(partial, target) {
        Err(OutputError::Unusable(error)) if is_about_the_name(&error) => {}
        done => return done.map(|()| true),
    }
    let parts: Vec<String> = target.split('/').map(safe_name).collect();
    let safe = parts.join("/");
    for number in 1..1000 {
        let name = match number {
            1 => safe.clone(),
            number => numbered(&safe, number),
        };
        match output.publish(partial, &name) {
            Err(OutputError::Unusable(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(OutputError::Unusable(error)) if is_about_the_name(&error) => return Ok(false),
            done => return done.map(|()| true),
        }
    }
    Ok(false)
}

fn is_about_the_name(error: &io::Error) -> bool {
    use io::ErrorKind::{InvalidFilename, InvalidInput, NotADirectory};
    matches!(error.kind(), InvalidFilename | InvalidInput | NotADirectory)
}

struct Counted<'a, W> {
    inner: &'a mut W,
    progress: &'a mut dyn FnMut(u64),
    failed: bool,
}

impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(data);
        match &written {
            Ok(count) => (self.progress)(*count as u64),
            Err(error) => self.failed = error.kind() != io::ErrorKind::Interrupted,
        }
        written
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::contents::fixture::write;
    use crate::personal::fixture::files;

    static GO: AtomicBool = AtomicBool::new(false);

    struct Place {
        base: tempfile::TempDir,
        contents: Contents,
    }

    impl Place {
        fn new(files: &[(&str, &str, Vec<u8>)]) -> Self {
            let base = tempfile::tempdir().unwrap();
            write(&base.path().join("backup"), files, Some("secret"));
            std::fs::create_dir(base.path().join("out")).unwrap();
            let contents = Contents::open(&base.path().join("backup"), Some("secret")).unwrap();
            Self { base, contents }
        }

        fn out(&self) -> PathBuf {
            self.base.path().join("out")
        }

        fn begin(&self, wanted: &Wanted) -> Result<Extraction, ExtractError> {
            Extraction::begin(&self.contents, wanted, &self.out(), "Phone")
        }

        fn extract(&self, wanted: Wanted) -> (PathBuf, Extracted) {
            let extraction = self.begin(&wanted).unwrap();
            let folder = extraction.folder().to_owned();
            let (mut seen, bytes) = (0, extraction.bytes);
            let done = extraction.run(&self.contents, &mut |n| seen += n, &GO);
            assert_eq!(seen, bytes);
            (folder, done.unwrap())
        }
    }

    fn all_of(kind: PersonalKind) -> Wanted {
        Wanted::Personal { kind }
    }

    fn in_domain(domain: &str, path: &str) -> Wanted {
        Wanted::Files {
            domain: domain.into(),
            path: path.into(),
        }
    }

    #[test]
    fn every_kind_arrives_in_a_folder_of_its_own() {
        let place = Place::new(&files());
        for (kind, expected, missing) in [
            (
                PersonalKind::Contacts,
                &["Contacts.vcf", "Contacts.csv"][..],
                0,
            ),
            (PersonalKind::Events, &["Calendar.ics"], 0),
            (PersonalKind::Calls, &["Calls.csv"], 0),
            (
                PersonalKind::Messages,
                &[
                    "Boat crew.csv",
                    "Boat crew attachments/pier.jpg",
                    "+33600000001.csv",
                ],
                0,
            ),
            (PersonalKind::Memos, &["Waves.m4a"], 0),
            (PersonalKind::Notes, &["Trips/Packing.txt"], 1),
        ] {
            let (folder, done) = place.extract(all_of(kind));
            let mode = folder.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            for name in expected {
                assert!(folder.join(name).is_file(), "{name} in {folder:?}");
            }
            assert_eq!((done.files, done.missing), (expected.len() as u64, missing));
        }
        let (folder, _) = place.extract(Wanted::Chat { chat: 1 });
        assert!(folder.ends_with("Phone 7"));
        let text = std::fs::read_to_string(folder.join("+33600000001.csv")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[1].contains("pier") && lines[2].contains(",me,"),
            "{text}"
        );
    }

    #[test]
    fn folders_and_single_files_keep_their_names_and_dates() {
        let place = Place::new(&[
            ("AppDomain-a", "Documents/x/one.txt", b"1".to_vec()),
            ("AppDomain-a", "Documents/x/ONE.txt", b"2".to_vec()),
            ("AppDomain-a", "Documents/x/deep/two.txt", b"3".to_vec()),
            (
                "AppDomain-a",
                "Documents/x../../../../escaped.txt",
                b"4".to_vec(),
            ),
        ]);
        let (folder, done) = place.extract(in_domain("AppDomain-a", "Documents/x"));
        assert_eq!(done.files, 3);
        assert_eq!(std::fs::read(folder.join("x/deep/two.txt")).unwrap(), b"3");
        // Some drives take both as the same name.
        assert_eq!(std::fs::read(folder.join("x/ONE.txt")).unwrap(), b"2");
        let modified = folder.join("x/one (2).txt").metadata().unwrap().modified();
        let modified = modified.unwrap().duration_since(UNIX_EPOCH).unwrap();
        assert_eq!(modified.as_secs(), 1_700_000_000);

        // A path that leads out is refused, and the others arrive.
        let extraction = place.begin(&in_domain("AppDomain-a", "")).unwrap();
        let done = extraction.run(&place.contents, &mut |_| {}, &GO).unwrap();
        assert_eq!((done.files, done.missing), (3, 1));
        assert!(!place.base.path().join("escaped.txt").exists());

        let (folder, _) = place.extract(in_domain("AppDomain-a", "Documents/x/one.txt"));
        assert_eq!(std::fs::read(folder.join("one.txt")).unwrap(), b"1");
        assert!(place.begin(&in_domain("AppDomain-b", "")).is_err());
    }

    #[test]
    fn names_that_a_drive_refuses_are_changed_and_unreadable_files_are_left_out() {
        let long = format!("Documents/{}.txt", "n".repeat(300));
        let place = Place::new(&[
            ("AppDomain-a", &long, b"1".to_vec()),
            ("AppDomain-a", "Documents/good.txt", b"2".to_vec()),
            ("AppDomain-a", "Documents/unreadable.txt", b"3".to_vec()),
        ]);
        // Reading a folder fails like a bad spot on a drive does.
        let id = |path: &str| {
            let stored = place.contents.find("AppDomain-a", path).unwrap();
            stored.unwrap().id().to_owned()
        };
        let id = id("Documents/unreadable.txt");
        let file = place.base.path().join("backup").join(&id[..2]).join(&id);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let wanted = in_domain("AppDomain-a", "Documents");
        let extraction = place.begin(&wanted).unwrap();
        let folder = extraction.folder().join("Documents");
        let done = extraction.run(&place.contents, &mut |_| {}, &GO).unwrap();
        assert_eq!((done.files, done.missing), (2, 1));
        let names = std::fs::read_dir(folder).unwrap();
        let names: Vec<_> = names.map(|e| e.unwrap().file_name()).collect();
        assert!(names.iter().any(|n| n.len() > 100), "{names:?}");
    }

    #[test]
    fn nothing_is_written_into_backups_or_archives_or_after_a_stop() {
        let place = Place::new(&files());
        std::fs::write(place.out().join(MARKER), "").unwrap();
        let wanted = all_of(PersonalKind::Calls);
        let refused = place.begin(&wanted);
        assert!(matches!(refused, Err(ExtractError::InsideBackups)));
        std::fs::remove_file(place.out().join(MARKER)).unwrap();
        std::fs::create_dir(place.out().join(".orchard")).unwrap();
        assert!(matches!(place.begin(&wanted), Err(ExtractError::Output(_))));
        std::fs::remove_dir(place.out().join(".orchard")).unwrap();
        let extraction = place.begin(&wanted).unwrap();
        let folder = extraction.folder().to_owned();
        let stopped = extraction.run(&place.contents, &mut |_| {}, &AtomicBool::new(true));
        assert!(matches!(
            stopped,
            Err(ExtractError::Contents(ContentsError::Stopped))
        ));
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
    }
}
