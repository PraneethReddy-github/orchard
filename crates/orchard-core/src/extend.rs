//! What other programs can be told, and what an add-on says about itself.

use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::protocol::{BackupWork, ExchangeState, Exchanged, Snapshot};
use crate::rules::RunState;
use crate::store::JobState;

/// Grows when an add-on or a receiver has to change to go on working.
pub const API: u32 = 1;
pub const MANIFEST: &str = "addon.json";
const MOST_FILES: usize = 500;
const MOST_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    ImportFinished,
    BackupFinished,
    RuleFinished,
    FilesReceived,
    /// Only sent when somebody asks for it.
    Test,
}

/// Holds no names, paths or identifiers of a person, because it can leave the computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Event {
    pub api: u32,
    /// The same event always has the same one, also when it is sent again.
    pub id: String,
    pub kind: EventKind,
    /// Unix milliseconds.
    pub at: i64,
    pub ok: bool,
    /// New files, if it is about files.
    pub files: Option<u64>,
    pub failed: Option<u64>,
    /// The import folder that it is about, by its identifier.
    pub archive: Option<String>,
}

/// What ended between two states. Without a state before, or if something was not in it yet, it
/// is news if it ended after `since`.
pub fn events(before: Option<&Snapshot>, after: &Snapshot, since: i64, now: i64) -> Vec<Event> {
    let event = |id: String, kind, at, ok| Event {
        api: API,
        id,
        kind,
        at,
        ok,
        files: None,
        failed: None,
        archive: None,
    };
    let is_over = |state| matches!(state, JobState::Done | JobState::Incomplete);
    let mut found = Vec::new();
    for job in after.imports.jobs.iter().filter(|job| is_over(job.state)) {
        let was = before.and_then(|b| b.imports.jobs.iter().find(|j| j.id == job.id));
        let at = job.finished.unwrap_or(now);
        if was.map_or(at > since, |was| !is_over(was.state)) {
            found.push(Event {
                files: Some(job.imported),
                failed: Some(job.failed),
                archive: Some(job.archive.clone()),
                // An import that is tried again ends again.
                ..event(
                    format!("import-{}-{at}", job.id),
                    EventKind::ImportFinished,
                    at,
                    job.state == JobState::Done,
                )
            });
        }
    }
    for (udid, end) in &after.backups.ended {
        let was = before.and_then(|b| b.backups.ended.get(udid));
        if end.work == BackupWork::Make && was.map_or(end.at > since, |was| was.at != end.at) {
            found.push(event(
                format!("backup-{}", end.at),
                EventKind::BackupFinished,
                end.at,
                end.problem.is_none(),
            ));
        }
    }
    let has_ended = |state| {
        matches!(
            state,
            RunState::Done | RunState::Failed | RunState::NeedsPerson
        )
    };
    for run in after.rules.runs.iter().filter(|run| has_ended(run.state)) {
        let was = before.and_then(|b| b.rules.runs.iter().find(|r| r.id == run.id));
        let at = run.ended.unwrap_or(now);
        if was.map_or(at > since, |was| was.state == RunState::Running) {
            found.push(event(
                format!("rule-{}-{}", run.id, run.began),
                EventKind::RuleFinished,
                at,
                run.state == RunState::Done,
            ));
        }
    }
    let is_done = |e: &&Exchanged| e.incoming && e.state == ExchangeState::Done;
    for exchange in after.wireless.exchanges.iter().filter(is_done) {
        let was = before.and_then(|b| b.wireless.exchanges.iter().find(|e| e.id == exchange.id));
        let is_new = was.map_or(exchange.added > since, |was| {
            was.state != ExchangeState::Done
        });
        if is_new {
            found.push(Event {
                files: Some(exchange.files),
                ..event(
                    format!("received-{}", exchange.id),
                    EventKind::FilesReceived,
                    now,
                    true,
                )
            });
        }
    }
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Use the network of this computer.
    Network,
    /// Read the import folder that an event is about.
    Archive,
}

/// What an add-on says about itself. Anything it says that is not known here is refused, so
/// that nobody agrees to less than it wants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub api: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// The program in its folder.
    pub run: String,
    pub events: Vec<EventKind>,
    #[serde(default)]
    pub permissions: Vec<Permission>,
}

