//! Looks into a device backup without changing it. What is encrypted is only ever decrypted
//! in memory, unless somebody extracts a file.

use std::collections::HashMap;
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use aes::Aes256;
use aes::cipher::{BlockDecryptMut, KeyIvInit, generic_array::GenericArray};
use aes_kw::KekAes256;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use plist::stream::{Event, Reader};
use plist::{Dictionary, Value};
use rusqlite::limits::Limit;
use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::Sha256;

type Key = [u8; 32];
type Decryptor = cbc::Decryptor<Aes256>;

const BLOCK: usize = 16;
/// Blocks that are read at once.
const CHUNK: usize = 256 * 1024;
/// Lists and databases are held in memory, and a broken one must not take all of it.
const LARGEST: u64 = 2 * 1024 * 1024 * 1024;
/// Devices use ten million. More would only keep the computer busy.
const MOST_ROUNDS: u32 = 50_000_000;
/// The years 1 to 9999 in Unix milliseconds. Nothing can show others.
pub(crate) const EARLIEST: i64 = -62_135_596_800_000;
pub(crate) const LATEST: i64 = 253_402_300_799_000;
/// The class of a key that the password of the backup protects.
const BY_PASSWORD: u32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum ContentsError {
    #[error("the backup cannot be read: {0}")]
    Io(#[from] io::Error),
    #[error("this backup is encrypted and needs its password")]
    NeedsPassword,
    #[error("the password is wrong")]
    WrongPassword,
    #[error("backups in the format of iOS 9 and earlier are not supported")]
    TooOld,
    #[error("{0} is not in this backup")]
    Missing(String),
    #[error("devices put calls only into encrypted backups, and this one is not encrypted")]
    OnlyEncrypted,
    #[error("a part of the backup is damaged: {0}")]
    Damaged(&'static str),
    #[error("a list in the backup has an unknown format: {0}")]
    Format(rusqlite::Error),
    #[error("stopped")]
    Stopped,
}

impl From<rusqlite::Error> for ContentsError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase, TooBig};
        match error.sqlite_error_code() {
            Some(DatabaseCorrupt | NotADatabase | TooBig) => BAD_DATABASE,
            _ => Self::Format(error),
        }
    }
}

const BAD_DATABASE: ContentsError = ContentsError::Damaged("a database cannot be read");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export, rename = "StoredKind"))]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Folder,
    Link,
}

/// Something that the device put into the backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    id: String,
    pub domain: String,
    /// Below the domain, without a slash at the start.
    pub path: String,
    pub kind: Kind,
    /// When the device made its list. A database in use may have been stored with another size.
    pub size: u64,
    /// Unix milliseconds.
    pub modified: i64,
    /// The class that protects the key of the file, and the wrapped key.
    key: Option<(u32, Vec<u8>)>,
}

/// How much one app or one part of the system takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Domain {
    pub name: String,
    pub files: u64,
    pub bytes: u64,
}

impl Stored {
    #[cfg(test)]
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

pub struct Contents {
    /// Not kept open, because that would keep its drive from being removed.
    folder: PathBuf,
    list: Mutex<Connection>,
    keys: Option<HashMap<u32, Key>>,
    /// The apps that were on the device, by their identifiers.
    pub apps: Vec<String>,
}

/// Keys never show up in a log.
impl std::fmt::Debug for Contents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Contents").finish_non_exhaustive()
    }
}

impl Contents {
    /// The folder is the one with `Manifest.plist`. Takes seconds if there is a password.
    pub fn open(folder: &Path, password: Option<&str>) -> Result<Self, ContentsError> {
        let data = Dir::open_ambient_dir(folder, ambient_authority())?;
        let manifest = read_plist(&data, "Manifest.plist")?;
        if !data.is_file("Manifest.db") {
            return Err(if data.is_file("Manifest.mbdb") {
                ContentsError::TooOld
            } else {
                ContentsError::Damaged("the list of its files is missing")
            });
        }
        let encrypted = manifest.get("IsEncrypted").and_then(Value::as_boolean);
        let mut list = read_whole(&data, "Manifest.db")?;
        let keys = if encrypted == Some(true) {
            let password = password.ok_or(ContentsError::NeedsPassword)?;
            let bag = manifest.get("BackupKeyBag").and_then(Value::as_data);
            let keys = unlock(bag.ok_or(NO_KEYS)?, password)?;
            let wrapped = manifest.get("ManifestKey").and_then(Value::as_data);
            let (class, wrapped) = split_key(wrapped.ok_or(NO_KEYS)?).ok_or(NO_KEYS)?;
            let key = unwrap(keys.get(&class).ok_or(NO_KEYS)?, wrapped).ok_or(NO_KEYS)?;
            decrypt_in_place(&key, &mut list)?;
            Some(keys)
        } else {
            None
        };
        let list = open_database(list)?;
        if !has_table(&list, "Files")? {
            return Err(ContentsError::Damaged(
                "the list of its files cannot be read",
            ));
        }
        let apps = manifest.get("Applications").and_then(Value::as_dictionary);
        // The list also names the extensions of every app and the folders that apps share.
        let is_app = |about: &Value| {
            let about = about.as_dictionary();
            let class = about.and_then(|about| about.get("ContainerContentClass"));
            class.is_none_or(|class| class.as_string() == Some("Data/Application"))
        };
        let apps = apps.map(|apps| {
            let apps = apps.iter().filter(|(_, about)| is_app(about));
            apps.map(|(id, _)| id.clone()).collect()
        });
        Ok(Self {
            folder: folder.to_owned(),
            list: Mutex::new(list),
            keys,
            apps: apps.unwrap_or_default(),
        })
    }

