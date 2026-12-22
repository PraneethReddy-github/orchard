//! A date-based view of an archive, as copies in a folder of the user's choice.
//!
//! Nothing here writes into the archive. The originals are only read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Datelike, Local, NaiveDateTime, Timelike};
use sha2::{Digest, Sha256};

use crate::copy::{CopyError, feed, hash_in, hex, numbered};
use crate::media::{Format, Part, format, group, is_raw};
use crate::output::{Output, OutputError, check_output};

const MAX_NAME: usize = 200;
const MAX_TEMPLATE: usize = 512;
/// Fields that come from files are cut to this, so that a counter always fits.
const MAX_FIELD: usize = 100;
const MAX_COUNTER: u32 = 9999;
/// Folder for what has no capture time.
const UNDATED: &str = "undated";
const BUFFER: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// The time zone of this computer.
    Local,
    Utc,
}

impl Zone {
    fn wall_clock(self, millis: i64) -> Option<NaiveDateTime> {
        let utc = DateTime::from_timestamp_millis(millis)?;
        Some(match self {
            Self::Local => utc.with_timezone(&Local).naive_local(),
            Self::Utc => utc.naive_utc(),
        })
    }
}

/// The offsets in the messages are character positions of the template text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    #[error("the template is empty")]
    Empty,
    #[error("the template is longer than {MAX_TEMPLATE} bytes")]
    TooLong,
    #[error("`{{` at {0} is never closed")]
    Unclosed(usize),
    #[error("`}}` at {0} has no `{{` before it")]
    Stray(usize),
    #[error("unknown field `{name}` at {at}")]
    Unknown { name: String, at: usize },
    #[error("a folder or file name is empty at {0}")]
    EmptyPart(usize),
    #[error("`.` and `..` cannot be names, at {0}")]
    Dots(usize),
    #[error("a control character or backslash at {0}; use `/` between folders")]
    Control(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Year,
    Month,
    Day,
    Date,
    Time,
    Name,
    Ext,
    Device,
    Kind,
    Counter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Field(Field),
}

/// Folders and file name, such as `{year}/{month}/{date} {name}`.
/// Without `{ext}` the original extension is added. A name that is taken gets
/// ` (2)`, ` (3)` and so on before the extension, or the number in `{counter}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    parts: Vec<Vec<Piece>>,
}

/// What a template can show about one asset. Dates are text already.
#[derive(Clone)]
struct Fields {
    year: String,
    month: String,
    day: String,
    date: String,
    time: String,
    name: String,
    ext: String,
    device: String,
    kind: &'static str,
}

impl Template {
    pub fn parse(text: &str) -> Result<Self, TemplateError> {
        if text.is_empty() {
            return Err(TemplateError::Empty);
        }
        if text.len() > MAX_TEMPLATE {
            return Err(TemplateError::TooLong);
        }
        let mut parts: Vec<Vec<Piece>> = Vec::new();
        let mut current: Vec<Piece> = Vec::new();
        let mut literal = String::new();
        let mut skip_to = 0;
        // Called at the end of every folder or file name.
        let finish = |current: &mut Vec<Piece>, literal: &mut String, at: usize| {
            if !literal.is_empty() {
                current.push(Piece::Text(std::mem::take(literal)));
            }
            match current.as_slice() {
                [] => Err(TemplateError::EmptyPart(at)),
                [Piece::Text(dots)] if dots == "." || dots == ".." => Err(TemplateError::Dots(at)),
                _ => Ok(std::mem::take(current)),
            }
        };
        for (index, (at, c)) in text.char_indices().enumerate() {
            if at < skip_to {
                continue;
            }
            match c {
                '{' => {
                    if !literal.is_empty() {
                        current.push(Piece::Text(std::mem::take(&mut literal)));
                    }
                    let rest = &text[at + 1..];
                    let end = rest.find('}').ok_or(TemplateError::Unclosed(index))?;
                    let name = &rest[..end];
                    let field = match name {
                        "year" => Field::Year,
                        "month" => Field::Month,
                        "day" => Field::Day,
                        "date" => Field::Date,
                        "time" => Field::Time,
                        "name" => Field::Name,
                        "ext" => Field::Ext,
                        "device" => Field::Device,
                        "kind" => Field::Kind,
                        "counter" => Field::Counter,
                        _ if name.contains('{') => return Err(TemplateError::Unclosed(index)),
                        _ => {
                            return Err(TemplateError::Unknown {
                                name: name.into(),
                                at: index,
                            });
                        }
                    };
                    current.push(Piece::Field(field));
                    skip_to = at + end + 2;
                }
                '}' => return Err(TemplateError::Stray(index)),
                '/' => parts.push(finish(&mut current, &mut literal, index)?),
                c if c == '\\' || c.is_control() => return Err(TemplateError::Control(index)),
                c => literal.push(c),
            }
        }
        parts.push(finish(&mut current, &mut literal, text.chars().count())?);
        Ok(Self { parts })
    }

    fn has(&self, field: Field) -> bool {
        self.parts
            .iter()
            .flatten()
            .any(|piece| *piece == Piece::Field(field))
    }

    /// The safe relative path. `marker` goes before the extension, like the counter does.
    fn render(&self, fields: &Fields, counter: u32, marker: &str) -> String {
        let text = |piece: &Piece| match piece {
            Piece::Text(text) => text.clone(),
            Piece::Field(field) => match field {
                Field::Year => fields.year.clone(),
                Field::Month => fields.month.clone(),
                Field::Day => fields.day.clone(),
                Field::Date => fields.date.clone(),
                Field::Time => fields.time.clone(),
                Field::Name => fields.name.clone(),
                Field::Ext => fields.ext.clone(),
                Field::Device => fields.device.clone(),
                Field::Kind => fields.kind.to_owned(),
                Field::Counter => counter.to_string(),
            },
        };
        let (last, folders) = self
            .parts
            .split_last()
            .map_or((&[][..], &[][..]), |(l, f)| (l, f));
        let mut names: Vec<String> = folders
            .iter()
            .map(|part| safe_name(&part.iter().map(text).collect::<String>()))
            .collect();
        let mut suffix = String::new();
        if counter > 1 && !self.has(Field::Counter) {
            suffix = format!(" ({counter})");
        }
        suffix.push_str(marker);
        // The suffix goes before the extension, and neither is ever cut off.
        let ext_at = last.iter().rposition(|p| *p == Piece::Field(Field::Ext));
        let (mut stem, mut tail) = match ext_at {
            Some(at) => (
                last[..at].iter().map(text).collect::<String>(),
                last[at..].iter().map(text).collect::<String>(),
            ),
            None if fields.ext.is_empty() => (last.iter().map(text).collect(), String::new()),
            None => (last.iter().map(text).collect(), format!(".{}", fields.ext)),
        };
        if ext_at.is_some() && stem.ends_with('.') {
            stem.pop();
            tail.insert(0, '.');
        }
        tail.insert_str(0, &suffix);
        names.push(safe_name_parts(&stem, &tail));
        names.join("/")
    }
}

