//! Reads what an iPhone's Photos library says about its files.
//!
//! The library is read from a private copy, never from the phone itself. Its
//! contents are only hints about the files in DCIM: see [`Uncertainties`].

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::media;
use crate::scan::ROOTS;
use crate::source::{Meta, Source, SourceError, is_safe};

const DIRECTORY: &str = "PhotoData";
/// The database and the files that SQLite keeps next to it.
const NAMES: [&str; 3] = ["Photos.sqlite", "Photos.sqlite-wal", "Photos.sqlite-shm"];
/// The phone may be writing while we copy, so a changed set is copied again.
const ATTEMPTS: usize = 4;
/// Seconds between 1970-01-01 and 2001-01-01, the start of Core Data time.
const CORE_DATA_EPOCH: f64 = 978_307_200.0;
/// A file below this share of the recorded original size counts as clearly smaller.
const SMALLER_PERCENT: u64 = 90;

#[derive(Debug, thiserror::Error)]
pub enum PhotosError {
    #[error("{0}")]
    Source(#[from] SourceError),
    #[error("the copy could not be written: {0}")]
    Copy(#[from] io::Error),
    #[error("the Photos database kept changing while it was copied")]
    Unstable,
    #[error("stopped")]
    Stopped,
    #[error("the Photos database is damaged: {0}")]
    Corrupt(String),
    #[error("this version of the Photos database is not supported")]
    Unsupported,
    #[error("database error: {0}")]
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for PhotosError {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                Self::Corrupt(error.to_string())
            }
            _ => Self::Sqlite(error),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fetched {
    /// The private copy. It holds personal data: the caller deletes the folder.
    Database(PathBuf),
    /// A normal outcome: this device has no Photos library to offer.
    Absent,
}

/// Copies the database with its log files into `folder`, which must already exist
/// and be private. On any failure no copy is left behind.
pub fn fetch(
    source: &mut dyn Source,
    folder: &Path,
    stop: &AtomicBool,
) -> Result<Fetched, PhotosError> {
    let result = copy_set(source, folder, stop);
    if !matches!(result, Ok(Fetched::Database(_))) {
        remove_copies(folder);
    }
    result
}

fn copy_set(
    source: &mut dyn Source,
    folder: &Path,
    stop: &AtomicBool,
) -> Result<Fetched, PhotosError> {
    for _ in 0..ATTEMPTS {
        remove_copies(folder);
        let before = stat_all(source)?;
        if before[0].is_none() {
            return Ok(Fetched::Absent);
        }
        let mut whole = true;
        for (name, meta) in NAMES.iter().zip(before) {
            let Some(meta) = meta else { continue };
            let from = format!("{DIRECTORY}/{name}");
            match copy_file(source, &from, &folder.join(name), stop) {
                Ok(written) if written == meta.size => {}
                // It grew, shrank or vanished while we read it.
                Ok(_) | Err(PhotosError::Source(SourceError::NotFound)) => {
                    whole = false;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if whole && stat_all(source)? == before {
            return Ok(Fetched::Database(folder.join(NAMES[0])));
        }
    }
    Err(PhotosError::Unstable)
}

fn stat_all(source: &mut dyn Source) -> Result<[Option<Meta>; 3], SourceError> {
    let mut all = [None; 3];
    for (slot, name) in all.iter_mut().zip(NAMES) {
        match source.stat(&format!("{DIRECTORY}/{name}")) {
            Ok(meta) => *slot = Some(meta),
            Err(SourceError::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(all)
}

fn copy_file(
    source: &mut dyn Source,
    from: &str,
    to: &Path,
    stop: &AtomicBool,
) -> Result<u64, PhotosError> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)?;
    let mut written = 0;
    let mut failed = None;
    source.read(from, 0, &mut |chunk| {
        if stop.load(Ordering::Relaxed) {
            return ControlFlow::Break(());
        }
        match out.write_all(chunk) {
            Ok(()) => {
                written += chunk.len() as u64;
                ControlFlow::Continue(())
            }
            Err(error) => {
                failed = Some(error);
                ControlFlow::Break(())
            }
        }
    })?;
    if let Some(error) = failed {
        return Err(error.into());
    }
    if stop.load(Ordering::Relaxed) {
        return Err(PhotosError::Stopped);
    }
    Ok(written)
}

fn remove_copies(folder: &Path) {
    for name in NAMES {
        let _ = std::fs::remove_file(folder.join(name));
    }
}

/// A field that a library may or may not record, depending on the iOS version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Created,
    Kind,
    Edited,
    Hidden,
    Trashed,
    OriginalSize,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Photo,
    Video,
    Unknown,
}

/// What the library records for one asset. `None` means the library does not say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    /// Relative to the device root, such as `DCIM/100APPLE/IMG_0001.HEIC`.
    pub path: String,
    /// Unix milliseconds.
    pub created_ms: Option<i64>,
    pub kind: Kind,
    pub edited: Option<bool>,
    pub hidden: Option<bool>,
    pub trashed: Option<bool>,
    pub original_size: Option<u64>,
    /// Whether the library has the original on the device, as opposed to iCloud.
    pub local: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    pub assets: Vec<Asset>,
    /// Fields that this iOS version does not record, so every asset reads `None`.
    pub not_offered: Vec<Field>,
    /// Rows whose directory and file name are not a safe relative path.
    pub rejected: usize,
}

/// Opens the copy, which SQLite may modify to recover the log, and reads all assets.
pub fn inspect(database: &Path) -> Result<Inspection, PhotosError> {
    // Writable only so that SQLite can recover the log in our copy.
    let db = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // The file came from a phone: its views and triggers must not run functions.
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    db.busy_timeout(Duration::from_secs(1))?;
    let verdict: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if verdict != "ok" {
        return Err(PhotosError::Corrupt(verdict));
    }

    // Only these names ever reach SQL. Whatever the file calls its columns does not.
    let (table, columns) = ["ZASSET", "ZGENERICASSET"]
        .into_iter()
        .map(|table| Ok((table, Columns::of(&db, table)?)))
        .collect::<Result<Vec<_>, PhotosError>>()?
        .into_iter()
        .find(|(_, c)| c.has("Z_PK") && c.has("ZDIRECTORY") && c.has("ZFILENAME"))
        .ok_or(PhotosError::Unsupported)?;

    let created = columns.pick("ZDATECREATED");
    let kind = columns.pick("ZKIND");
    let edited = columns
        .pick("ZHASADJUSTMENTS")
        .or(columns.pick("ZADJUSTMENTSSTATE"));
    let hidden = columns.pick("ZHIDDEN");
    let trashed = columns.pick("ZTRASHEDSTATE");

    let attributes = Columns::of(&db, "ZADDITIONALASSETATTRIBUTES")?;
    let sizes = if attributes.has("ZASSET") && attributes.has("ZORIGINALFILESIZE") {
        Some(read_map(
            &db,
            "SELECT ZASSET, ZORIGINALFILESIZE FROM ZADDITIONALASSETATTRIBUTES",
            |size: i64| u64::try_from(size).ok(),
        )?)
    } else {
        None
    };
    let resources = Columns::of(&db, "ZINTERNALRESOURCE")?;
    let locals = if resources.has("ZASSET") && resources.has("ZLOCALAVAILABILITY") {
        // Thumbnails are always local, so only the original's resource counts.
        let originals = if resources.has("ZRESOURCETYPE") {
            " WHERE ZRESOURCETYPE IN (0, 1)"
        } else {
            ""
        };
        Some(read_map(
            &db,
            &format!(
                "SELECT ZASSET, MAX(ZLOCALAVAILABILITY) FROM ZINTERNALRESOURCE{originals} GROUP BY ZASSET"
            ),
            |availability: i64| Some(availability > 0),
        )?)
    } else {
        None
    };

    let sql = format!(
        "SELECT Z_PK, ZDIRECTORY, ZFILENAME, {}, {}, {}, {}, {} FROM {table} ORDER BY Z_PK",
        created.unwrap_or("NULL"),
        kind.unwrap_or("NULL"),
        edited.unwrap_or("NULL"),
        hidden.unwrap_or("NULL"),
        trashed.unwrap_or("NULL"),
    );
    let mut result = Inspection::default();
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key: i64 = row.get(0)?;
        let path = match (opt::<String>(row, 1), opt::<String>(row, 2)) {
            (Some(dir), Some(file)) if !dir.is_empty() && !file.is_empty() => {
                format!("{dir}/{file}")
            }
            _ => String::new(),
        };
        if !is_safe(&path) || path.is_empty() {
            result.rejected += 1;
            continue;
        }
        result.assets.push(Asset {
            path,
            created_ms: opt::<f64>(row, 3).and_then(core_data_ms),
            kind: match opt::<i64>(row, 4) {
                Some(0) => Kind::Photo,
                Some(1) => Kind::Video,
                _ => Kind::Unknown,
            },
            edited: opt::<i64>(row, 5).map(|v| v != 0),
            hidden: opt::<i64>(row, 6).map(|v| v != 0),
            trashed: opt::<i64>(row, 7).map(|v| v != 0),
            original_size: sizes.as_ref().and_then(|m| m.get(&key).copied()),
            local: locals.as_ref().and_then(|m| m.get(&key).copied()),
        });
    }
    for (offered, field) in [
        (created.is_some(), Field::Created),
        (kind.is_some(), Field::Kind),
        (edited.is_some(), Field::Edited),
        (hidden.is_some(), Field::Hidden),
        (trashed.is_some(), Field::Trashed),
        (sizes.is_some(), Field::OriginalSize),
        (locals.is_some(), Field::Local),
    ] {
        if !offered {
            result.not_offered.push(field);
        }
    }
    Ok(result)
}

/// The column names that a table of the file really has. A missing table has none.
struct Columns(Vec<String>);

impl Columns {
    /// `table` is a constant, never a name read from the file.
    fn of(db: &Connection, table: &'static str) -> Result<Self, rusqlite::Error> {
        let mut stmt = db.prepare(&format!("PRAGMA table_info({table})"))?;
        let names = stmt.query_map([], |r| r.get::<_, String>(1))?;
        Ok(Self(names.collect::<Result<_, _>>()?))
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|c| c.eq_ignore_ascii_case(name))
    }

    /// Hands back our own constant, so the file's spelling never reaches SQL.
    fn pick(&self, name: &'static str) -> Option<&'static str> {
        self.has(name).then_some(name)
    }
}

/// Reads (asset key, value) pairs. The first row per key wins.
fn read_map<V: rusqlite::types::FromSql, T>(
    db: &Connection,
    sql: &str,
    convert: impl Fn(V) -> Option<T>,
) -> Result<HashMap<i64, T>, rusqlite::Error> {
    let mut map = HashMap::new();
    let mut stmt = db.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let (Some(key), Some(value)) = (opt::<i64>(row, 0), opt::<V>(row, 1))
            && let Some(value) = convert(value)
        {
            map.entry(key).or_insert(value);
        }
    }
    Ok(map)
}

/// A NULL or a value of the wrong type both read as unknown.
fn opt<T: rusqlite::types::FromSql>(row: &rusqlite::Row, index: usize) -> Option<T> {
    row.get::<_, Option<T>>(index).ok().flatten()
}

fn core_data_ms(seconds: f64) -> Option<i64> {
    // Anything beyond this is garbage, and would only saturate.
    (seconds.abs() < 1e12).then(|| ((seconds + CORE_DATA_EPOCH) * 1000.0).round() as i64)
}

/// A file in DCIM that the library lists, and which the device may not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PossiblyMissing {
    pub path: String,
    /// What the library itself believes about the original being on the device.
    pub library_says_local: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PossiblyOptimized {
    pub path: String,
    pub on_disk: u64,
    pub library_original: u64,
}

/// Everything here is a hint from comparing two sources that can both be stale or
/// incomplete. None of it may be shown or acted on as fact.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Uncertainties {
    /// The library lists these, but DCIM has no such file. They may live only in
    /// iCloud, but the scan may also have missed them, or the library may be stale.
    pub possibly_missing: Vec<PossiblyMissing>,
    /// The file is clearly smaller than the original size the library recorded.
    /// An optimized copy would look so, but so would a cut-off or changed file.
    pub possibly_optimized: Vec<PossiblyOptimized>,
    /// Files in DCIM that no library entry accounts for. They may be new since the
    /// library was copied, or belong to an asset under a name the library hides.
    pub possibly_unlisted: Vec<String>,
    /// Counts of what the library claims. The library can lag behind the phone, and
    /// assets whose flag is unknown are not counted.
    pub library_says_trashed: usize,
    pub library_says_hidden: usize,
    pub library_says_edited: usize,
}

/// The counts of [`Uncertainties`], without any path or date from the library.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Hints {
    pub possibly_missing: u64,
    pub possibly_optimized: u64,
    pub library_says_trashed: u64,
    pub library_says_hidden: u64,
    pub library_says_edited: u64,
}

impl From<Uncertainties> for Hints {
    fn from(all: Uncertainties) -> Self {
        Self {
            possibly_missing: all.possibly_missing.len() as u64,
            possibly_optimized: all.possibly_optimized.len() as u64,
            library_says_trashed: all.library_says_trashed as u64,
            library_says_hidden: all.library_says_hidden as u64,
            library_says_edited: all.library_says_edited as u64,
        }
    }
}

/// `files` holds what was found on disk. Only paths in DCIM take part.
pub fn compare<S: AsRef<str>>(
    inspection: &Inspection,
    files: impl IntoIterator<Item = (S, u64)>,
) -> Uncertainties {
    let camera = format!("{}/", ROOTS[0]);
    let on_disk: HashMap<String, u64> = files
        .into_iter()
        .filter(|(path, _)| path.as_ref().starts_with(&camera))
        .map(|(path, size)| (path.as_ref().to_owned(), size))
        .collect();
    let mut result = Uncertainties::default();

    for asset in &inspection.assets {
        result.library_says_trashed += usize::from(asset.trashed == Some(true));
        result.library_says_hidden += usize::from(asset.hidden == Some(true));
        result.library_says_edited += usize::from(asset.edited == Some(true));
        // The phone deletes the file of a trashed asset, so its absence says nothing.
        if asset.trashed == Some(true) {
            continue;
        }
        match (on_disk.get(&asset.path), asset.original_size) {
            (None, _) => result.possibly_missing.push(PossiblyMissing {
                path: asset.path.clone(),
                library_says_local: asset.local,
            }),
            (Some(&size), Some(original))
                if size.saturating_mul(100) < original.saturating_mul(SMALLER_PERCENT) =>
            {
                result.possibly_optimized.push(PossiblyOptimized {
                    path: asset.path.clone(),
                    on_disk: size,
                    library_original: original,
                });
            }
            _ => {}
        }
    }

    // Live Photo videos and edit sidecars are not assets of their own, so files are
    // matched by folder and name without extension.
    let listed: HashSet<String> = media::group(inspection.assets.iter().map(|a| a.path.as_str()))
        .into_keys()
        .collect();
    for (key, parts) in media::group(on_disk.keys().map(String::as_str)) {
        if !listed.contains(&key) {
            result
                .possibly_unlisted
                .extend(parts.into_iter().map(|(_, path)| path.to_owned()));
        }
    }
    result.possibly_missing.sort_by(|a, b| a.path.cmp(&b.path));
    result
        .possibly_optimized
        .sort_by(|a, b| a.path.cmp(&b.path));
    result.possibly_unlisted.sort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::FolderSource;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    static GO: AtomicBool = AtomicBool::new(false);

    #[derive(Default, Clone)]
    struct Row {
        dir: String,
        file: String,
        created: Option<f64>,
        kind: Option<i64>,
        adjusted: Option<i64>,
        hidden: Option<i64>,
        trashed: Option<i64>,
        size: Option<i64>,
        local: Option<i64>,
    }

    fn row(dir: &str, file: &str) -> Row {
        Row {
            dir: dir.into(),
            file: file.into(),
            ..Row::default()
        }
    }

    /// A full-featured row: every optional column holds a value.
    fn full(file: &str) -> Row {
        Row {
            created: Some(700_000_000.5),
            kind: Some(1),
            adjusted: Some(1),
            hidden: Some(1),
            trashed: Some(0),
            size: Some(5000),
            local: Some(1),
            ..row("DCIM/100APPLE", file)
        }
    }

    fn create(db: &Connection, table: &str, adjust: &str, extra: bool) {
        let extra = if extra { ", ZFUTUREFIELD INTEGER" } else { "" };
        db.execute_batch(&format!(
            "CREATE TABLE {table} (Z_PK INTEGER PRIMARY KEY, ZDIRECTORY VARCHAR, ZFILENAME VARCHAR,
               ZDATECREATED TIMESTAMP, ZKIND INTEGER, {adjust} INTEGER, ZHIDDEN INTEGER,
               ZTRASHEDSTATE INTEGER{extra});
             CREATE TABLE ZADDITIONALASSETATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER,
               ZORIGINALFILESIZE INTEGER);
             CREATE TABLE ZINTERNALRESOURCE (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER,
               ZRESOURCETYPE INTEGER, ZLOCALAVAILABILITY INTEGER);"
        ))
        .unwrap();
    }

    fn insert(db: &Connection, table: &str, adjust: &str, key: i64, r: &Row) {
        db.execute(
            &format!(
                "INSERT INTO {table} (Z_PK, ZDIRECTORY, ZFILENAME, ZDATECREATED, ZKIND, {adjust},
                   ZHIDDEN, ZTRASHEDSTATE) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
            ),
            rusqlite::params![
                key, r.dir, r.file, r.created, r.kind, r.adjusted, r.hidden, r.trashed
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO ZADDITIONALASSETATTRIBUTES (ZASSET, ZORIGINALFILESIZE) VALUES (?1, ?2)",
            rusqlite::params![key, r.size],
        )
        .unwrap();
        // A thumbnail is local whatever the original does.
        db.execute(
            "INSERT INTO ZINTERNALRESOURCE (ZASSET, ZRESOURCETYPE, ZLOCALAVAILABILITY)
             VALUES (?1, 5, 1), (?1, 0, ?2)",
            rusqlite::params![key, r.local],
        )
        .unwrap();
    }

    fn build(path: &Path, table: &str, adjust: &str, extra: bool, rows: &[Row]) {
        let db = Connection::open(path).unwrap();
        create(&db, table, adjust, extra);
        let tx = db.unchecked_transaction().unwrap();
        for (key, r) in (1..).zip(rows) {
            insert(&db, table, adjust, key, r);
        }
        tx.commit().unwrap();
    }

    fn inspect_rows(table: &str, adjust: &str, extra: bool, rows: &[Row]) -> Inspection {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Photos.sqlite");
        build(&path, table, adjust, extra, rows);
        inspect(&path).unwrap()
    }

    fn put(root: &Path, name: &str, bytes: &[u8]) {
        let path = root.join(DIRECTORY).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn assert_no_copies(folder: &Path) {
        assert_eq!(fs::read_dir(folder).unwrap().count(), 0);
    }

    /// Runs `on_read` before every read, so a test can make the phone write meanwhile.
    struct Busy<F> {
        inner: FolderSource,
        on_read: F,
    }

    impl<F: FnMut(&str) + Send> Source for Busy<F> {
        fn list(&mut self, folder: &str) -> Result<Vec<String>, SourceError> {
            self.inner.list(folder)
        }
        fn stat(&mut self, path: &str) -> Result<Meta, SourceError> {
            self.inner.stat(path)
        }
        fn read(
            &mut self,
            path: &str,
            offset: u64,
            sink: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
        ) -> Result<(), SourceError> {
            (self.on_read)(path);
            self.inner.read(path, offset, sink)
        }
    }

    #[test]
    fn ios13_layout() {
        let r = inspect_rows(
            "ZGENERICASSET",
            "ZHASADJUSTMENTS",
            false,
            &[full("IMG_0001.MOV")],
        );
        assert!(r.not_offered.is_empty());
        assert_eq!(
            r.assets,
            [Asset {
                path: "DCIM/100APPLE/IMG_0001.MOV".into(),
                created_ms: Some(1_678_307_200_500),
                kind: Kind::Video,
                edited: Some(true),
                hidden: Some(true),
                trashed: Some(false),
                original_size: Some(5000),
                local: Some(true),
            }]
        );
    }

    #[test]
    fn ios14_to_15_layout_uses_the_adjustment_state() {
        let r = inspect_rows(
            "ZASSET",
            "ZADJUSTMENTSSTATE",
            false,
            &[full("IMG_0001.HEIC")],
        );
        assert!(r.not_offered.is_empty());
        assert_eq!(r.assets[0].edited, Some(true));
    }

    #[test]
    fn ios16_layout_with_an_unknown_extra_column() {
        let mut gone = full("IMG_0002.HEIC");
        gone.local = Some(-1);
        let r = inspect_rows(
            "ZASSET",
            "ZHASADJUSTMENTS",
            true,
            &[full("IMG_0001.HEIC"), gone],
        );
        assert!(r.not_offered.is_empty());
        assert_eq!(r.assets.len(), 2);
        assert_eq!(r.assets[0].kind, Kind::Video);
        assert_eq!(r.assets[1].local, Some(false));
    }

    #[test]
    fn most_columns_missing_means_unknown_not_false() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Photos.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE ZASSET (Z_PK INTEGER PRIMARY KEY, ZDIRECTORY VARCHAR, ZFILENAME VARCHAR);
             INSERT INTO ZASSET VALUES (1, 'DCIM/100APPLE', 'IMG_0001.JPG');",
        )
        .unwrap();
        drop(db);
        let r = inspect(&path).unwrap();
        assert_eq!(r.not_offered.len(), 7);
        let a = &r.assets[0];
        assert_eq!(a.path, "DCIM/100APPLE/IMG_0001.JPG");
        assert_eq!(
            (
                a.created_ms,
                a.kind,
                a.edited,
                a.hidden,
                a.trashed,
                a.original_size,
                a.local
            ),
            (None, Kind::Unknown, None, None, None, None, None)
        );
    }

    #[test]
    fn null_values_are_unknown_in_every_optional_column() {
        let r = inspect_rows(
            "ZASSET",
            "ZHASADJUSTMENTS",
            false,
            &[row("DCIM/100APPLE", "IMG_0001.JPG")],
        );
        assert!(r.not_offered.is_empty());
        let a = &r.assets[0];
        assert_eq!(
            (
                a.created_ms,
                a.kind,
                a.edited,
                a.hidden,
                a.trashed,
                a.original_size,
                a.local
            ),
            (None, Kind::Unknown, None, None, None, None, None)
        );
    }

    #[test]
    fn a_database_without_an_asset_table_is_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Photos.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE ZASSET (Z_PK INTEGER, ZFILENAME VARCHAR)")
            .unwrap();
        assert!(matches!(inspect(&path), Err(PhotosError::Unsupported)));
    }

    #[test]
    fn hostile_paths_are_rejected_and_counted() {
        let rows = [
            row("../../etc", "passwd"),
            row("/etc", "passwd"),
            row("DCIM/100APPLE", "../../x"),
            row("DCIM", ""),
            Row {
                dir: String::new(),
                ..row("", "IMG_0001.JPG")
            },
            row("DCIM/100APPLE", "IMG_0002.JPG"),
        ];
        let r = inspect_rows("ZASSET", "ZHASADJUSTMENTS", false, &rows);
        assert_eq!(r.rejected, 5);
        assert_eq!(r.assets.len(), 1);
        assert_eq!(r.assets[0].path, "DCIM/100APPLE/IMG_0002.JPG");
    }

    #[test]
    fn garbage_and_truncated_files_are_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage.sqlite");
        fs::write(&garbage, vec![0x5a; 20_000]).unwrap();
        assert!(matches!(inspect(&garbage), Err(PhotosError::Corrupt(_))));

        let whole = dir.path().join("whole.sqlite");
        let rows: Vec<Row> = (0..2000)
            .map(|i| full(&format!("IMG_{i:04}.HEIC")))
            .collect();
        build(&whole, "ZASSET", "ZHASADJUSTMENTS", false, &rows);
        let bytes = fs::read(&whole).unwrap();
        let cut = dir.path().join("cut.sqlite");
        fs::write(&cut, &bytes[..bytes.len() / 2 + 100]).unwrap();
        assert!(matches!(inspect(&cut), Err(PhotosError::Corrupt(_))));
    }

    #[test]
    fn newest_rows_that_live_only_in_the_log_are_read() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DIRECTORY).join("Photos.sqlite");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        build(
            &path,
            "ZASSET",
            "ZHASADJUSTMENTS",
            false,
            &[full("IMG_0001.HEIC")],
        );
        // The phone keeps its connection open, so the log is never folded back.
        let phone = Connection::open(&path).unwrap();
        phone.pragma_update(None, "journal_mode", "WAL").unwrap();
        phone.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        insert(
            &phone,
            "ZASSET",
            "ZHASADJUSTMENTS",
            2,
            &full("IMG_0002.HEIC"),
        );
        insert(
            &phone,
            "ZASSET",
            "ZHASADJUSTMENTS",
            3,
            &full("IMG_0003.HEIC"),
        );

        let copy = tempfile::tempdir().unwrap();
        let fetched = fetch(&mut FolderSource::new(root.path()), copy.path(), &GO).unwrap();
        let Fetched::Database(database) = fetched else {
            panic!("no database")
        };
        assert!(fs::metadata(copy.path().join(NAMES[1])).unwrap().len() > 0);
        assert!(copy.path().join(NAMES[2]).exists());
        assert_eq!(inspect(&database).unwrap().assets.len(), 3);
        // The phone's own files are untouched by reading the copy.
        assert_eq!(
            phone
                .query_row("SELECT count(*) FROM ZASSET", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
    }

    #[test]
    fn copies_are_private() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), NAMES[0], b"db");
        put(root.path(), NAMES[1], b"wal");
        let copy = tempfile::tempdir().unwrap();
        fetch(&mut FolderSource::new(root.path()), copy.path(), &GO).unwrap();
        for name in &NAMES[..2] {
            let mode = fs::metadata(copy.path().join(name))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!copy.path().join(NAMES[2]).exists());
    }

    #[test]
    fn a_missing_database_is_a_normal_outcome() {
        let root = tempfile::tempdir().unwrap();
        let copy = tempfile::tempdir().unwrap();
        let mut source = FolderSource::new(root.path());
        assert_eq!(
            fetch(&mut source, copy.path(), &GO).unwrap(),
            Fetched::Absent
        );
        // A log without its database is no library either.
        put(root.path(), NAMES[1], b"wal");
        assert_eq!(
            fetch(&mut source, copy.path(), &GO).unwrap(),
            Fetched::Absent
        );
        assert_no_copies(copy.path());
    }

    #[test]
    fn a_source_that_settles_is_copied_again() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), NAMES[0], &[1; 1000]);
        let phone = root.path().to_owned();
        let mut reads = 0;
        let mut source = Busy {
            inner: FolderSource::new(root.path()),
            on_read: |_: &str| {
                reads += 1;
                if reads == 1 {
                    // A log appears while the first copy is running.
                    put(&phone, NAMES[1], &[2; 50]);
                }
            },
        };
        let copy = tempfile::tempdir().unwrap();
        let Fetched::Database(database) = fetch(&mut source, copy.path(), &GO).unwrap() else {
            panic!("no database")
        };
        assert_eq!(fs::read(database).unwrap(), [1; 1000]);
        assert_eq!(fs::read(copy.path().join(NAMES[1])).unwrap(), [2; 50]);
    }

    #[test]
    fn a_source_that_never_settles_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), NAMES[0], &[1; 1000]);
        let phone = root.path().to_owned();
        let mut size = 1000;
        let mut source = Busy {
            inner: FolderSource::new(root.path()),
            on_read: |_: &str| {
                size += 1;
                put(&phone, NAMES[0], &vec![1; size]);
            },
        };
        let copy = tempfile::tempdir().unwrap();
        let result = fetch(&mut source, copy.path(), &GO);
        assert!(matches!(result, Err(PhotosError::Unstable)));
        assert_no_copies(copy.path());
    }

    #[test]
    fn a_failure_on_the_log_removes_the_database_copy_too() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), NAMES[0], b"db");
        put(root.path(), NAMES[1], b"wal");
        // A link is refused by FolderSource.
        fs::remove_file(root.path().join(DIRECTORY).join(NAMES[1])).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", root.path().join(DIRECTORY).join(NAMES[1]))
            .unwrap();
        let copy = tempfile::tempdir().unwrap();
        let result = fetch(&mut FolderSource::new(root.path()), copy.path(), &GO);
        assert!(matches!(
            result,
            Err(PhotosError::Source(SourceError::Denied))
        ));
        assert_no_copies(copy.path());
    }

    #[test]
    fn the_stop_flag_ends_the_copy_and_removes_it() {
        let root = tempfile::tempdir().unwrap();
        put(root.path(), NAMES[0], &[1; 1000]);
        let copy = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(true);
        let result = fetch(&mut FolderSource::new(root.path()), copy.path(), &stop);
        assert!(matches!(result, Err(PhotosError::Stopped)));
        assert_no_copies(copy.path());

        // Stopped halfway, after the first chunk was already written.
        let stop = AtomicBool::new(false);
        let mut source = Busy {
            inner: FolderSource::new(root.path()),
            on_read: |_: &str| stop.store(true, Ordering::Relaxed),
        };
        let result = fetch(&mut source, copy.path(), &stop);
        assert!(matches!(result, Err(PhotosError::Stopped)));
        assert_no_copies(copy.path());
    }

    fn asset(path: &str) -> Asset {
        Asset {
            path: path.into(),
            created_ms: None,
            kind: Kind::Photo,
            edited: None,
            hidden: None,
            trashed: None,
            original_size: None,
            local: None,
        }
    }

    #[test]
    fn compare_reports_hints_and_leaves_trashed_assets_out() {
        let mut trashed = asset("DCIM/100APPLE/IMG_0002.JPG");
        trashed.trashed = Some(true);
        let mut cloud = asset("DCIM/100APPLE/IMG_0003.HEIC");
        cloud.local = Some(false);
        let mut optimized = asset("DCIM/100APPLE/IMG_0004.HEIC");
        optimized.original_size = Some(1000);
        let mut fine = asset("DCIM/100APPLE/IMG_0005.HEIC");
        fine.original_size = Some(1000);
        fine.hidden = Some(true);
        fine.edited = Some(true);
        let inspection = Inspection {
            assets: vec![
                asset("DCIM/100APPLE/IMG_0001.JPG"),
                trashed,
                cloud,
                optimized,
                fine,
            ],
            ..Inspection::default()
        };
        let files = [
            ("DCIM/100APPLE/IMG_0004.HEIC", 400),
            ("DCIM/100APPLE/IMG_0005.HEIC", 950),
            // The motion half of a live photo belongs to the listed still.
            ("DCIM/100APPLE/IMG_0005.MOV", 10),
            ("DCIM/100APPLE/IMG_0009.JPG", 10),
            (
                "PhotoData/Mutations/DCIM/100APPLE/IMG_0005/Adjustments/FullSizeRender.heic",
                10,
            ),
        ];
        let u = compare(&inspection, files);
        let missing: Vec<_> = u
            .possibly_missing
            .iter()
            .map(|m| (&*m.path, m.library_says_local))
            .collect();
        assert_eq!(
            missing,
            [
                ("DCIM/100APPLE/IMG_0001.JPG", None),
                ("DCIM/100APPLE/IMG_0003.HEIC", Some(false))
            ]
        );
        assert_eq!(u.possibly_optimized.len(), 1);
        assert_eq!(u.possibly_optimized[0].path, "DCIM/100APPLE/IMG_0004.HEIC");
        assert_eq!(u.possibly_unlisted, ["DCIM/100APPLE/IMG_0009.JPG"]);
        assert_eq!(
            (
                u.library_says_trashed,
                u.library_says_hidden,
                u.library_says_edited
            ),
            (1, 1, 1)
        );
    }

    /// `cargo test -p orchard-core photos::tests::a_hundred_thousand -- --ignored --nocapture`
    #[test]
    #[ignore = "measures time"]
    fn a_hundred_thousand_assets() {
        const N: usize = 100_000;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DIRECTORY).join("Photos.sqlite");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let rows: Vec<Row> = (0..N)
            .map(|i| Row {
                size: Some(5000),
                ..full(&format!("IMG_{i:06}.HEIC"))
            })
            .collect();
        build(&path, "ZASSET", "ZHASADJUSTMENTS", false, &rows);

        let copy = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let Fetched::Database(database) =
            fetch(&mut FolderSource::new(root.path()), copy.path(), &GO).unwrap()
        else {
            panic!("no database")
        };
        let fetched = start.elapsed();
        let inspection = inspect(&database).unwrap();
        let inspected = start.elapsed();
        let files = (0..N * 9 / 10).map(|i| (format!("DCIM/100APPLE/IMG_{i:06}.HEIC"), 5000));
        let hints = compare(&inspection, files);
        eprintln!(
            "{N} assets: fetch {fetched:?}, inspect {:?}, compare {:?}",
            inspected - fetched,
            start.elapsed() - inspected
        );
        assert_eq!(inspection.assets.len(), N);
        assert_eq!(hints.possibly_missing.len(), N / 10);
    }
}