    fn list(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_encrypted(&self) -> bool {
        self.keys.is_some()
    }

    pub fn find(&self, domain: &str, path: &str) -> Result<Option<Stored>, ContentsError> {
        let query = "SELECT fileID, domain, relativePath, flags, file FROM Files
                     WHERE domain = ?1 AND relativePath = ?2";
        let row = self.list().query_row(query, [domain, path], entry);
        Ok(row.optional()?.flatten())
    }

    /// What is directly inside a folder, sorted by name. `more` says that some was left out.
    pub fn folder(
        &self,
        domain: &str,
        path: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<Stored>, bool), ContentsError> {
        // The text after the slash and before the next possible one.
        let (from, to) = match path {
            "" => (String::new(), "\u{10ffff}".to_owned()),
            path => (format!("{path}/"), format!("{path}0")),
        };
        let query = "SELECT fileID, domain, relativePath, flags, file FROM Files
                     WHERE domain = ?1 AND relativePath > ?2 AND relativePath < ?3
                       AND instr(substr(relativePath, length(?2) + 1), '/') = 0
                     ORDER BY relativePath LIMIT ?4 OFFSET ?5";
        let limit = i64::try_from(limit).unwrap_or(i64::MAX).min(i64::MAX - 1);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let list = self.list();
        let mut rows = list.prepare_cached(query)?;
        let rows = rows.query_map((domain, from, to, limit + 1, offset), entry)?;
        let mut found: Vec<Stored> = Vec::new();
        let mut seen = 0;
        for row in rows {
            seen += 1;
            if seen <= limit {
                found.extend(row?);
            }
        }
        Ok((found, seen > limit))
    }

    /// Every file of a domain below a path.
    pub fn below(&self, domain: &str, path: &str) -> Result<Vec<Stored>, ContentsError> {
        let query = "SELECT fileID, domain, relativePath, flags, file FROM Files
                     WHERE domain = ?1 AND flags = 1
                       AND (?2 = '' OR substr(relativePath, 1, length(?2) + 1) = ?2 || '/')
                     ORDER BY relativePath";
        let list = self.list();
        let mut rows = list.prepare_cached(query)?;
        let rows = rows.query_map([domain, path], entry)?;
        let found: Result<Vec<_>, _> = rows.collect();
        Ok(found?.into_iter().flatten().collect())
    }

    /// All domains, the largest first.
    pub fn domains(&self) -> Result<Vec<Domain>, ContentsError> {
        let query = "SELECT fileID, domain, relativePath, flags, file FROM Files WHERE flags = 1";
        let list = self.list();
        let mut rows = list.prepare(query)?;
        let mut found: HashMap<String, (u64, u64)> = HashMap::new();
        for stored in rows.query_map([], entry)? {
            let Some(stored) = stored? else { continue };
            let (files, bytes) = found.entry(stored.domain).or_default();
            *files += 1;
            *bytes = bytes.saturating_add(stored.size);
        }
        let mut found: Vec<Domain> = found
            .into_iter()
            .map(|(name, (files, bytes))| Domain { name, files, bytes })
            .collect();
        found.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
        Ok(found)
    }

    /// Writes the contents of a file and tells how many bytes that were.
    pub fn extract(
        &self,
        stored: &Stored,
        to: &mut dyn Write,
        stop: &AtomicBool,
    ) -> Result<u64, ContentsError> {
        let missing = || ContentsError::Missing(stored.path.clone());
        let id = &stored.id;
        let is_id = id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit());
        if stored.kind != Kind::File || !is_id {
            return Err(missing());
        }
        let data = Dir::open_ambient_dir(&self.folder, ambient_authority())?;
        let file = data.open(format!("{}/{id}", &id[..2]));
        let mut file = file.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => missing(),
            _ => error.into(),
        })?;
        let mut decryptor = match (&self.keys, &stored.key) {
            (Some(keys), Some((class, wrapped))) => {
                let key = keys.get(class).and_then(|key| unwrap(key, wrapped));
                Some(cipher(
                    &key.ok_or(ContentsError::Damaged("the key of a file"))?,
                ))
            }
            (Some(_), None) if stored.size > 0 => {
                return Err(ContentsError::Damaged("a file has no key"));
            }
            _ => None,
        };
        let length = file.metadata()?.len();
        if length == 0 && stored.size > 0 {
            return Err(ContentsError::Damaged("a file is empty"));
        }
        if decryptor.is_some() && !length.is_multiple_of(BLOCK as u64) {
            return Err(ContentsError::Damaged("a file ends too early"));
        }
        let mut left = length;
        let mut written = 0;
        let mut chunk = vec![0; CHUNK];
        while left > 0 {
            if stop.load(Ordering::Relaxed) {
                return Err(ContentsError::Stopped);
            }
            let wanted = usize::try_from(left).unwrap_or(usize::MAX).min(CHUNK);
            let part = &mut chunk[..wanted];
            if fill(&mut file, part)? < wanted {
                return Err(ContentsError::Damaged("a file ends too early"));
            }
            left -= wanted as u64;
            let mut whole = wanted;
            if let Some(decryptor) = &mut decryptor {
                decrypt(decryptor, part);
                if left == 0 {
                    whole -= match filling(part) {
                        Some(count) => count,
                        None if length == stored.size => 0,
                        None => return Err(ContentsError::Damaged("a file ends too early")),
                    };
                }
            }
            to.write_all(&part[..whole])?;
            written += whole as u64;
        }
        Ok(written)
    }

    pub fn read(&self, stored: &Stored) -> Result<Vec<u8>, ContentsError> {
        if stored.size > LARGEST {
            return Err(ContentsError::Damaged("a file is too large to be read"));
        }
        let mut content = Bounded(Vec::new());
        self.extract(stored, &mut content, &AtomicBool::new(false))?;
        let content = content.0;
        Ok(content)
    }

    /// Opens a database of an app in memory. `None` if the backup has none there.
    pub fn database(&self, domain: &str, path: &str) -> Result<Option<Connection>, ContentsError> {
        match self.find(domain, path)? {
            Some(stored) => Ok(Some(open_database(self.read(&stored)?)?)),
            None => Ok(None),
        }
    }
}