/// Turns any text into one file name that every common file system accepts.
pub fn safe_name(raw: &str) -> String {
    match raw.rfind('.') {
        Some(dot) if dot > 0 && raw.len() - dot <= 16 => safe_name_parts(&raw[..dot], &raw[dot..]),
        _ => safe_name_parts(raw, ""),
    }
}

/// `tail` is kept whole, and `stem` gives way when the name is too long.
fn safe_name_parts(stem: &str, tail: &str) -> String {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    // Direction marks and invisible characters can disguise an extension.
    let invisible = |c: char| {
        matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
        )
    };
    let clean = |text: &str| -> String {
        text.chars()
            .filter(|c| !invisible(*c))
            .map(|c| match c {
                '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
                c if c.is_control() => '_',
                c => c,
            })
            .collect()
    };
    let cut = |text: &str, most: usize| {
        let mut keep = text.len().min(most);
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        text[..keep].to_owned()
    };
    let tail = cut(clean(tail).trim_end_matches(['.', ' ']), MAX_NAME / 2);
    let mut stem = clean(stem).trim_start_matches(['.', ' ']).to_owned();
    stem = cut(&stem, MAX_NAME - tail.len());
    stem.truncate(stem.trim_end_matches(['.', ' ']).len());
    // A name that is nothing or only dots, or only an extension, gets a plain one.
    if stem.is_empty() {
        stem = "file".into();
    }
    let mut name = stem + &tail;
    let first = name.split('.').next().unwrap_or_default().to_uppercase();
    if RESERVED.contains(&first.as_str()) {
        name.insert(0, '_');
    }
    name
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Where the original is. Only read.
    pub path: PathBuf,
    /// Names whose paths have nothing to do with each other, such as a device.
    pub scope: String,
    /// As on the device. Within a scope, items with the same folder and stem belong
    /// together. Several versions of a file may have the same path.
    pub relative: String,
    pub size: u64,
    /// From the archive's evidence.
    pub sha256: String,
    /// Unix milliseconds. Absent when nobody knows.
    pub taken: Option<i64>,
    pub device: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    New,
    /// Identical contents are already there.
    Present,
    /// No free name was found within a reasonable number of tries.
    NoName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub item: Item,
    /// Relative to the output folder, separated by `/`. Empty for `NoName`.
    pub target: String,
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub output: PathBuf,
    pub entries: Vec<Entry>,
}

/// Decides every name without writing anything. The output folder must exist.
///
/// Items that are not listed in the same call are not known to each other, so plan
/// everything of one archive at once. The result does not depend on the order of `items`.
/// `None` means that it was stopped.
pub fn plan(
    items: &[Item],
    template: &Template,
    zone: Zone,
    output: &Path,
    stop: &AtomicBool,
) -> Result<Option<Plan>, OutputError> {
    let sources: Vec<&Path> = items.iter().map(|i| i.path.as_path()).collect();
    let output = check_output(output, &sources)?;
    let mut scopes: BTreeMap<&str, BTreeMap<&str, Vec<&Item>>> = BTreeMap::new();
    for item in items {
        let paths = scopes.entry(&item.scope).or_default();
        paths.entry(&item.relative).or_default().push(item);
    }
    // The oldest version comes first, so that names stay when a newer one appears.
    for versions in scopes.values_mut().flat_map(BTreeMap::values_mut) {
        versions.sort_by_key(|i| (i.taken, &i.sha256, &i.path));
    }
    let groups = scopes.values().flat_map(|by_path| {
        let groups = group(by_path.keys().copied()).into_iter();
        groups.map(move |(key, parts)| (by_path, key, parts))
    });
    let mut claimed = Claims::new(&output, stop);
    let mut entries = Vec::new();
    for (by_path, key, parts) in groups {
        let members: Vec<(Part, &Item)> = parts
            .iter()
            .flat_map(|(part, path)| by_path[path].iter().map(|item| (*part, *item)))
            .collect();
        let taken = members.iter().find_map(|(_, item)| item.taken);
        let when = taken.and_then(|ms| zone.wall_clock(ms));
        let dated = |text: Option<String>| text.unwrap_or_else(|| UNDATED.into());
        let limit = |text: &str| {
            let mut keep = text.len().min(MAX_FIELD);
            while !text.is_char_boundary(keep) {
                keep -= 1;
            }
            text[..keep].to_owned()
        };
        let fields = Fields {
            year: dated(when.map(|t| format!("{:04}", t.year()))),
            month: dated(when.map(|t| format!("{:02}", t.month()))),
            day: dated(when.map(|t| format!("{:02}", t.day()))),
            date: dated(when.map(|t| format!("{:04}-{:02}-{:02}", t.year(), t.month(), t.day()))),
            time: dated(
                when.map(|t| format!("{:02}-{:02}-{:02}", t.hour(), t.minute(), t.second())),
            ),
            name: limit(key.rsplit('/').next().unwrap_or(&key)),
            ext: String::new(),
            device: limit(&members[0].1.device),
            kind: kind(&parts),
        };
        let named = (1..=MAX_COUNTER).find_map(|counter| {
            let targets = member_names(template, &fields, counter, &members);
            targets
                .iter()
                .zip(&members)
                .map(|(target, (_, item))| claimed.check(target, item))
                .collect::<Option<Vec<_>>>()
        });
        // Comparisons that were cut short decided nothing.
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match named {
            Some(verdicts) => {
                for ((target, status), (_, item)) in verdicts.into_iter().zip(&members) {
                    claimed.take(&target);
                    entries.push(Entry {
                        item: (*item).clone(),
                        target,
                        status,
                    });
                }
            }
            None => entries.extend(members.iter().map(|(_, item)| Entry {
                item: (*item).clone(),
                target: String::new(),
                status: Status::NoName,
            })),
        }
    }
    Ok(Some(Plan { output, entries }))
}

