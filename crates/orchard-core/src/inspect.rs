//! What a device tells about its apps, crashes and work, and how to make that fit to be shared.

use std::io::{self, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::ops::ControlFlow;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::organize::safe_name;
use crate::output::{Output, OutputError, check_output};
use crate::source::{Source, SourceError, is_safe};

const MOST_REPORTS: usize = 2000;
/// Where the search ends, whatever is still there.
const MOST_FOUND: usize = 50_000;
const DEEPEST: usize = 6;
/// Real ones have a few megabytes at most.
const LARGEST_REPORT: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct InstalledApp {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    /// Came with the device rather than from the person.
    pub is_system: bool,
    pub shares_documents: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct CrashReport {
    /// Below the folder with all reports.
    pub path: String,
    pub bytes: u64,
    /// Unix milliseconds.
    pub at: i64,
}

/// A report that is missing from a saved folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct LeftOut {
    pub path: String,
    pub reason: String,
}

/// What can be written into a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Inspected {
    /// A log that was read before.
    Log {
        id: u64,
    },
    Crashes {
        paths: Vec<String>,
    },
    Screenshot,
    /// Facts about the device as JSON.
    Summary,
}

/// Newest first. Folders that cannot be read are left out.
pub fn crash_reports(source: &mut dyn Source) -> Result<Vec<CrashReport>, SourceError> {
    let mut found = Vec::new();
    let mut waiting = vec![(String::new(), 0)];
    while let Some((folder, depth)) = waiting.pop() {
        let names = match source.list(&folder) {
            Err(error) if error.ends_session() || folder.is_empty() => return Err(error),
            Err(_) => continue,
            Ok(names) => names,
        };
        for name in names {
            let path = match folder.as_str() {
                "" => name,
                folder => format!("{folder}/{name}"),
            };
            if !is_safe(&path) {
                continue;
            }
            match source.stat(&path) {
                Ok(meta) if meta.is_dir && depth < DEEPEST => waiting.push((path, depth + 1)),
                Ok(meta) if !meta.is_dir => found.push(CrashReport {
                    path,
                    bytes: meta.size,
                    at: meta.modified_ns / 1_000_000,
                }),
                Err(error) if error.ends_session() => return Err(error),
                _ => {}
            }
            if found.len() == MOST_FOUND {
                waiting.clear();
                break;
            }
        }
    }
    found.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.path.cmp(&b.path)));
    found.truncate(MOST_REPORTS);
    Ok(found)
}

pub fn read_report(source: &mut dyn Source, path: &str) -> Result<Vec<u8>, SourceError> {
    if !is_safe(path) || path.is_empty() {
        return Err(SourceError::Denied);
    }
    let mut content = Vec::new();
    let mut is_large = false;
    source.read(path, 0, &mut |part| {
        is_large = content.len() + part.len() > LARGEST_REPORT;
        if is_large {
            return ControlFlow::Break(());
        }
        content.extend_from_slice(part);
        ControlFlow::Continue(())
    })?;
    if is_large {
        return Err(SourceError::Failed("it is too large for a report".into()));
    }
    Ok(content)
}