const NO_KEYS: ContentsError = ContentsError::Damaged("its keys cannot be read");

/// `None` for something that is neither a file, a folder nor a link.
fn entry(row: &Row) -> rusqlite::Result<Option<Stored>> {
    let kind = match row.get::<_, i64>(3)? {
        1 => Kind::File,
        2 => Kind::Folder,
        4 => Kind::Link,
        _ => return Ok(None),
    };
    let about: Option<Vec<u8>> = row.get(4)?;
    let about = about.and_then(|about| property_list(&about));
    let about = about.as_ref().and_then(Record::new);
    let number = |name| about.as_ref().and_then(|about| about.number(name));
    let key = about.as_ref().and_then(|about| about.data("EncryptionKey"));
    Ok(Some(Stored {
        id: row.get(0)?,
        domain: row.get(1)?,
        path: row.get(2)?,
        kind,
        size: number("Size").and_then(|n| n.try_into().ok()).unwrap_or(0),
        modified: number("LastModified")
            .unwrap_or(0)
            .saturating_mul(1000)
            .clamp(EARLIEST, LATEST),
        key: key
            .and_then(split_key)
            .map(|(class, key)| (class, key.to_vec())),
    }))
}

/// An object that was stored with references between its parts.
struct Record<'a> {
    all: &'a [Value],
    root: &'a Dictionary,
}

impl<'a> Record<'a> {
    fn new(value: &'a Value) -> Option<Self> {
        let value = value.as_dictionary()?;
        let all = value.get("$objects")?.as_array()?.as_slice();
        let root = value.get("$top")?.as_dictionary()?.get("root")?.as_uid()?;
        let root = all.get(usize::try_from(root.get()).ok()?)?;
        Some(Self {
            all,
            root: root.as_dictionary()?,
        })
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        let value = self.root.get(name)?;
        match value.as_uid() {
            Some(at) => self.all.get(usize::try_from(at.get()).ok()?),
            None => Some(value),
        }
    }