fn kind(parts: &[(Part, &str)]) -> &'static str {
    let original = |p: &&(Part, &str)| p.0 == Part::Original;
    if parts.iter().any(|(part, _)| *part == Part::Motion) {
        "live"
    } else if parts.iter().filter(original).any(|(_, path)| is_raw(path)) {
        "raw"
    } else {
        match parts.iter().find(original).map(|(_, path)| format(path)) {
            Some(Format::Image) => "photo",
            Some(Format::Video) => "video",
            _ => "other",
        }
    }
}

/// One name per member. Members share the stem, so only the extension tells them apart,
/// and edits and repeated extensions get a marker.
fn member_names(
    template: &Template,
    fields: &Fields,
    counter: u32,
    members: &[(Part, &Item)],
) -> Vec<String> {
    let mut seen = HashSet::new();
    members
        .iter()
        .map(|(part, item)| {
            let name = item.relative.rsplit('/').next().unwrap_or_default();
            let ext = name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty());
            let mut fields = fields.clone();
            fields.ext = ext
                .map(|(_, e)| e.chars().take(16).collect())
                .unwrap_or_default();
            let marker = if *part == Part::Edit { " (edited)" } else { "" };
            (1..)
                .map(|n| {
                    let more = if n > 1 {
                        format!(" ({n})")
                    } else {
                        String::new()
                    };
                    template.render(&fields, counter, &format!("{marker}{more}"))
                })
                .find(|path| seen.insert(path.to_lowercase()))
                .unwrap_or_default()
        })
        .collect()
}

/// Names that are spoken for: by earlier items of the plan, or by files on disk.
struct Claims<'a> {
    output: &'a Path,
    stop: &'a AtomicBool,
    planned: HashSet<String>,
    /// Lowercase name to real name, per folder.
    folders: HashMap<String, HashMap<String, String>>,
}

impl<'a> Claims<'a> {
    fn new(output: &'a Path, stop: &'a AtomicBool) -> Self {
        Self {
            output,
            stop,
            planned: HashSet::new(),
            folders: HashMap::new(),
        }
    }

    /// `None` means the name is taken by something else, so the next counter is needed.
    fn check(&mut self, target: &str, item: &Item) -> Option<(String, Status)> {
        if self.planned.contains(&target.to_lowercase()) {
            return None;
        }
        let (folder, name) = target.rsplit_once('/').unwrap_or(("", target));
        let output = self.output;
        let names = self.folders.entry(folder.to_owned()).or_insert_with(|| {
            std::fs::read_dir(output.join(folder))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .map(|real| (real.to_lowercase(), real))
                .collect()
        });
        let Some(real) = names.get(&name.to_lowercase()) else {
            return Some((target.to_owned(), Status::New));
        };
        let real = if folder.is_empty() {
            real.clone()
        } else {
            format!("{folder}/{real}")
        };
        let same = same_file(&self.output.join(&real), item, self.stop);
        if same && !self.planned.contains(&real.to_lowercase()) {
            Some((real, Status::Present))
        } else {
            None
        }
    }

    fn take(&mut self, target: &str) {
        self.planned.insert(target.to_lowercase());
    }
}

fn same_file(path: &Path, item: &Item, stop: &AtomicBool) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == item.size)
        && hash_path(path, stop).is_ok_and(|hash| hash == item.sha256)
}

