//! SQLite persistence. Only the service opens this database.

use std::cell::Cell;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::device::Facts;

mod deliveries;
mod imports;
mod rules;
mod upkeep;
mod wireless;

pub use imports::{
    ArchiveRecord, Failed, ImportTotals, Item, ItemState, JobState, JobSummary, Library,
    ReportItem, Selection, WaitFor,
};

/// Append only. A released migration is never edited.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_devices.sql"),
    include_str!("../migrations/0002_imports.sql"),
    include_str!("../migrations/0003_catalog.sql"),
    include_str!("../migrations/0004_upkeep.sql"),
    include_str!("../migrations/0005_wireless.sql"),
    include_str!("../migrations/0006_space.sql"),
    include_str!("../migrations/0007_rules.sql"),
    include_str!("../migrations/0008_deliveries.sql"),
    include_str!("../migrations/0009_notes.sql"),
    include_str!("../migrations/0010_order.sql"),
];

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the database file cannot be opened: {0}")]
    File(#[from] std::io::Error),
    #[error("a stored value is not readable: {0}")]
    Encoding(#[from] serde_json::Error),
    #[error("the database was written by a newer version (schema {found}, supported {supported})")]
    TooNew { found: usize, supported: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
// Unknown fields are ignored so that settings survive going back to an older version.
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    /// Accent hue in degrees, 0 to 359.
    pub accent_hue: u16,
    pub clipboard: ClipboardSettings,
    pub desktop: DesktopSettings,
    pub wireless: WirelessSettings,
    pub backups: BackupSettings,
    pub imports: ImportSettings,
}

/// Both are off until somebody chooses them: one removes old backups, the other makes new
/// ones for devices that were backed up before.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct BackupSettings {
    /// How many backups of each device stay.
    pub keep: Option<u16>,
    /// Days after which a connected device is backed up again.
    pub every_days: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct ImportSettings {
    /// Megabytes per second at most, for each device. Zero means no limit.
    pub max_speed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct DesktopSettings {
    pub tray: bool,
    pub notifications: bool,
    /// Asks the desktop for global shortcuts.
    pub shortcuts: bool,
    /// Keep the service ready from login on.
    pub start_with_session: bool,
    /// Adds “Send to iPhone” to Dolphin and Nautilus.
    pub file_managers: bool,
    /// Lock the screen after this device was unplugged.
    pub lock_with: Option<String>,
    /// Seconds until then.
    pub lock_after: u16,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            tray: true,
            notifications: true,
            shortcuts: false,
            start_with_session: false,
            file_managers: false,
            lock_with: None,
            lock_after: 30,
        }
    }
}

/// Nothing listens on the network unless `on` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct WirelessSettings {
    pub on: bool,
    pub route: Route,
    pub port: u16,
    /// Where files from phones go. Absent for the usual place.
    pub folder: Option<String>,
}

/// Where the name and the certificate that a phone trusts come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Route {
    #[default]
    Tailscale,
    /// Files in PEM format for a name that leads to this computer.
    Own {
        host: String,
        certificate: String,
        key: String,
    },
}

impl Default for WirelessSettings {
    fn default() -> Self {
        Self {
            on: false,
            route: Route::Tailscale,
            port: 8473,
            folder: None,
        }
    }
}

impl WirelessSettings {
    fn validate(&self) -> Result<(), &'static str> {
        if self.port < 1024 {
            return Err("The port must be 1024 or higher.");
        }
        let absolute = |path: &str| Path::new(path).is_absolute();
        if self.folder.as_deref().is_some_and(|f| !absolute(f)) {
            return Err("The folder for received files needs a full path.");
        }
        if let Route::Own {
            host,
            certificate,
            key,
        } = &self.route
        {
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
            if host.is_empty() || host.len() > 253 || !host.chars().all(plain) {
                return Err("The name must look like computer.example.org.");
            }
            if !absolute(certificate) || !absolute(key) {
                return Err("Choose the files with the certificate and its key.");
            }
        }
        Ok(())
    }
}

/// Nothing on the clipboard is looked at unless `history` is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct ClipboardSettings {
    pub history: bool,
    /// Keep the history on disk, so that it survives a restart.
    pub persist: bool,
    /// Entries older than this go away.
    pub days: u16,
    pub items: u16,
}