    fn number(&self, name: &str) -> Option<i64> {
        self.get(name)?.as_signed_integer()
    }

    fn data(&self, name: &str) -> Option<&'a [u8]> {
        let value = self.get(name)?;
        let inner = value.as_dictionary().and_then(|d| d.get("NS.data"));
        inner.unwrap_or(value).as_data()
    }
}

/// The number of a class comes before the key that it wraps.
fn split_key(data: &[u8]) -> Option<(u32, &[u8])> {
    let (class, key) = data.split_first_chunk::<4>()?;
    (key.len() == 40).then_some((u32::from_le_bytes(*class), key))
}

fn unwrap(by: &Key, wrapped: &[u8]) -> Option<Key> {
    let mut key = [0; 32];
    KekAes256::from(*by).unwrap(wrapped, &mut key).ok()?;
    Some(key)
}

fn cipher(key: &Key) -> Decryptor {
    Decryptor::new(key.into(), &[0; BLOCK].into())
}

fn decrypt(decryptor: &mut Decryptor, whole_blocks: &mut [u8]) {
    for block in whole_blocks.chunks_exact_mut(BLOCK) {
        decryptor.decrypt_block_mut(GenericArray::from_mut_slice(block));
    }
}

/// How many bytes only fill up the last block of an encrypted file. Each of them holds that
/// number, which also shows that the end is the real one.
fn filling(end: &[u8]) -> Option<usize> {
    let count = usize::from(*end.last()?);
    let is_whole = (1..=BLOCK).contains(&count)
        && end.len() >= count
        && end[end.len() - count..]
            .iter()
            .all(|b| usize::from(*b) == count);
    is_whole.then_some(count)
}

/// Memory for a file whose listed size may be wrong.
struct Bounded(Vec<u8>);

impl Write for Bounded {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if (self.0.len() + data.len()) as u64 > LARGEST {
            return Err(io::Error::other("a file is too large to be read"));
        }
        self.0.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The database knows its own length, so the blocks that fill it up do no harm.
fn decrypt_in_place(key: &Key, data: &mut [u8]) -> Result<(), ContentsError> {
    if data.is_empty() || !data.len().is_multiple_of(BLOCK) {
        return Err(ContentsError::Damaged(
            "the list of its files ends too early",
        ));
    }
    decrypt(&mut cipher(key), data);
    Ok(())
}

/// Finds the keys of all classes with the password.
fn unlock(bag: &[u8], password: &str) -> Result<HashMap<u32, Key>, ContentsError> {
    let mut about: HashMap<[u8; 4], &[u8]> = HashMap::new();
    // The class, how it is wrapped, and its wrapped key.
    let mut classes: Vec<(u32, u32, &[u8])> = Vec::new();
    let mut rest = bag;
    let mut in_classes = false;
    while !rest.is_empty() {
        let (name, after) = rest.split_first_chunk::<4>().ok_or(NO_KEYS)?;
        let (length, after) = after.split_first_chunk::<4>().ok_or(NO_KEYS)?;
        let length = u32::from_be_bytes(*length) as usize;
        let (value, after) = after.split_at_checked(length).ok_or(NO_KEYS)?;
        rest = after;
        let number = || value.try_into().map(u32::from_be_bytes).unwrap_or(0);
        match (name, classes.last_mut()) {
            // The first one names the whole bag, and each other one begins a class.
            (b"UUID", _) if about.contains_key(b"UUID") => {
                in_classes = true;
                classes.push((0, 0, &[]));
            }
            (b"CLAS", Some(class)) if in_classes => class.0 = number(),
            (b"WRAP", Some(class)) if in_classes => class.1 = number(),
            (b"WPKY", Some(class)) if in_classes => class.2 = value,
            _ if in_classes => {}
            _ => {
                about.insert(*name, value);
            }
        }
    }
    let rounds = |name: &[u8; 4]| -> Result<u32, ContentsError> {
        let value = about.get(name).and_then(|v| <[u8; 4]>::try_from(*v).ok());
        let rounds = u32::from_be_bytes(value.ok_or(NO_KEYS)?);
        (1..=MOST_ROUNDS)
            .contains(&rounds)
            .then_some(rounds)
            .ok_or(NO_KEYS)
    };
    let mut first: Key = [0; 32];
    // Added with iOS 10.2.
    let password = match about.get(b"DPSL") {
        Some(salt) => {
            let rounds = rounds(b"DPIC")?;
            pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut first);
            &first[..]
        }
        None => password.as_bytes(),
    };
    let salt = about.get(b"SALT").ok_or(NO_KEYS)?;
    let mut key: Key = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha1>(password, salt, rounds(b"ITER")?, &mut key);