fn hash_path(path: &Path, stop: &AtomicBool) -> Result<String, CopyError> {
    let mut hash = Sha256::new();
    feed(&mut File::open(path)?, &mut hash, stop)?;
    Ok(hex(&hash.finalize()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Created,
    /// Identical contents were there already. Nothing was written.
    AlreadyPresent,
    /// The original no longer matches the archive's record, so nothing was published.
    Mismatch,
    /// Not started, because of a stop or a problem with the folder.
    NotDone,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub source: PathBuf,
    /// Where it is now, which may be a numbered name.
    pub target: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub entries: Vec<Done>,
    pub stopped: bool,
}

/// Copies what the plan says. A name that is taken since is never replaced:
/// identical contents count as present, anything else gets the next number.
/// `progress` receives bytes done and bytes in total.
pub fn run(
    plan: &Plan,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Report, OutputError> {
    let sources: Vec<&Path> = plan.entries.iter().map(|e| e.item.path.as_path()).collect();
    let out = Output::open(&plan.output, &sources)?;
    // Fails early on a folder that cannot be written.
    drop(out.partial("")?);
    let total: u64 = plan.entries.iter().map(|e| e.item.size).sum();
    let mut done_bytes = 0;
    let mut report = Report::default();
    let mut halted = false;
    for entry in &plan.entries {
        let finished = |outcome, target: &str| Done {
            source: entry.item.path.clone(),
            target: target.to_owned(),
            outcome,
        };
        let stopped = stop.load(Ordering::Relaxed);
        report.stopped |= stopped;
        if halted || stopped {
            report
                .entries
                .push(finished(Outcome::NotDone, &entry.target));
            continue;
        }
        if entry.status == Status::NoName {
            let outcome = Outcome::Failed("no free name was found".into());
            report.entries.push(finished(outcome, ""));
            continue;
        }
        let present = entry.status == Status::Present
            && hash_in(out.dir(), &entry.target, entry.item.size, stop)
                .is_ok_and(|hash| hash.as_deref() == Some(&entry.item.sha256));
        let (outcome, target) = if present {
            (Outcome::AlreadyPresent, entry.target.clone())
        } else {
            let mut bytes = |bytes| progress(done_bytes + bytes, total);
            match copy_one(&out, entry, stop, &mut bytes) {
                Ok(placed) => placed,
                Err(Failure::Stopped) => {
                    report.stopped = true;
                    (Outcome::NotDone, entry.target.clone())
                }
                Err(Failure::Mismatch) => (Outcome::Mismatch, entry.target.clone()),
                Err(Failure::Output(error)) => {
                    // The folder itself is wrong now, so nothing more is written.
                    halted = true;
                    (Outcome::Failed(error.to_string()), entry.target.clone())
                }
                Err(Failure::Io(error)) => {
                    halted = matches!(
                        error.kind(),
                        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                    );
                    let text = if halted {
                        "the drive is full".to_owned()
                    } else {
                        error.to_string()
                    };
                    (Outcome::Failed(text), entry.target.clone())
                }
            }
        };
        done_bytes += entry.item.size;
        progress(done_bytes, total);
        report.entries.push(finished(outcome, &target));
    }
    Ok(report)
}

enum Failure {
    Stopped,
    Mismatch,
    Output(OutputError),
    Io(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<CopyError> for Failure {
    fn from(error: CopyError) -> Self {
        match error {
            CopyError::Stopped => Self::Stopped,
            other => Self::Io(io::Error::other(other.to_string())),
        }
    }
}

impl From<OutputError> for Failure {
    fn from(error: OutputError) -> Self {
        match error {
            OutputError::Unusable(error) => Self::Io(error),
            other => Self::Output(other),
        }
    }
}

fn copy_one(
    out: &Output,
    entry: &Entry,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(Outcome, String), Failure> {
    use std::os::unix::fs::OpenOptionsExt;
    let item = &entry.item;
    // The record says what the file must be. A link, another size or other bytes is not that.
    let meta = std::fs::symlink_metadata(&item.path)?;
    if !meta.is_file() || meta.len() != item.size {
        return Err(Failure::Mismatch);
    }
    let mut from = File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&item.path)?;
    let mut partial = out.partial("")?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; BUFFER];
    let mut written = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(Failure::Stopped);
        }
        let count = from.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        partial.file.write_all(&buffer[..count])?;
        written += count as u64;
        progress(written);
    }
    if written != item.size || hex(&hash.finalize()) != item.sha256 {
        return Err(Failure::Mismatch);
    }
    // Some file systems refuse old dates, which is not worth a failure.
    if let Ok(modified) = meta.modified() {
        let _ = partial.file.try_clone()?.into_std().set_modified(modified);
    }
    partial.file.sync_all()?;
    // What the drive holds must be what was sent.
    let stored = hash_in(out.dir(), &partial.name, item.size, stop)?;
    if stored.as_deref() != Some(item.sha256.as_str()) {
        return Err(Failure::Io(io::Error::other(
            "the drive returned different data than was written",
        )));
    }
    let mut target = entry.target.clone();
    for number in 2.. {
        match out.publish(&partial, &target) {
            Ok(()) => return Ok((Outcome::Created, target)),
            Err(OutputError::Unusable(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        if hash_in(out.dir(), &target, item.size, stop)?.as_deref() == Some(item.sha256.as_str()) {
            return Ok((Outcome::AlreadyPresent, target));
        }
        target = numbered(&entry.target, number);
    }
    unreachable!("numbering never ends")
}

/// A file to compare. The hash is taken from the record, or read when there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicates {
    pub size: u64,
    pub sha256: String,
    /// At least two, sorted.
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
#[error("stopped")]
pub struct Stopped;

/// Groups files with exactly the same contents: by size first, then by the recorded hash.
/// A file is read only when its size is shared and it has no record. Empty files and
/// files that cannot be read are left out. Nothing is deleted or changed.
pub fn exact_duplicates(
    items: &[Candidate],
    stop: &AtomicBool,
) -> Result<Vec<Duplicates>, Stopped> {
    let mut by_size: BTreeMap<u64, Vec<&Candidate>> = BTreeMap::new();
    for file in items.iter().filter(|f| f.size > 0) {
        by_size.entry(file.size).or_default().push(file);
    }
    let mut groups = Vec::new();
    for (size, same_size) in by_size.into_iter().filter(|(_, v)| v.len() > 1) {
        let mut by_hash: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for file in same_size {
            let hash = match &file.sha256 {
                Some(hash) => hash.clone(),
                None => match hash_path(&file.path, stop) {
                    Ok(hash) => hash,
                    Err(CopyError::Stopped) => return Err(Stopped),
                    Err(_) => continue,
                },
            };
            by_hash.entry(hash).or_default().push(file.path.clone());
        }
        for (sha256, mut paths) in by_hash.into_iter().filter(|(_, v)| v.len() > 1) {
            paths.sort();
            groups.push(Duplicates {
                size,
                sha256,
                paths,
            });
        }
    }
    Ok(groups)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::archive::{Archive, Evidence};
    use crate::backup::free_bytes;
    use std::sync::MutexGuard;
    use std::time::{Duration, SystemTime};

    static GO: AtomicBool = AtomicBool::new(false);
    /// 2026-11-20 14:30:05 UTC.
    const NOON: i64 = 1_795_185_005_000;

    pub(crate) fn sha(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    /// For tests that cannot run here. It is loud on purpose.
    pub(crate) fn skipped(test: &str, why: &str) {
        eprintln!("\n!!! SKIPPED {test}: {why}\n");
    }

    pub(crate) fn is_root() -> bool {
        rustix::process::geteuid().is_root()
    }

    /// Names, contents and times of everything below `dir`.
    pub(crate) fn snapshot(dir: &Path) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
        fn walk(dir: &Path, at: &Path, found: &mut BTreeMap<String, (Vec<u8>, SystemTime)>) {
            for entry in std::fs::read_dir(at).unwrap() {
                let path = entry.unwrap().path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let name = path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if meta.is_dir() {
                    found.insert(format!("{name}/"), (Vec::new(), meta.modified().unwrap()));
                    walk(dir, &path, found);
                } else {
                    found.insert(
                        name,
                        (std::fs::read(&path).unwrap(), meta.modified().unwrap()),
                    );
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(dir, dir, &mut found);
        found
    }

    /// An archive with evidence, and the items for it. Modification times are old and distinct.
    pub(crate) fn archive_with(
        files: &[(&str, &[u8], Option<i64>)],
    ) -> (tempfile::TempDir, Vec<Item>) {
        let dir = tempfile::tempdir().unwrap();
        let archive = Archive::create(dir.path(), "a").unwrap();
        let mut items = Vec::new();
        for (index, (relative, bytes, taken)) in files.iter().enumerate() {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + index as u64);
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
            archive
                .record(&Evidence {
                    path: (*relative).into(),
                    source: (*relative).into(),
                    size: bytes.len() as u64,
                    modified_ns: 0,
                    sha256: sha(bytes),
                    verified: 0,
                })
                .unwrap();
            items.push(Item {
                path,
                scope: "phone".into(),
                relative: (*relative).into(),
                size: bytes.len() as u64,
                sha256: sha(bytes),
                taken: *taken,
                device: "iPhone".into(),
            });
        }
        (dir, items)
    }

    fn template(text: &str) -> Template {
        Template::parse(text).unwrap()
    }

    fn plan(
        items: &[Item],
        template: &Template,
        zone: Zone,
        output: &Path,
    ) -> Result<Plan, OutputError> {
        super::plan(items, template, zone, output, &GO).map(|plan| plan.expect("not stopped"))
    }

    #[test]
    fn versions_and_devices_never_hide_each_other() {
        let (_dir, mut items) = archive_with(&[
            ("DCIM/100APPLE/IMG_0001.JPG", &b"old"[..], Some(1000)),
            ("DCIM/101APPLE/IMG_0002.JPG", &b"new"[..], Some(2000)),
            (
                "DCIM/102APPLE/IMG_0003.JPG",
                &b"other phone"[..],
                Some(3000),
            ),
        ]);
        for item in &mut items {
            item.relative = "DCIM/100APPLE/IMG_0001.JPG".into();
        }
        items[2].scope = "tablet".into();
        let out = tempfile::tempdir().unwrap();
        let shown = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        let mut got: Vec<_> = shown
            .entries
            .iter()
            .map(|e| (e.item.sha256.clone(), e.target.as_str()))
            .collect();
        got.sort_by_key(|(_, target)| *target);
        assert_eq!(
            got,
            [
                (sha(b"new"), "IMG_0001 (2).JPG"),
                (sha(b"other phone"), "IMG_0001 (3).JPG"),
                (sha(b"old"), "IMG_0001.JPG"),
            ]
        );
        let stopped = AtomicBool::new(true);
        let none = super::plan(&items, &template("{name}"), Zone::Utc, out.path(), &stopped);
        assert_eq!(none.unwrap(), None);
    }

    fn targets(plan: &Plan) -> Vec<&str> {
        plan.entries.iter().map(|e| e.target.as_str()).collect()
    }

    fn go(plan: &Plan) -> Report {
        run(plan, &GO, &mut |_, _| {}).unwrap()
    }

    #[test]
    fn templates_are_checked_with_positions() {
        use TemplateError::*;
        let bad = |text: &str| Template::parse(text).unwrap_err();
        assert_eq!(bad(""), Empty);
        assert_eq!(bad("{year"), Unclosed(0));
        assert_eq!(bad("a{{year}"), Unclosed(1));
        assert_eq!(bad("a}"), Stray(1));
        assert_eq!(
            bad("{yeer}/x"),
            Unknown {
                name: "yeer".into(),
                at: 0
            }
        );
        assert_eq!(bad("{year}//x"), EmptyPart(7));
        assert_eq!(bad("/x"), EmptyPart(0));
        assert_eq!(bad("x/"), EmptyPart(2));
        assert_eq!(bad("a/../b"), Dots(4));
        assert_eq!(bad("a\\b"), Control(1));
        assert_eq!(bad("a\nb"), Control(1));
        assert_eq!(bad(&"x".repeat(MAX_TEMPLATE + 1)), TooLong);
        assert!(bad("{nope}").to_string().contains("nope"));
        assert!(
            Template::parse(
                "{year}/{month}/{date} {name} {time} {kind} {device} {counter}{day}.{ext}"
            )
            .is_ok()
        );
    }

    #[test]
    fn hostile_names_become_plain_ones() {
        assert_eq!(safe_name("-i.jpg"), "-i.jpg");
        assert_eq!(safe_name("a\nb\0c/d\\e.jpg"), "a_b_c_d_e.jpg");
        assert_eq!(safe_name("..hidden. "), "hidden");
        assert_eq!(safe_name("photo\u{202E}gpj.exe"), "photogpj.exe");
        assert_eq!(safe_name("con.txt"), "_con.txt");
        assert_eq!(safe_name("LPT1"), "_LPT1");
        assert_eq!(safe_name("a:b*c?.jpg"), "a_b_c_.jpg");
        // Characters that reorder text, end lines or hide in tags.
        assert_eq!(
            safe_name("a\u{061C}b\u{2028}c\u{2029}d\u{E0041}e\u{200F}.jpg"),
            "abcde.jpg"
        );
        for nothing in [
            "",
            "..",
            "...",
            ". .",
            " ",
            "\u{202E}",
            "\u{E0041}\u{E0042}",
        ] {
            let name = safe_name(nothing);
            assert!(
                name == "file" || name == "file.jpg",
                "{nothing:?} became {name:?}"
            );
        }
        let long = safe_name(&format!("{}.jpeg", "ü".repeat(300)));
        assert!(long.len() <= MAX_NAME && long.ends_with("ü.jpeg"), "{long}");
        let long = safe_name(&format!("{}.jpeg", "é ".repeat(300)));
        assert!(long.len() <= MAX_NAME && long.ends_with("é.jpeg"), "{long}");
        assert!(safe_name(&"a".repeat(500)).len() <= MAX_NAME);
        assert!(safe_name(&format!("x.{}", "b".repeat(300))).len() <= MAX_NAME);
        // The tail is never cut, however long the front is.
        assert!(safe_name_parts(&"é".repeat(300), " (7).heic").ends_with(" (7).heic"));
    }

    #[test]
    fn related_files_share_a_name_and_collisions_get_numbers() {
        let (dir, items) = archive_with(&[
            ("DCIM/100APPLE/IMG_0001.HEIC", b"still", Some(NOON)),
            ("DCIM/100APPLE/IMG_0001.MOV", b"motion", Some(NOON + 1)),
            ("DCIM/100APPLE/IMG_0001.AAE", b"side", None),
            (
                "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic",
                b"edit",
                None,
            ),
            // The same name on the same day, from another folder, in other capitals.
            ("DCIM/101APPLE/img_0001.heic", b"other", Some(NOON)),
            // The same name in another year.
            (
                "DCIM/102APPLE/IMG_0001.HEIC",
                b"older",
                Some(NOON - 365 * 86_400_000),
            ),
        ]);
        let out = tempfile::tempdir().unwrap();
        let before = snapshot(dir.path());
        let t = template("{year}/{month}/{date} {name}");
        let first = plan(&items, &t, Zone::Utc, out.path()).unwrap();
        let mut again = items.clone();
        again.reverse();
        let reversed = plan(&again, &t, Zone::Utc, out.path()).unwrap();
        let by_source = |p: &Plan| {
            p.entries
                .iter()
                .map(|e| (e.item.relative.clone(), e.target.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            by_source(&first),
            by_source(&reversed),
            "the order of the input does not matter"
        );
        let mut names = targets(&first);
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "2025/11/2025-11-20 IMG_0001.HEIC",
                "2026/11/2026-11-20 IMG_0001 (edited).heic",
                "2026/11/2026-11-20 IMG_0001.AAE",
                "2026/11/2026-11-20 IMG_0001.HEIC",
                "2026/11/2026-11-20 IMG_0001.MOV",
                "2026/11/2026-11-20 img_0001 (2).heic",
            ]
        );
        let report = go(&first);
        assert!(
            report.entries.iter().all(|d| d.outcome == Outcome::Created),
            "{report:?}"
        );
        let made = out.path().join("2026/11/2026-11-20 IMG_0001.MOV");
        assert_eq!(std::fs::read(&made).unwrap(), b"motion");
        assert_eq!(
            made.metadata().unwrap().modified().unwrap(),
            dir.path()
                .join("DCIM/100APPLE/IMG_0001.MOV")
                .metadata()
                .unwrap()
                .modified()
                .unwrap()
        );
        assert!(std::fs::read_dir(out.path()).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".orchard")
        }));
        // Planning and running once more finds everything in place and writes nothing.
        let outside = snapshot(out.path());
        let second = plan(&items, &t, Zone::Utc, out.path()).unwrap();
        assert!(second.entries.iter().all(|e| e.status == Status::Present));
        assert_eq!(targets(&second), targets(&first));
        assert!(
            go(&second)
                .entries
                .iter()
                .all(|d| d.outcome == Outcome::AlreadyPresent)
        );
        assert!(
            go(&first)
                .entries
                .iter()
                .all(|d| d.outcome == Outcome::AlreadyPresent)
        );
        assert_eq!(snapshot(out.path()), outside);
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn the_counter_and_the_edit_marker_go_before_the_extension() {
        let (_dir, items) = archive_with(&[
            ("DCIM/100APPLE/IMG_1.HEIC", b"1", Some(NOON)),
            ("DCIM/101APPLE/IMG_1.HEIC", b"2", Some(NOON)),
            ("DCIM/100APPLE/IMG_1.AAE", b"3", Some(NOON)),
            (
                "PhotoData/Mutations/DCIM/100APPLE/IMG_1/Adjustments/FullSizeRender.heic",
                b"4",
                None,
            ),
        ]);
        let out = tempfile::tempdir().unwrap();
        let p = plan(
            &items,
            &template("{date} {name}.{ext}"),
            Zone::Utc,
            out.path(),
        )
        .unwrap();
        let mut names = targets(&p);
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "2026-11-20 IMG_1 (2).HEIC",
                "2026-11-20 IMG_1 (edited).heic",
                "2026-11-20 IMG_1.AAE",
                "2026-11-20 IMG_1.HEIC"
            ]
        );
        let p = plan(
            &items,
            &template("{name} {counter}{ext}"),
            Zone::Utc,
            out.path(),
        )
        .unwrap();
        assert!(
            targets(&p)
                .iter()
                .all(|n| !n.ends_with(')') && n.contains("IMG_1 ")),
            "{:?}",
            targets(&p)
        );
    }

    #[test]
    fn long_names_do_not_keep_the_planner_busy_and_always_end_in_a_name() {
        let long = "x".repeat(250);
        // Four items with the same name need different folders in the archive.
        let names: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|d| format!("{d}/{long}.JPG"))
            .collect();
        let files: Vec<(&str, &[u8], Option<i64>)> = names
            .iter()
            .map(|n| (n.as_str(), n.as_bytes(), Some(NOON)))
            .collect();
        let (_dir, mut items) = archive_with(&files);
        let out = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        let mut names: Vec<_> = targets(&p).iter().map(|n| n.to_string()).collect();
        assert!(
            names
                .iter()
                .all(|n| n.len() <= MAX_NAME && n.ends_with(".JPG")),
            "{names:?}"
        );
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(p.entries.iter().all(|e| e.status == Status::New));
        // A counter that the template itself puts where it gets cut off finds no name.
        let template_with_counter = template(&format!("{}{{counter}}", "y".repeat(250)));
        items.truncate(2);
        let p = plan(&items, &template_with_counter, Zone::Utc, out.path()).unwrap();
        let statuses: Vec<_> = p.entries.iter().map(|e| e.status).collect();
        assert!(statuses.contains(&Status::NoName), "{statuses:?}");
        let report = go(&p);
        assert!(
            report
                .entries
                .iter()
                .any(|d| matches!(&d.outcome, Outcome::Failed(t) if t.contains("no free name")))
        );
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_different_file_in_the_way_is_never_replaced() {
        let (_dir, items) = archive_with(&[("a/IMG_1.JPG", b"mine", Some(NOON))]);
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("IMG_1.JPG"), b"theirs").unwrap();
        // On file systems that ignore case the same would happen with this name.
        std::fs::write(out.path().join("img_1 (2).jpg"), b"theirs too").unwrap();
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        assert_eq!(targets(&p), ["IMG_1 (3).JPG"]);
        // Someone creates the planned name after planning: the run takes the next number.
        std::fs::write(out.path().join("IMG_1 (3).JPG"), b"late").unwrap();
        let report = go(&p);
        assert_eq!(report.entries[0].target, "IMG_1 (3) (2).JPG");
        assert_eq!(
            std::fs::read(out.path().join("IMG_1 (3).JPG")).unwrap(),
            b"late"
        );
        assert_eq!(
            std::fs::read(out.path().join("IMG_1.JPG")).unwrap(),
            b"theirs"
        );
        assert_eq!(
            std::fs::read(out.path().join("IMG_1 (3) (2).JPG")).unwrap(),
            b"mine"
        );
    }

    /// Runs one test again with another time zone, which is read from the environment.
    fn in_zone(zone: &str, test: &str) -> bool {
        if std::env::var_os("ORCHARD_ZONE").is_some() {
            return true;
        }
        let done = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env("TZ", zone)
            .env("ORCHARD_ZONE", zone)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stdout)
        );
        false
    }

    #[test]
    fn utc_gives_the_date_of_greenwich_and_undated_items_their_own_name() {
        let (_dir, items) = archive_with(&[
            ("a/IMG_1.JPG", b"x", Some(NOON + 9 * 3_600_000)),
            ("a/IMG_2.JPG", b"y", None),
        ]);
        let out = tempfile::tempdir().unwrap();
        let t = template("{date} {time} {day}.{month}.{year} {name}");
        let p = plan(&items, &t, Zone::Utc, out.path()).unwrap();
        assert_eq!(
            p.entries[0].target,
            "2026-11-20 23-30-05 20.11.2026 IMG_1.JPG"
        );
        assert!(
            p.entries[1]
                .target
                .starts_with("undated undated undated.undated.undated")
        );
    }

    #[test]
    fn the_zone_of_the_computer_moves_the_date_and_keeps_the_hour_that_happens_twice_apart() {
        if !in_zone(
            "Asia/Kolkata",
            "organize::tests::the_zone_of_the_computer_moves_the_date_and_keeps_the_hour_that_happens_twice_apart",
        ) {
            return;
        }
        let zone = std::env::var("ORCHARD_ZONE").unwrap();
        let out = tempfile::tempdir().unwrap();
        let t = template("{date} {time}");
        if zone == "Asia/Kolkata" {
            // 23:30 in Greenwich is 05:00 the next day at +5:30.
            let (_dir, items) = archive_with(&[("a/A.JPG", b"1", Some(NOON + 9 * 3_600_000))]);
            let p = plan(&items, &t, Zone::Local, out.path()).unwrap();
            assert_eq!(targets(&p), ["2026-11-21 05-00-05.JPG"]);
            // The same test again, in a zone with summer time.
            let done = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "organize::tests::the_zone_of_the_computer_moves_the_date_and_keeps_the_hour_that_happens_twice_apart"])
                .env("TZ", "Europe/Berlin")
                .env("ORCHARD_ZONE", "Europe/Berlin")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{}",
                String::from_utf8_lossy(&done.stdout)
            );
            return;
        }
        // 2026-10-25: 02:30 comes at 00:30 UTC and again at 01:30 UTC. 2026-03-29: 02:00 never comes.
        let (_dir, items) = archive_with(&[
            ("a/A.JPG", b"1", Some(1_792_888_200_000)),
            ("a/B.JPG", b"2", Some(1_792_891_800_000)),
            ("b/C.JPG", b"3", Some(1_774_745_940_000)),
            ("b/D.JPG", b"4", Some(1_774_746_060_000)),
        ]);
        let p = plan(&items, &t, Zone::Local, out.path()).unwrap();
        assert_eq!(
            targets(&p),
            [
                "2026-10-25 02-30-00.JPG",
                "2026-10-25 02-30-00 (2).JPG",
                "2026-03-29 01-59-00.JPG",
                "2026-03-29 03-01-00.JPG"
            ]
        );
    }

    #[test]
    fn contents_that_do_not_match_the_record_are_not_published() {
        let (dir, items) = archive_with(&[
            ("a/IMG_1.JPG", b"good", Some(NOON)),
            ("a/IMG_2.JPG", b"fine", Some(NOON)),
        ]);
        std::fs::write(dir.path().join("a/IMG_1.JPG"), b"evil").unwrap();
        let out = tempfile::tempdir().unwrap();
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        let report = go(&p);
        assert_eq!(report.entries[0].outcome, Outcome::Mismatch);
        assert_eq!(report.entries[1].outcome, Outcome::Created);
        assert_eq!(files(out.path()), ["IMG_2.JPG"]);
        // A file that was replaced by a link to something else is not copied either.
        std::fs::remove_file(dir.path().join("a/IMG_2.JPG")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("a/IMG_1.JPG"),
            dir.path().join("a/IMG_2.JPG"),
        )
        .unwrap();
        std::fs::remove_file(out.path().join("IMG_2.JPG")).unwrap();
        assert_eq!(go(&p).entries[1].outcome, Outcome::Mismatch);
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_stop_in_the_middle_leaves_no_partial_file() {
        let big = vec![7u8; 6 << 20];
        let (_dir, items) = archive_with(&[
            ("a/IMG_1.JPG", &big, Some(NOON)),
            ("a/IMG_2.JPG", b"x", Some(NOON)),
        ]);
        let out = tempfile::tempdir().unwrap();
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        let stop = AtomicBool::new(false);
        let report = run(&p, &stop, &mut |done, _| {
            if done >= 1 << 20 {
                stop.store(true, Ordering::Relaxed);
            }
        })
        .unwrap();
        assert!(report.stopped);
        assert!(report.entries.iter().all(|d| d.outcome == Outcome::NotDone));
        assert!(files(out.path()).is_empty());
    }

    #[test]
    fn outputs_in_or_beside_an_archive_are_refused() {
        let (dir, items) = archive_with(&[("a/IMG_1.JPG", b"x", Some(NOON))]);
        let other = tempfile::tempdir().unwrap();
        let link = other.path().join("shortcut");
        std::os::unix::fs::symlink(dir.path().join("a"), &link).unwrap();
        let t = template("{name}");
        let root = dir.path();
        std::fs::create_dir_all(root.join("new/deeper")).unwrap();
        for bad in [
            root.to_path_buf(),
            root.join("a"),
            root.join("new/deeper"),
            root.join("a/../a"),
            link.clone(),
            link.join("../a"),
        ] {
            let error = plan(&items, &t, Zone::Utc, &bad).unwrap_err();
            assert!(
                matches!(error, OutputError::InsideArchive(_)),
                "{bad:?}: {error}"
            );
        }
        let p = Plan {
            output: link.clone(),
            entries: Vec::new(),
        };
        assert!(matches!(
            run(&p, &GO, &mut |_, _| {}),
            Err(OutputError::InsideArchive(_))
        ));
        // A second copy of an archive is as little a place for results.
        let replica = other.path().join("replica");
        std::fs::create_dir_all(replica.join(".orchard")).unwrap();
        std::fs::create_dir_all(replica.join("2026")).unwrap();
        for bad in [replica.clone(), replica.join("2026")] {
            assert!(
                matches!(
                    plan(&items, &t, Zone::Utc, &bad),
                    Err(OutputError::InsideArchive(_))
                ),
                "{bad:?}"
            );
        }
        assert!(plan(&items, &t, Zone::Utc, other.path()).is_ok());
    }

    #[test]
    fn a_target_folder_that_holds_an_archive_is_not_written_to() {
        let (_dir, items) = archive_with(&[
            ("a/IMG_1.JPG", b"x", Some(NOON)),
            ("a/IMG_2.JPG", b"y", Some(NOON)),
        ]);
        let out = tempfile::tempdir().unwrap();
        // Another archive lies in a folder that the template leads to.
        std::fs::create_dir_all(out.path().join("2026/.orchard")).unwrap();
        let p = plan(&items, &template("{year}/{name}"), Zone::Utc, out.path()).unwrap();
        let report = go(&p);
        assert!(report.entries[0].outcome != Outcome::Created, "{report:?}");
        assert!(
            report.entries.iter().all(|d| d.outcome != Outcome::Created),
            "{report:?}"
        );
        assert_eq!(files(&out.path().join("2026")), [".orchard"]);
        // And an archive that appears in the output folder after planning stops the run.
        let out = tempfile::tempdir().unwrap();
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        std::fs::create_dir(out.path().join(".orchard")).unwrap();
        assert!(matches!(
            run(&p, &GO, &mut |_, _| {}),
            Err(OutputError::InsideArchive(_))
        ));
    }

    #[test]
    fn a_missing_output_folder_is_not_made_and_unfinished_files_of_others_stay() {
        let (_dir, items) = archive_with(&[("a/IMG_1.JPG", b"x", Some(NOON))]);
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("nowhere");
        assert!(matches!(
            plan(&items, &template("{name}"), Zone::Utc, &missing),
            Err(OutputError::Unusable(_))
        ));
        let p = Plan {
            output: missing.clone(),
            entries: Vec::new(),
        };
        assert!(run(&p, &GO, &mut |_, _| {}).is_err());
        assert!(!missing.exists());
        let out = base.path().join("out");
        std::fs::create_dir(&out).unwrap();
        // What another run is writing right now stays. `output` tests what is old.
        std::fs::write(out.join(".orchard-partial-fresh"), b"busy").unwrap();
        let p = plan(&items, &template("{name}"), Zone::Utc, &out).unwrap();
        go(&p);
        assert_eq!(files(&out), [".orchard-partial-fresh", "IMG_1.JPG"]);
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_reported_before_anything_happens() {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return skipped(
                "read-only output",
                "running as root, permissions do not apply",
            );
        }
        let (_dir, items) = archive_with(&[("a/IMG_1.JPG", b"x", Some(NOON))]);
        let out = tempfile::tempdir().unwrap();
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = run(&p, &GO, &mut |_, _| {});
        std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(result, Err(OutputError::Unusable(_))));
    }

    /// A folder on a small file system with no room left, or `None` where there is none.
    pub(crate) fn full_folder() -> Option<(MutexGuard<'static, ()>, tempfile::TempDir)> {
        let turn = crate::small_drive_turn();
        let shm = Path::new("/dev/shm");
        // Filling a large one would take the memory of the whole machine.
        if free_bytes(shm).ok()? > 256 << 20 {
            return None;
        }
        let full = tempfile::tempdir_in(shm).ok()?;
        let mut filler = File::create(full.path().join("filler")).ok()?;
        let chunk = vec![0u8; 1 << 20];
        while filler.write_all(&chunk).is_ok() {}
        while filler.write_all(&chunk[..512]).is_ok() {}
        Some((turn, full))
    }

    #[test]
    fn a_full_drive_ends_the_run_cleanly() {
        let (_dir, items) = archive_with(&[
            ("a/IMG_1.JPG", &vec![1u8; 3 << 20], Some(NOON)),
            ("a/IMG_2.JPG", b"x", Some(NOON)),
        ]);
        let Some((_turn, out)) = full_folder() else {
            return skipped("full drive", "there is no small file system");
        };
        let p = plan(&items, &template("{name}"), Zone::Utc, out.path()).unwrap();
        let report = go(&p);
        assert_eq!(
            report.entries[0].outcome,
            Outcome::Failed("the drive is full".into()),
            "{report:?}"
        );
        assert_eq!(report.entries[1].outcome, Outcome::NotDone);
        assert_eq!(files(out.path()), ["filler"], "only the filler is left");
    }

    #[test]
    fn exact_duplicates_are_found_by_size_then_the_record_and_only_then_by_reading() {
        let (dir, _) = archive_with(&[]);
        let write = |name: &str, bytes: &[u8]| {
            std::fs::write(dir.path().join(name), bytes).unwrap();
            dir.path().join(name)
        };
        let known = |path: PathBuf, bytes: &[u8]| Candidate {
            size: bytes.len() as u64,
            sha256: Some(sha(bytes)),
            path,
        };
        let unknown = |path: PathBuf, bytes: &[u8]| Candidate {
            size: bytes.len() as u64,
            sha256: None,
            path,
        };
        let files = [
            known(write("a", b"same"), b"same"),
            unknown(write("b", b"same"), b"same"),
            unknown(write("c", b"sane"), b"sane"),
            unknown(write("alone", b"1234567"), b"1234567"),
            unknown(write("e1", b""), b""),
            unknown(write("e2", b""), b""),
            // A hash from the record is trusted and the file is not read again.
            Candidate {
                path: dir.path().join("gone"),
                size: 4,
                sha256: Some(sha(b"same")),
            },
            // Another size is never compared, even with the same record.
            Candidate {
                path: dir.path().join("other"),
                size: 5,
                sha256: Some(sha(b"same")),
            },
        ];
        let found = exact_duplicates(&files, &GO).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].paths,
            [
                dir.path().join("a"),
                dir.path().join("b"),
                dir.path().join("gone")
            ]
        );
        let stop = AtomicBool::new(true);
        assert!(exact_duplicates(&files, &stop).is_err());
        assert!(dir.path().join("a").exists() && dir.path().join("b").exists());
    }
}