impl Default for ClipboardSettings {
    fn default() -> Self {
        Self {
            history: false,
            persist: false,
            days: 7,
            items: 200,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            accent_hue: 335,
            clipboard: ClipboardSettings::default(),
            desktop: DesktopSettings::default(),
            wireless: WirelessSettings::default(),
            backups: BackupSettings::default(),
            imports: ImportSettings::default(),
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.accent_hue > 359 {
            return Err("accent_hue must be between 0 and 359");
        }
        if !(1..=365).contains(&self.clipboard.days) {
            return Err("clipboard days must be between 1 and 365");
        }
        if !(10..=2000).contains(&self.clipboard.items) {
            return Err("clipboard items must be between 10 and 2000");
        }
        if self.backups.keep == Some(0) || self.backups.every_days == Some(0) {
            return Err("backups: a number must be 1 or higher");
        }
        self.wireless.validate()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct RememberedDevice {
    pub udid: String,
    pub name: String,
    pub model: String,
    pub os_version: String,
    /// Unix milliseconds.
    pub last_seen: i64,
    pub import_on_connect: bool,
}

pub struct Store {
    pub(crate) db: Connection,
    /// Grows whenever the catalog would look different.
    pub(crate) revision: Cell<u64>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        // SQLite gives its journal files the same permissions as the database.
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)?;
        Self::prepare(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(mut db: Connection) -> Result<Self, StoreError> {
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        // Queue checkpoints must survive power loss, not only a crash.
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "foreign_keys", true)?;

        let found = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
        if found > MIGRATIONS.len() {
            return Err(StoreError::TooNew {
                found,
                supported: MIGRATIONS.len(),
            });
        }
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(found) {
            let tx = db.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (index + 1) as i64)?;
            tx.commit()?;
        }
        Ok(Self {
            db,
            // Different after every start, so that nobody takes an old list for a new one.
            revision: Cell::new(chrono::Utc::now().timestamp() as u64),
        })
    }

    pub fn settings(&self) -> Result<Settings, StoreError> {
        Ok(self.value("app")?.unwrap_or_default())
    }

    /// A small stored value of one part of the service.
    pub fn value<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>, StoreError> {
        let raw: Option<String> = self
            .db
            .query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(raw.map(|r| serde_json::from_str(&r)).transpose()?)
    }

    pub fn set_value(&self, key: &str, value: &impl Serialize) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO setting (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, &serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), StoreError> {
        self.set_value("app", settings)
    }

    /// Rewrites an unchanged record at most every five minutes to spare the disk.
    pub fn remember(&self, udid: &str, facts: &Facts, now: i64) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO device (udid, name, model, os_version, first_seen, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT (udid) DO UPDATE SET
               name = excluded.name, model = excluded.model,
               os_version = excluded.os_version, last_seen = excluded.last_seen
             WHERE name != excluded.name OR model != excluded.model
               OR os_version != excluded.os_version
               OR excluded.last_seen - last_seen >= 300000",
            params![udid, facts.name, facts.product_type, facts.os_version, now],
        )?;
        Ok(())
    }

    pub fn remembered(&self) -> Result<Vec<RememberedDevice>, StoreError> {
        let mut query = self.db.prepare(
            "SELECT udid, name, model, os_version, last_seen, import_on_connect
             FROM device ORDER BY last_seen DESC",
        )?;
        let rows = query.query_map([], |r| {
            Ok(RememberedDevice {
                udid: r.get(0)?,
                name: r.get(1)?,
                model: r.get(2)?,
                os_version: r.get(3)?,
                last_seen: r.get(4)?,
                import_on_connect: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Returns whether the device is known at all.
    pub fn set_import_on_connect(&self, udid: &str, on: bool) -> Result<bool, StoreError> {
        let count = self.db.execute(
            "UPDATE device SET import_on_connect = ?2 WHERE udid = ?1",
            params![udid, on],
        )?;
        Ok(count > 0)
    }

    pub fn forget(&self, udid: &str) -> Result<(), StoreError> {
        // What was saved stays known, because it describes the archives.
        let tx = self.db.unchecked_transaction()?;
        for table in ["scan", "source_file", "job"] {
            tx.execute(&format!("DELETE FROM {table} WHERE device = ?1"), [udid])?;
        }
        tx.execute("DELETE FROM space WHERE place = ?1", [udid])?;
        tx.execute("DELETE FROM device WHERE udid = ?1", [udid])?;
        tx.commit()?;
        self.changed();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_database_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let _store = Store::open(&path).unwrap();
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let mode = file.unwrap().metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    #[test]
    fn settings_survive_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let wanted = Settings {
            theme: Theme::Dark,
            accent_hue: 20,
            ..Settings::default()
        };
        Store::open(&path).unwrap().save_settings(&wanted).unwrap();
        assert_eq!(Store::open(&path).unwrap().settings().unwrap(), wanted);
    }

    #[test]
    fn settings_from_a_newer_version_are_still_readable() {
        let settings: Settings = serde_json::from_str(r#"{"theme":"dark","later":1}"#).unwrap();
        assert_eq!(settings.theme, Theme::Dark);
    }

    #[test]
    fn a_newer_database_is_refused_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        drop(Store::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 999)
            .unwrap();
        assert!(matches!(
            Store::open(&path),
            Err(StoreError::TooNew { found: 999, .. })
        ));
    }

    #[test]
    fn a_database_of_every_older_version_is_brought_up_to_date() {
        for old in 1..MIGRATIONS.len() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.db");
            let db = Connection::open(&path).unwrap();
            for step in &MIGRATIONS[..old] {
                db.execute_batch(step).unwrap();
            }
            db.pragma_update(None, "user_version", old as i64).unwrap();
            db.execute_batch(
                "INSERT INTO device (udid, name, model, os_version, first_seen, last_seen)
                 VALUES ('d', 'Phone', 'iPhone17,1', '26.1', 1, 2);",
            )
            .unwrap();
            if old >= 2 {
                db.execute_batch(
                    "INSERT INTO archive (id, path, added) VALUES ('a', '/photos', 1);
                     INSERT INTO archived_file
                       (archive, device, source_path, size, modified_ns, path, sha256, verified)
                     VALUES ('a', 'd', 'x', 1, 1, 'x', 'hash', 1);",
                )
                .unwrap();
            }
            drop(db);
            let store = Store::open(&path).unwrap();
            assert_eq!(store.remembered().unwrap().len(), 1, "from version {old}");
            assert_eq!(store.archives().unwrap().len(), usize::from(old >= 2));
            store.save_settings(&Settings::default()).unwrap();
            let sound: String = store
                .db
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(sound, "ok");
        }
    }
}