    let by_password = classes
        .iter()
        .filter(|(_, wrap, key)| wrap & BY_PASSWORD != 0 && key.len() == 40);
    let keys: Option<HashMap<u32, Key>> = by_password
        .map(|(class, _, wrapped)| Some((*class, unwrap(&key, wrapped)?)))
        .collect();
    match keys {
        // Unwrapping proves the key, so it can only be the password.
        None => Err(ContentsError::WrongPassword),
        Some(keys) if keys.is_empty() => Err(NO_KEYS),
        Some(keys) => Ok(keys),
    }
}

fn read_whole(data: &Dir, name: &str) -> Result<Vec<u8>, ContentsError> {
    let mut content = Vec::new();
    data.open(name)?
        .take(LARGEST + 1)
        .read_to_end(&mut content)?;
    if content.len() as u64 > LARGEST {
        return Err(ContentsError::Damaged("a list is too large"));
    }
    Ok(content)
}

fn read_plist(data: &Dir, name: &str) -> Result<Dictionary, ContentsError> {
    let text = match data.read(name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ContentsError::Damaged(
                "a list that every backup has is missing",
            ));
        }
        text => text?,
    };
    let list = property_list(&text).and_then(Value::into_dictionary);
    list.ok_or(ContentsError::Damaged("one of its lists cannot be read"))
}

/// Lists can refer to the same part again and again, so a tiny one can stand for a list that
/// no computer has room for. That is found out before anything is built from it.
pub(crate) fn property_list(text: &[u8]) -> Option<Value> {
    const PARTS: usize = 2_000_000;
    const BYTES: usize = 256 * 1024 * 1024;
    let mut bytes = 0_usize;
    for (at, event) in Reader::new(Cursor::new(text)).enumerate() {
        bytes = bytes.saturating_add(match event.ok()? {
            Event::String(text) => text.len(),
            Event::Data(data) => data.len(),
            _ => 0,
        });
        if at >= PARTS || bytes > BYTES {
            return None;
        }
    }
    plist::from_bytes(text).ok()
}