#[derive(Debug, thiserror::Error)]
pub enum AddonError {
    #[error("the folder has no readable {MANIFEST}: {0}")]
    NoManifest(io::Error),
    #[error("{MANIFEST} is not valid: {0}")]
    Invalid(String),
    #[error("the add-on needs version {0} of the interface, and this is version {API}")]
    OtherApi(u32),
    #[error("the add-on may only hold up to {MOST_FILES} plain files with 32 MB in all: {0}")]
    Unusable(String),
    #[error("a file could not be read: {0}")]
    Io(#[from] io::Error),
}

/// Reads and checks an add-on. The digest covers every file and whether it can be run.
pub fn read_addon(folder: &Path) -> Result<(Manifest, String, Vec<PathBuf>), AddonError> {
    let text = std::fs::read(folder.join(MANIFEST)).map_err(AddonError::NoManifest)?;
    let invalid = |text: &str| AddonError::Invalid(text.into());
    // The version is looked at first, because a newer one can look different.
    let any: serde_json::Value =
        serde_json::from_slice(&text).map_err(|e| invalid(&e.to_string()))?;
    match any.get("api").and_then(serde_json::Value::as_u64) {
        Some(api) if api == u64::from(API) => {}
        Some(api) => return Err(AddonError::OtherApi(u32::try_from(api).unwrap_or(u32::MAX))),
        None => return Err(invalid("api is missing")),
    }
    let mut manifest: Manifest =
        serde_json::from_value(any).map_err(|e| invalid(&e.to_string()))?;
    let is_plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if manifest.id.is_empty() || manifest.id.len() > 40 || !manifest.id.chars().all(is_plain) {
        return Err(invalid("id may have 40 small letters, digits and hyphens"));
    }
    let is_long = |text: &str, most| text.chars().count() > most || text.contains(char::is_control);
    if manifest.name.trim().is_empty()
        || is_long(&manifest.name, 60)
        || is_long(&manifest.version, 20)
        || is_long(&manifest.description, 300)
    {
        return Err(invalid(
            "name, version or description is missing or too long",
        ));
    }
    if manifest.events.is_empty() {
        return Err(invalid("events is empty"));
    }
    manifest.permissions.sort_unstable();
    manifest.permissions.dedup();
    let run = Path::new(&manifest.run);
    let is_inside = run.components().all(|c| matches!(c, Component::Normal(_)));
    if !is_inside
        || !folder
            .join(run)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return Err(invalid("run has to name a file in the folder"));
    }
    let files = files_in(folder)?;
    let mut hash = Sha256::new();
    for path in &files {
        use std::os::unix::fs::PermissionsExt;
        let name = path.as_os_str().as_encoded_bytes();
        let mut file = std::fs::File::open(folder.join(path))?;
        let is_program = file.metadata()?.permissions().mode() & 0o100 != 0;
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update([u8::from(is_program)]);
        let mut content = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            match file.read(&mut buffer)? {
                0 => break,
                count => content.update(&buffer[..count]),
            }
        }
        hash.update(content.finalize());
    }
    let digest = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((manifest, digest, files))
}

fn files_in(folder: &Path) -> Result<Vec<PathBuf>, AddonError> {
    let mut found = Vec::new();
    let mut bytes = 0;
    let mut waiting = vec![PathBuf::new()];
    while let Some(at) = waiting.pop() {
        for entry in std::fs::read_dir(folder.join(&at))? {
            let entry = entry?;
            let path = at.join(entry.file_name());
            let meta = entry.path().symlink_metadata()?;
            if meta.is_dir() && path.components().count() < 10 {
                waiting.push(path);
            } else if meta.is_file() {
                bytes += meta.len();
                found.push(path);
            } else {
                return Err(AddonError::Unusable(path.display().to_string()));
            }
            if found.len() > MOST_FILES || waiting.len() > MOST_FILES || bytes > MOST_BYTES {
                return Err(AddonError::Unusable("it is too large".into()));
            }
        }
    }
    found.sort_unstable();
    Ok(found)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Integrations {
    pub api: ApiSettings,
    /// Why nobody can connect although it is switched on.
    pub api_problem: Option<String>,
    pub tokens: Vec<Token>,
    pub hooks: Vec<Hook>,
    pub addons: Vec<Addon>,
    /// Newest first.
    pub deliveries: Vec<Delivery>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ApiSettings {
    pub on: bool,
    pub port: u16,
}

impl Default for ApiSettings {
    fn default() -> Self {
        Self {
            on: false,
            port: 8474,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Token {
    pub id: String,
    pub name: String,
    /// Whether it can also run rules, not only read.
    pub can_act: bool,
    pub made: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Hook {
    pub id: String,
    pub url: String,
    pub events: Vec<EventKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Addon {
    /// The name of its folder.
    pub id: String,
    pub manifest: Option<Manifest>,
    /// What somebody agrees to. Another one after any change.
    pub digest: String,
    pub allowed: bool,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Delivery {
    pub id: i64,
    pub target: String,
    pub event: Event,
    pub tries: u32,
    pub state: DeliveryState,
    pub answer: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Waiting,
    Started,
    Done,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addon(manifest: &str) -> tempfile::TempDir {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join(MANIFEST), manifest).unwrap();
        std::fs::write(folder.path().join("main.sh"), "#!/bin/sh\n").unwrap();
        folder
    }

    #[test]
    fn an_addon_is_only_taken_if_all_it_says_is_understood() {
        let good = r#"{"api":1,"id":"a-1","name":"A","version":"1","run":"main.sh","events":["import_finished"],"permissions":["network","archive","network"]}"#;
        let folder = addon(good);
        let (manifest, digest, files) = read_addon(folder.path()).unwrap();
        assert_eq!(
            manifest.permissions,
            [Permission::Network, Permission::Archive]
        );
        assert_eq!(files.len(), 2);
        // Any change needs a new look by the person.
        std::fs::write(folder.path().join("main.sh"), "#!/bin/sh\nid\n").unwrap();
        assert_ne!(read_addon(folder.path()).unwrap().1, digest);
        std::os::unix::fs::symlink("/etc", folder.path().join("link")).unwrap();
        assert!(matches!(
            read_addon(folder.path()),
            Err(AddonError::Unusable(_))
        ));

        for (from, to) in [
            ("\"network\"", "\"everything\""),
            ("\"version\"", "\"wants\":\"root\",\"version\""),
            ("main.sh", "../main.sh"),
            ("main.sh", "/bin/sh"),
            ("main.sh", "other.sh"),
            ("a-1", "../a"),
            ("[\"import_finished\"]", "[]"),
        ] {
            let folder = addon(&good.replacen(from, to, 1));
            let result = read_addon(folder.path());
            assert!(matches!(result, Err(AddonError::Invalid(_))), "{to}");
        }
        let newer = addon(r#"{"api":2,"whatever":true}"#);
        assert!(matches!(
            read_addon(newer.path()),
            Err(AddonError::OtherApi(2))
        ));
    }
}