/// Replaces what tells who and where somebody is. `known` are names and identifiers that are
/// known to belong to the person. This cannot find everything that somebody would call private.
pub fn sanitize(text: &str, known: &[(String, &'static str)]) -> String {
    let mut known: Vec<_> = known
        .iter()
        .filter(|(k, _)| k.chars().count() > 2)
        .collect();
    // A longer one can contain a shorter one.
    known.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
    let mut text = text.to_owned();
    for (secret, label) in known {
        text = replace_all(&text, secret, label);
    }
    let mut clean = String::with_capacity(text.len());
    let ends = |c: char| c.is_whitespace() || c.is_control() || "\"'`<>()[]{},;=|/".contains(c);
    // Where a coordinate started, as long as only a comma and spaces came after it.
    let mut coordinate = None;
    let mut before = String::new();
    let mut rest = text.as_str();
    while !rest.is_empty() {
        if let Some(value) = rest.strip_prefix(':') {
            clean.push(':');
            rest = value;
            continue;
        }
        let mut end = rest.find(ends).unwrap_or(rest.len());
        let scheme = rest[..end].trim_end_matches('\\').strip_suffix(':');
        let is_address = rest[end..].starts_with("//") || rest[end..].starts_with("/\\/");
        if let Some(scheme) = scheme.filter(|_| is_address) {
            // What follows in a web address can be the most private part of it.
            clean.push_str(scheme);
            clean.push_str("://<address>");
            let ends = |c: char| c.is_whitespace() || c.is_control() || "\"'`<>".contains(c);
            end = rest.find(ends).unwrap_or(rest.len());
        } else if is_coordinate(&rest[..end]) {
            let names = ["lat", "latitude", "lon", "lng", "long", "longitude"];
            if let Some(first) = coordinate {
                clean.truncate(first);
                clean.push_str("<place>");
            } else if names.contains(&before.as_str()) {
                clean.push_str("<place>");
            } else {
                coordinate = Some(clean.len());
                clean.push_str(&rest[..end]);
            }
        } else {
            clean.push_str(&cleaned(&rest[..end]));
            if end > 0 {
                coordinate = None;
            }
        }
        if end > 0 {
            before = rest[..end].trim_matches(':').to_ascii_lowercase();
        }
        let mut after = rest[end..].chars();
        if let Some(mark) = after.next() {
            clean.push(mark);
            if mark != ',' && mark != ' ' {
                coordinate = None;
            }
        }
        rest = after.as_str();
    }
    clean
}

/// Degrees that are exact enough to find a house.
fn is_coordinate(word: &str) -> bool {
    word.split_once('.')
        .is_some_and(|(_, digits)| digits.len() >= 4)
        && word
            .parse::<f64>()
            .is_ok_and(|degrees| degrees.abs() <= 180.0)
}

/// The ways in which a device or a computer writes its own name.
pub fn spellings(name: &str) -> Vec<String> {
    const GENERIC: [&str; 8] = [
        "iphone",
        "ipad",
        "user",
        "root",
        "home",
        "admin",
        "localhost",
        "linux",
    ];
    let name = name.trim();
    if name.chars().count() < 3 || GENERIC.contains(&name.to_lowercase().as_str()) {
        return Vec::new();
    }
    let plain: String = name.chars().filter(|c| !"'’‘".contains(*c)).collect();
    let host: Vec<&str> = plain
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    let mut all = vec![
        name.to_owned(),
        name.replace(['’', '‘'], "'"),
        host.join("-"),
        host.join("_"),
        host.join(" "),
        plain,
    ];
    all.sort_unstable();
    all.dedup();
    all
}

/// Letter case does not matter for ASCII, which covers every kind of identifier. Inside of a
/// longer word it is something else.
fn replace_all(text: &str, secret: &str, label: &str) -> String {
    let (low, wanted) = (text.to_ascii_lowercase(), secret.to_ascii_lowercase());
    let mut clean = String::with_capacity(text.len());
    let mut at = 0;
    for (found, _) in low.match_indices(&wanted) {
        let end = found + wanted.len();
        let is_inside = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        if is_inside(text[..found].chars().next_back()) || is_inside(text[end..].chars().next()) {
            continue;
        }
        clean.push_str(&text[at..found]);
        clean.push_str(label);
        at = end;
    }
    clean.push_str(&text[at..]);
    clean
}

/// Also finds the value of a pair such as `address:10.0.0.4`, which is one word.
fn cleaned(word: &str) -> String {
    const PARTS: usize = 16;
    let starts = word.match_indices(':').map(|(at, _)| at + 1);
    for start in std::iter::once(0).chain(starts).take(PARTS) {
        let (name, value) = word.split_at(start);
        let core = value.trim_matches(|c: char| ".:!?*#-_/\\".contains(c));
        if let Some(label) = label_for(core) {
            return name.to_owned() + &value.replacen(core, &label, 1);
        }
    }
    word.to_owned()
}

fn label_for(word: &str) -> Option<String> {
    if word.len() < 4 {
        return None;
    }
    if let Some((name, host)) = word.split_once('@')
        && !name.is_empty()
        && host.contains('.')
    {
        return Some("<email>".into());
    }
    // A version such as 18.1.2.4 looks the same, and losing one does less harm.
    let is_v6 = |word: &str| {
        let word = word.split('%').next().unwrap_or(word);
        word.matches(':').count() > 1 && word.parse::<Ipv6Addr>().is_ok()
    };
    if word.parse::<IpAddr>().is_ok() || word.parse::<SocketAddr>().is_ok() || is_v6(word) {
        return Some("<ip address>".into());
    }
    let is_hex = |part: &str| part.bytes().all(|b| b.is_ascii_hexdigit());
    let pairs: Vec<&str> = word.split([':', '-']).collect();
    if pairs.len() == 6 && pairs.iter().all(|p| p.len() == 2 && is_hex(p)) {
        return Some("<hardware address>".into());
    }
    if word.ends_with(".local") || word.ends_with(".lan") || word.ends_with(".home.arpa") {
        return Some("<computer>".into());
    }
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let is_number = word
        .bytes()
        .all(|b| b.is_ascii_digit() || b"+-.".contains(&b));
    if word.starts_with('+') && is_number && digits >= 7 {
        return Some("<phone number>".into());
    }
    let plain: String = word.chars().filter(|c| *c != '-').collect();
    // Addresses in memory begin with 0x and are what a crash report is about.
    (plain.len() >= 24 && is_hex(&plain) && !word.starts_with("0x")).then(|| "<identifier>".into())
}

/// Writes one private file. A number is added if its name is taken.
pub fn save(folder: &Path, name: &str, content: &[u8]) -> Result<PathBuf, OutputError> {
    let folder = check_output(folder, &[])?;
    let output = Output::open(&folder, &[])?;
    let mut partial = output.partial("")?;
    let mode = cap_std::fs::Permissions::from_std(std::fs::Permissions::from_mode(0o600));
    partial.file.set_permissions(mode)?;
    partial.file.write_all(content)?;
    partial.file.sync_all()?;
    let name = safe_name(name);
    for number in 1..1000 {
        let name = match number {
            1 => name.clone(),
            number => crate::copy::numbered(&name, number),
        };
        match output.publish(&partial, &name) {
            Err(OutputError::Unusable(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
            done => return done.map(|()| folder.join(name)),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists).into())
}

/// A new folder that only its owner can open.
pub fn new_folder(inside: &Path, name: &str) -> Result<PathBuf, OutputError> {
    let inside = check_output(inside, &[])?;
    let name = safe_name(name);
    let mut number = 1;
    loop {
        let folder = inside.join(match number {
            1 => name.clone(),
            number => format!("{name} {number}"),
        });
        match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::FolderSource;

    #[test]
    fn what_tells_who_somebody_is_goes_away() {
        let known = [
            ("Mara’s iPhone".to_owned(), "<device>"),
            ("Mara".to_owned(), "<name>"),
            ("00008150-000A1111AAAA2222".to_owned(), "<identifier>"),
            ("no".to_owned(), "<never>"),
        ];
        for (text, wanted) in [
            (
                "hello from MARA’s iPhone, mara",
                "hello from <device>, <name>",
            ),
            ("udid=00008150-000a1111aaaa2222;", "udid=<identifier>;"),
            ("mail <x.y@example.org>.", "mail <<email>>."),
            ("mailto:x@example.org", "<email>"),
            (
                "to 192.168.1.20:443 and 10.0.0.4.",
                "to <ip address> and <ip address>.",
            ),
            ("addr:10.0.0.4", "addr:<ip address>"),
            ("fe80::1c2f:aaff:fe00:1%en0 up", "<ip address> up"),
            ("a4:83:e7:00:11:22", "<hardware address>"),
            (
                "GET https://example.org/u/77?token=abc",
                "GET https://<address>",
            ),
            ("GET (https://a.org/?q=1,2;b=[3])", "GET (https://<address>"),
            (
                "at /var/6b1f3a52-58a5-4f0e-9d25-0c7e0e2f6a11/A.app",
                "at /var/<identifier>/A.app",
            ),
            ("host noor-pc.local", "host <computer>"),
            ("tel +46701234567", "tel <phone number>"),
            ("id 6b1f3a52-58a5-4f0e-9d25-0c7e0e2f6a11", "id <identifier>"),
            ("addr:fe80::1c2f:aaff:fe00:1", "addr:<ip address>"),
            ("from ::ffff:192.168.1.2", "from ::ffff:<ip address>"),
            (
                r#""u":"https:\/\/a.org\/u?token=x""#,
                r#""u":"https://<address>""#,
            ),
            ("at +59.3293,+18.0686 now", "at <place> now"),
            (r#"{"latitude":59.3293}"#, r#"{"latitude":<place>}"#),
            // These are what a report is for.
            (
                "0x00000001a2b3c4d5 libsystem",
                "0x00000001a2b3c4d5 libsystem",
            ),
            (
                "Dec 22 23:31:02 kernel[0]: ok",
                "Dec 22 23:31:02 kernel[0]: ok",
            ),
            ("std::vector::at no", "std::vector::at no"),
            ("", ""),
        ] {
            assert_eq!(sanitize(text, &known), wanted);
        }
        // A hostile or broken line must not take the service with it.
        let long = "a:".repeat(300_000);
        assert_eq!(sanitize(&long, &known), long);
        let names = spellings("Mara’s iPhone");
        assert!(names.contains(&"Maras-iPhone".to_owned()));
        assert!(spellings("iPhone").is_empty());
        // Letters whose size changes with their case must not shift anything.
        assert_eq!(sanitize("İİ Mara İ", &known), "İİ <name> İ");
    }

    #[test]
    fn reports_are_listed_and_saved_without_replacing_anything() {
        let device = tempfile::tempdir().unwrap();
        std::fs::create_dir(device.path().join("Retired")).unwrap();
        std::fs::write(device.path().join("a.ips"), b"one").unwrap();
        std::fs::write(device.path().join("Retired/b.ips"), b"three").unwrap();
        let mut source = FolderSource::new(device.path());
        let found = crash_reports(&mut source).unwrap();
        let mut paths: Vec<_> = found.iter().map(|r| (&*r.path, r.bytes)).collect();
        paths.sort_unstable();
        assert_eq!(paths, [("Retired/b.ips", 5), ("a.ips", 3)]);
        assert!(matches!(
            read_report(&mut source, "../a.ips"),
            Err(SourceError::Denied)
        ));
        assert_eq!(read_report(&mut source, "a.ips").unwrap(), b"one");

        let to = tempfile::tempdir().unwrap();
        let first = save(to.path(), "log.txt", b"1").unwrap();
        let second = save(to.path(), "log.txt", b"2").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"1");
        let mode = second.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let folder = new_folder(to.path(), "reports").unwrap();
        assert_ne!(folder, new_folder(to.path(), "reports").unwrap());
    }
}