/// Reads until the buffer is full or the file ends.
fn fill(file: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

fn open_database(mut content: Vec<u8>) -> Result<Connection, ContentsError> {
    if !content.starts_with(b"SQLite format 3\0") || content.len() < 100 {
        return Err(BAD_DATABASE);
    }
    let number = |at: usize| u32::from_be_bytes([0, 1, 2, 3].map(|n| content[at + n]));
    let page = match u16::from_be_bytes([content[16], content[17]]) {
        1 => 65536,
        size => u64::from(size),
    };
    // The count is only right if the last program that wrote it knew of it.
    let is_known = number(24) == number(92);
    if is_known && u64::from(number(28)) * page > content.len() as u64 {
        return Err(ContentsError::Damaged("a database ends too early"));
    }
    // A database in memory has no journal beside it, and would not open with this mark.
    content[18] = 1;
    content[19] = 1;
    let mut database = Connection::open_in_memory()?;
    database.pragma_update(None, "trusted_schema", false)?;
    // Otherwise large searches would leave decrypted data in files.
    database.pragma_update(None, "temp_store", "MEMORY")?;
    database.set_limit(Limit::SQLITE_LIMIT_LENGTH, 64 * 1024 * 1024)?;
    let size = content.len();
    database.deserialize_read_exact("main", content.as_slice(), size, true)?;
    Ok(database)
}

/// Views do not count, because they could make a search endless.
pub(crate) fn has_table(database: &Connection, name: &str) -> rusqlite::Result<bool> {
    let query = "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1";
    let found: i64 = database.query_row(query, [name], |row| row.get(0))?;
    Ok(found == 1)
}

/// Writes backups like a device does, with made-up contents.
#[cfg(any(test, feature = "fixture"))]
pub mod fixture {
    use std::path::Path;

    use aes::cipher::BlockEncryptMut;
    use plist::Uid;
    use sha1::Digest;

    use super::*;

    const CLASS: u32 = 3;
    const CLASS_KEY: Key = [7; 32];
    const FILE_KEY: Key = [9; 32];
    const ROUNDS: u32 = 1_000;

    fn wrap(by: &Key, key: &Key) -> Vec<u8> {
        let mut wrapped = vec![0; 40];
        KekAes256::from(*by).wrap(key, &mut wrapped).unwrap();
        wrapped
    }

    fn classed(key: &Key) -> Vec<u8> {
        [CLASS.to_le_bytes().to_vec(), wrap(&CLASS_KEY, key)].concat()
    }

    fn encrypt(key: &Key, content: &[u8]) -> Vec<u8> {
        let mut encryptor = cbc::Encryptor::<Aes256>::new(key.into(), &[0; BLOCK].into());
        let fill = BLOCK - content.len() % BLOCK;
        let mut content = [content, &vec![fill as u8; fill]].concat();
        for block in content.chunks_exact_mut(BLOCK) {
            encryptor.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        content
    }

    fn bag(password: &str) -> Vec<u8> {
        let mut first: Key = [0; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), b"first", ROUNDS, &mut first);
        let mut key: Key = [0; 32];
        pbkdf2::pbkdf2_hmac::<Sha1>(&first, b"second", ROUNDS, &mut key);
        let wrapped = wrap(&key, &CLASS_KEY);
        let number = |n: u32| n.to_be_bytes().to_vec();
        let mut bag = Vec::new();
        for (name, value) in [
            (b"VERS", number(5)),
            (b"TYPE", number(1)),
            (b"UUID", vec![1; 16]),
            (b"WRAP", number(1)),
            (b"SALT", b"second".to_vec()),
            (b"ITER", number(ROUNDS)),
            (b"DPWT", number(1)),
            (b"DPIC", number(ROUNDS)),
            (b"DPSL", b"first".to_vec()),
            (b"UUID", vec![2; 16]),
            (b"CLAS", number(CLASS)),
            (b"WRAP", number(2)),
            (b"KTYP", number(0)),
            (b"WPKY", wrapped),
            // Keys that only the device has are not of use here.
            (b"UUID", vec![3; 16]),
            (b"CLAS", number(6)),
            (b"WRAP", number(1)),
            (b"WPKY", vec![0; 40]),
        ] {
            bag.extend_from_slice(name);
            bag.extend_from_slice(&(value.len() as u32).to_be_bytes());
            bag.extend_from_slice(&value);
        }
        bag
    }

    fn record(size: usize, key: Option<Vec<u8>>) -> Vec<u8> {
        let mut root = Dictionary::new();
        root.insert("Size".into(), (size as u64).into());
        root.insert("LastModified".into(), 1_700_000_000_u64.into());
        root.insert("ProtectionClass".into(), u64::from(CLASS).into());
        let mut objects = vec!["$null".into()];
        let mut wrapped = Dictionary::new();
        if let Some(key) = key {
            root.insert("EncryptionKey".into(), Value::Uid(Uid::new(2)));
            wrapped.insert("NS.data".into(), Value::Data(key));
        }
        objects.extend([Value::Dictionary(root), Value::Dictionary(wrapped)]);
        let mut top = Dictionary::new();
        top.insert("root".into(), Value::Uid(Uid::new(1)));
        let mut all = Dictionary::new();
        all.insert("$top".into(), top.into());
        all.insert("$objects".into(), objects.into());
        let mut text = Vec::new();
        plist::to_writer_binary(&mut text, &all).unwrap();
        text
    }

    /// Files are given as domain, path and contents.
    pub fn write(folder: &Path, files: &[(&str, &str, Vec<u8>)], password: Option<&str>) {
        std::fs::create_dir_all(folder).unwrap();
        let mut list = Connection::open_in_memory().unwrap();
        list.execute_batch(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT,
                                 flags INTEGER, file BLOB)",
        )
        .unwrap();
        let add = |domain: &str, path: &str, flags: u8, about: Vec<u8>| -> String {
            let id: String = Sha1::digest(format!("{domain}-{path}"))
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let row = (&id, domain, path, flags, about);
            let query = "INSERT OR IGNORE INTO Files VALUES (?1, ?2, ?3, ?4, ?5)";
            list.execute(query, row).unwrap();
            id
        };
        for (domain, path, content) in files {
            for (at, _) in path.match_indices('/') {
                add(domain, &path[..at], 2, record(0, None));
            }
            let key = password.map(|_| classed(&FILE_KEY));
            let id = add(domain, path, 1, record(content.len(), key));
            let stored = match password {
                Some(_) => encrypt(&FILE_KEY, content),
                None => content.clone(),
            };
            std::fs::create_dir_all(folder.join(&id[..2])).unwrap();
            std::fs::write(folder.join(&id[..2]).join(&id), stored).unwrap();
        }
        let list = list.serialize("main").unwrap().to_vec();
        let mut manifest = Dictionary::new();
        manifest.insert("IsEncrypted".into(), password.is_some().into());
        manifest.insert("Version".into(), "10.0".into());
        let mut apps = Dictionary::new();
        for (domain, ..) in files {
            if let Some(app) = domain.strip_prefix("AppDomain-") {
                apps.insert(app.into(), Dictionary::new().into());
                let mut part = Dictionary::new();
                part.insert(
                    "ContainerContentClass".into(),
                    "Data/PluginKitPlugin".into(),
                );
                apps.insert(format!("{app}.widget"), part.into());
            }
        }
        manifest.insert("Applications".into(), apps.into());
        let list = if let Some(password) = password {
            manifest.insert("BackupKeyBag".into(), Value::Data(bag(password)));
            manifest.insert("ManifestKey".into(), Value::Data(classed(&FILE_KEY)));
            encrypt(&FILE_KEY, &list)
        } else {
            list
        };
        std::fs::write(folder.join("Manifest.db"), list).unwrap();
        plist::to_file_binary(folder.join("Manifest.plist"), &manifest).unwrap();
        let mut about = Dictionary::new();
        about.insert("Product Type".into(), "iPhone17,1".into());
        plist::to_file_binary(folder.join("Info.plist"), &about).unwrap();
        let mut status = Dictionary::new();
        status.insert("SnapshotState".into(), "finished".into());
        plist::to_file_binary(folder.join("Status.plist"), &status).unwrap();
    }

    /// The bytes of a database that these statements make.
    pub fn database(statements: &str) -> Vec<u8> {
        let mut database = Connection::open_in_memory().unwrap();
        database.execute_batch(statements).unwrap();
        let mut content = database.serialize("main").unwrap().to_vec();
        // Many apps use a journal beside their database.
        content[18] = 2;
        content[19] = 2;
        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static GO: AtomicBool = AtomicBool::new(false);

    fn dir(at: &tempfile::TempDir) -> Dir {
        Dir::open_ambient_dir(at.path(), ambient_authority()).unwrap()
    }

    fn files() -> Vec<(&'static str, &'static str, Vec<u8>)> {
        vec![
            (
                "AppDomain-org.example",
                "Documents/a.txt",
                b"hello".to_vec(),
            ),
            (
                "AppDomain-org.example",
                "Documents/b/c.txt",
                vec![85; CHUNK * 2],
            ),
            ("AppDomain-org.example", "Documents/b/empty", Vec::new()),
            ("AppDomain-org.example", "Documents.old", vec![1; 16]),
            (
                "HomeDomain",
                "x.db",
                fixture::database("CREATE TABLE t (a); INSERT INTO t VALUES (4)"),
            ),
        ]
    }

    #[test]
    fn plain_and_encrypted_backups_give_back_what_was_stored() {
        for password in [None, Some("pässword")] {
            let at = tempfile::tempdir().unwrap();
            fixture::write(at.path(), &files(), password);
            let contents = Contents::open(at.path(), password).unwrap();
            for (domain, path, content) in files() {
                let stored = contents.find(domain, path).unwrap().unwrap();
                assert_eq!(stored.size, content.len() as u64);
                assert!(contents.read(&stored).unwrap() == content, "{path}");
            }
            let names = |path| {
                let (found, more) = contents
                    .folder("AppDomain-org.example", path, 0, 10)
                    .unwrap();
                assert!(!more);
                found.into_iter().map(|s| s.path).collect::<Vec<_>>()
            };
            assert_eq!(names(""), ["Documents", "Documents.old"]);
            assert_eq!(names("Documents"), ["Documents/a.txt", "Documents/b"]);
            let (first, more) = contents
                .folder("AppDomain-org.example", "Documents/b", 0, 1)
                .unwrap();
            assert!(first.len() == 1 && more);
            let below = contents
                .below("AppDomain-org.example", "Documents")
                .unwrap();
            assert_eq!(below.len(), 3);
            assert_eq!(contents.domains().unwrap()[0].files, 4);
            assert_eq!(contents.apps, ["org.example"]);
            let database = contents.database("HomeDomain", "x.db").unwrap().unwrap();
            let four: i64 = database
                .query_row("SELECT a FROM t", [], |r| r.get(0))
                .unwrap();
            assert_eq!(four, 4);
            assert!(database.execute("DELETE FROM t", []).is_err());
            assert!(contents.database("HomeDomain", "y.db").unwrap().is_none());
        }
    }

    /// A device lists its files first, and stores databases that are in use later.
    #[test]
    fn a_file_that_changed_during_the_backup_is_read_as_it_was_stored() {
        for password in [None, Some("right")] {
            for listed in [0, 1, 15, 4096, 8192, 8208, 1_000_000] {
                let at = tempfile::tempdir().unwrap();
                let content = fixture::database("CREATE TABLE t (a); INSERT INTO t VALUES (4)");
                let files = [("HomeDomain", "x.db", content.clone())];
                fixture::write(at.path(), &files, password);
                let contents = Contents::open(at.path(), password).unwrap();
                let mut stored = contents.find("HomeDomain", "x.db").unwrap().unwrap();
                stored.size = listed;
                assert!(contents.read(&stored).unwrap() == content, "{listed}");
            }
        }
    }

    #[test]
    fn a_wrong_password_and_damage_are_told_apart() {
        let at = tempfile::tempdir().unwrap();
        fixture::write(at.path(), &files(), Some("right"));
        let open = |password| Contents::open(at.path(), password);
        assert!(matches!(open(None), Err(ContentsError::NeedsPassword)));
        for wrong in ["", "Right", "right "] {
            assert!(matches!(
                open(Some(wrong)),
                Err(ContentsError::WrongPassword)
            ));
        }
        let contents = open(Some("right")).unwrap();
        let stored = contents.find("AppDomain-org.example", "Documents/b/c.txt");
        let stored = stored.unwrap().unwrap();
        let file = at.path().join(&stored.id[..2]).join(&stored.id);
        let content = std::fs::read(&file).unwrap();
        for cut in [0, BLOCK, 100, content.len() / 2] {
            std::fs::write(&file, &content[..cut]).unwrap();
            assert!(matches!(
                contents.read(&stored),
                Err(ContentsError::Damaged(_))
            ));
        }
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(
            contents.read(&stored),
            Err(ContentsError::Missing(_))
        ));
        let stopped = AtomicBool::new(true);
        let other = contents.find("AppDomain-org.example", "Documents/a.txt");
        let other = other.unwrap().unwrap();
        assert!(matches!(
            contents.extract(&other, &mut Vec::new(), &stopped),
            Err(ContentsError::Stopped)
        ));
        assert_eq!(contents.extract(&other, &mut Vec::new(), &GO).unwrap(), 5);

        let list = std::fs::read(at.path().join("Manifest.db")).unwrap();
        let half = list.len() / 2 / 4096 * 4096;
        for bad in [&list[..0], &list[..50], &list[..half], &vec![0; 4096][..]] {
            std::fs::write(at.path().join("Manifest.db"), bad).unwrap();
            assert!(matches!(
                open(Some("right")),
                Err(ContentsError::Damaged(_))
            ));
        }
        std::fs::remove_file(at.path().join("Manifest.db")).unwrap();
        assert!(matches!(open(None), Err(ContentsError::Damaged(_))));
        std::fs::write(at.path().join("Manifest.mbdb"), b"").unwrap();
        assert!(matches!(open(None), Err(ContentsError::TooOld)));
    }

    /// Every array holds the next one twice.
    #[test]
    fn a_tiny_list_that_stands_for_a_huge_one_is_refused() {
        let list = |levels: u8| {
            let mut text = b"bplist00".to_vec();
            let mut offsets = Vec::new();
            for level in 0..levels {
                offsets.push(text.len() as u8);
                text.extend([0xa2, level + 1, level + 1]);
            }
            offsets.push(text.len() as u8);
            text.push(0x09);
            let table = text.len() as u64;
            text.extend(&offsets);
            text.extend([0, 0, 0, 0, 0, 0, 1, 1]);
            text.extend((offsets.len() as u64).to_be_bytes());
            text.extend(0_u64.to_be_bytes());
            text.extend(table.to_be_bytes());
            text
        };
        assert!(property_list(&list(3)).is_some());
        assert!(property_list(&list(60)).is_none());
    }

    #[test]
    fn decrypted_databases_never_use_files() {
        let database = open_database(fixture::database("CREATE TABLE t (a)")).unwrap();
        let store: i64 = database
            .query_row("PRAGMA temp_store", [], |row| row.get(0))
            .unwrap();
        assert_eq!(store, 2);
    }

    #[test]
    fn broken_keys_never_panic() {
        let at = tempfile::tempdir().unwrap();
        fixture::write(at.path(), &[], Some("right"));
        let manifest = read_plist(&dir(&at), "Manifest.plist").unwrap();
        let bag = manifest.get("BackupKeyBag").unwrap().as_data().unwrap();
        assert_eq!(unlock(bag, "right").unwrap().len(), 1);
        for end in 0..bag.len() {
            assert!(unlock(&bag[..end], "right").is_err() || end >= bag.len() - 96);
        }
        let mut endless = bag.to_vec();
        let at = endless.windows(4).position(|w| w == b"DPIC").unwrap();
        endless[at + 8..at + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            unlock(&endless, "right"),
            Err(ContentsError::Damaged(_))
        ));
    }
}
