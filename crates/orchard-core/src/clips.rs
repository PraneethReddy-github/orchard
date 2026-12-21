//! The clipboard history. It lives in a database of its own, which exists only in memory
//! until the user asks to keep it.

use std::fmt;
use std::fs::OpenOptions;
use std::io::Cursor;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use image::{ImageDecoder, ImageReader};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::preview;
use crate::store::StoreError;

/// Everything stored may take this much, pinned entries included.
const MAX_TOTAL: i64 = 256 * 1024 * 1024;
/// Pinned entries must leave this much for new ones.
const RESERVE: i64 = 32 * 1024 * 1024;
/// Larger pictures are refused before they are decoded.
const MAX_PIXELS: u64 = 64_000_000;
const THUMBNAIL: u32 = 320;
/// Characters of a text that a list shows.
const PREVIEW: usize = 400;
const DAY: i64 = 24 * 60 * 60 * 1000;

const SCHEMA: &str = "
CREATE TABLE clip (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL,
  -- What a list shows. Empty for images.
  text TEXT NOT NULL,
  -- What a search looks at: the text in lower case.
  folded TEXT NOT NULL,
  html TEXT,
  mime TEXT,
  image BLOB,
  -- A small JPEG, made once when the picture arrived.
  thumb BLOB,
  -- The paths of a file list as a JSON array, because a name may hold a newline.
  files TEXT,
  bytes INTEGER NOT NULL,
  digest BLOB NOT NULL UNIQUE,
  -- Name of the phone or tablet it came from. NULL for this computer.
  origin TEXT,
  at INTEGER NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX clip_order ON clip (pinned DESC, at DESC);
PRAGMA user_version = 2;
";

/// Text that a `Debug` print never shows, for requests and answers that carry contents.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Hidden(pub String);

impl fmt::Debug for Hidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Pinned entries already take the room.
    #[error("there is not enough room next to the pinned entries")]
    NoRoom,
    #[error("no picture can be made of it: {0}")]
    NoPicture(String),
}

impl From<rusqlite::Error> for ClipError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.into())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum ClipBody {
    Text(String),
    Link(String),
    Rich { html: String, text: String },
    Image { mime: String, bytes: Vec<u8> },
    Files(Vec<String>),
}

impl std::fmt::Debug for ClipBody {
    /// Contents never reach a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} of {} bytes", self.kind(), self.bytes())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ClipKind {
    Text,
    Link,
    Rich,
    Image,
    Files,
}

/// An entry as a list shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Clip {
    pub id: i64,
    pub kind: ClipKind,
    /// The start of the text, or one path per line.
    pub preview: String,
    pub bytes: u64,
    /// The phone or tablet it came from. Absent for this computer.
    pub origin: Option<String>,
    /// Unix milliseconds of the last time it was copied.
    pub at: i64,
    /// Never expires and stays on top.
    pub pinned: bool,
}

impl fmt::Debug for Clip {
    /// Contents never reach a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clip")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl ClipBody {
    pub fn kind(&self) -> ClipKind {
        match self {
            Self::Text(_) => ClipKind::Text,
            Self::Link(_) => ClipKind::Link,
            Self::Rich { .. } => ClipKind::Rich,
            Self::Image { .. } => ClipKind::Image,
            Self::Files(_) => ClipKind::Files,
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Text(text) | Self::Link(text) => text.len(),
            Self::Rich { html, text } => html.len() + text.len(),
            Self::Image { bytes, .. } => bytes.len(),
            Self::Files(paths) => paths.iter().map(String::len).sum(),
        }
    }

    fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        let mut part = |bytes: &[u8]| {
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        match self {
            // A link is the same thing as its text.
            Self::Text(text) | Self::Link(text) => {
                part(b"text");
                part(text.as_bytes());
            }
            Self::Rich { html, text } => {
                part(b"rich");
                part(html.as_bytes());
                part(text.as_bytes());
            }
            Self::Image { mime, bytes } => {
                part(b"image");
                part(mime.as_bytes());
                part(bytes);
            }
            Self::Files(paths) => {
                part(b"files");
                for path in paths {
                    part(path.as_bytes());
                }
            }
        }
        hash.finalize().into()
    }
}

pub struct Clips {
    db: Connection,
}

impl Clips {
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::prepare(Connection::open_in_memory()?)
    }

    pub fn open(path: &Path) -> Result<Self, StoreError> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)?;
        Self::prepare(Connection::open(path)?)
    }

    fn prepare(db: Connection) -> Result<Self, StoreError> {
        db.busy_timeout(Duration::from_secs(5))?;
        // Removed text must not stay readable in unused parts of the file.
        db.pragma_update(None, "secure_delete", true)?;
        let found = db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? as usize;
        match found {
            0 => db.execute_batch(SCHEMA)?,
            1 => upgrade(&db)?,
            2 => {}
            _ => {
                return Err(StoreError::TooNew {
                    found,
                    supported: 2,
                });
            }
        }
        Ok(Self { db })
    }

    /// Moves everything into a file, or out of it. The other one is given up.
    pub fn moved_to(&self, path: Option<&Path>) -> Result<Self, StoreError> {
        let mut target = match path {
            Some(path) => Self::open(path)?,
            None => Self::in_memory()?,
        };
        Backup::new(&self.db, &mut target.db)?.run_to_completion(256, Duration::ZERO, None)?;
        Ok(target)
    }

    /// Something that is there already only moves to the top.
    pub fn add(&self, body: &ClipBody, origin: Option<&str>, now: i64) -> Result<i64, ClipError> {
        let known = self
            .db
            .query_row(
                "UPDATE clip SET at = ?2, origin = ?3 WHERE digest = ?1 RETURNING id",
                params![body.digest(), now, origin],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = known {
            return Ok(id);
        }
        // An entry that expiry would remove at once is not added at all.
        if body.bytes() as i64 > MAX_TOTAL - self.pinned_bytes(None)? {
            return Err(ClipError::NoRoom);
        }
        let (text, html, mime, image) = match body {
            ClipBody::Text(text) | ClipBody::Link(text) => (text.clone(), None, None, None),
            ClipBody::Rich { html, text } => (text.clone(), Some(html), None, None),
            ClipBody::Image { mime, bytes } => (String::new(), None, Some(mime), Some(bytes)),
            ClipBody::Files(paths) => (paths.join("\n"), None, None, None),
        };
        let thumb = match body {
            ClipBody::Image { bytes, .. } => Some(thumbnail(bytes)?),
            _ => None,
        };
        let files = match body {
            ClipBody::Files(paths) => Some(serde_json::to_string(paths).map_err(StoreError::from)?),
            _ => None,
        };
        let kind = serde_json::to_value(body.kind()).map_err(StoreError::from)?;
        Ok(self.db.query_row(
            "INSERT INTO clip (kind, text, folded, html, mime, image, thumb, files, bytes, digest, origin, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             RETURNING id",
            params![
                kind.as_str(),
                text,
                text.to_lowercase(),
                html,
                mime,
                image,
                thumb,
                files,
                body.bytes() as i64,
                body.digest(),
                origin,
                now
            ],
            |r| r.get(0),
        )?)
    }

    /// Pinned entries first, then the latest.
    pub fn page(&self, search: &str, offset: usize, limit: usize) -> Result<Vec<Clip>, StoreError> {
        let mut query = self.db.prepare_cached(
            "SELECT id, kind, substr(text, 1, ?1), bytes, origin, at, pinned FROM clip
             WHERE ?2 = '' OR instr(folded, ?2) > 0
             ORDER BY pinned DESC, at DESC, id DESC LIMIT ?3 OFFSET ?4",
        )?;
        let rows = query.query_map(
            params![
                PREVIEW as i64,
                search.to_lowercase(),
                limit as i64,
                offset as i64
            ],
            |r| {
                Ok(Clip {
                    id: r.get(0)?,
                    kind: kind(r, 1)?,
                    preview: r.get(2)?,
                    bytes: r.get::<_, i64>(3)? as u64,
                    origin: r.get(4)?,
                    at: r.get(5)?,
                    pinned: r.get(6)?,
                })
            },
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// All entries, and the pinned ones among them.
    pub fn counts(&self) -> Result<(u64, u64), StoreError> {
        let (all, pinned): (i64, i64) = self.db.query_row(
            "SELECT count(*), coalesce(sum(pinned), 0) FROM clip",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((all as u64, pinned as u64))
    }

    fn pinned_bytes(&self, also: Option<i64>) -> Result<i64, StoreError> {
        Ok(self.db.query_row(
            "SELECT coalesce(sum(bytes), 0) FROM clip WHERE pinned OR id = ?1",
            [also],
            |r| r.get(0),
        )?)
    }

    pub fn body(&self, id: i64) -> Result<Option<ClipBody>, StoreError> {
        Ok(self
            .db
            .query_row(
                "SELECT kind, text, html, mime, image, files FROM clip WHERE id = ?1",
                [id],
                |r| {
                    let text: String = r.get(1)?;
                    Ok(match kind(r, 0)? {
                        ClipKind::Text => ClipBody::Text(text),
                        ClipKind::Link => ClipBody::Link(text),
                        ClipKind::Rich => ClipBody::Rich {
                            html: r.get(2)?,
                            text,
                        },
                        ClipKind::Image => ClipBody::Image {
                            mime: r.get(3)?,
                            bytes: r.get(4)?,
                        },
                        ClipKind::Files => {
                            let list: String = r.get(5)?;
                            ClipBody::Files(
                                serde_json::from_str(&list).map_err(|e| unreadable(5, e))?,
                            )
                        }
                    })
                },
            )
            .optional()?)
    }

    /// The small picture that was made when an image arrived.
    pub fn thumb(&self, id: i64) -> Result<Option<Vec<u8>>, StoreError> {
        let found: Option<Option<Vec<u8>>> = self
            .db
            .query_row("SELECT thumb FROM clip WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        Ok(found.flatten())
    }

    /// Moves an entry to the top, because it was used again.
    pub fn touch(&self, id: i64, now: i64) -> Result<(), StoreError> {
        self.db
            .execute("UPDATE clip SET at = ?2 WHERE id = ?1", [id, now])?;
        Ok(())
    }

    pub fn pin(&self, id: i64, on: bool) -> Result<bool, ClipError> {
        if on && self.pinned_bytes(Some(id))? > MAX_TOTAL - RESERVE {
            return Err(ClipError::NoRoom);
        }
        let changed = self
            .db
            .execute("UPDATE clip SET pinned = ?2 WHERE id = ?1", params![id, on])?;
        Ok(changed > 0)
    }

    pub fn remove(&self, id: i64) -> Result<bool, StoreError> {
        Ok(self.db.execute("DELETE FROM clip WHERE id = ?1", [id])? > 0)
    }

    /// Removes everything that is not pinned, or everything.
    pub fn clear(&self, pinned_too: bool) -> Result<(), StoreError> {
        self.db
            .execute("DELETE FROM clip WHERE ?1 OR pinned = 0", [pinned_too])?;
        // Gives the space back, and the old contents with it.
        self.db.execute_batch("VACUUM")?;
        Ok(())
    }

    /// Removes what is too old or too much. Pinned entries always stay.
    pub fn expire(&self, days: u16, items: u16, now: i64) -> Result<bool, StoreError> {
        let removed = self.db.execute(
            "DELETE FROM clip WHERE pinned = 0 AND (at < ?1 OR id IN (
               SELECT id FROM (
                 SELECT id, pinned,
                   row_number() OVER newest AS place,
                   sum(bytes) OVER newest AS total
                 FROM clip
                 WINDOW newest AS (ORDER BY pinned DESC, at DESC, id DESC)
               ) WHERE total > ?3 OR place - (SELECT count(*) FROM clip WHERE pinned) > ?2))",
            params![now - i64::from(days) * DAY, items, MAX_TOTAL],
        )?;
        Ok(removed > 0)
    }
}

fn kind(row: &Row, column: usize) -> rusqlite::Result<ClipKind> {
    let name: String = row.get(column)?;
    serde_json::from_value(name.into()).map_err(|error| unreadable(column, error))
}

fn unreadable(column: usize, error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(error))
}

/// A small JPEG. The size the decoder announces is checked before any picture is decoded.
fn thumbnail(bytes: &[u8]) -> Result<Vec<u8>, ClipError> {
    let failed = |why: &dyn fmt::Display| ClipError::NoPicture(why.to_string());
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| failed(&e))?;
    let (width, height) = reader.into_decoder().map_err(|e| failed(&e))?.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(failed(&"it has more than 64 megapixels"));
    }
    preview::small(bytes, THUMBNAIL).map_err(|e| failed(&e))
}

/// Version 1 had no thumbnails, no lower case text and no exact file lists.
fn upgrade(db: &Connection) -> Result<(), StoreError> {
    let tx = db.unchecked_transaction()?;
    tx.execute_batch(
        "ALTER TABLE clip ADD COLUMN folded TEXT NOT NULL DEFAULT '';
         ALTER TABLE clip ADD COLUMN files TEXT;
         ALTER TABLE clip ADD COLUMN thumb BLOB;",
    )?;
    let mut old = tx.prepare("SELECT id, kind, text, image FROM clip")?;
    let rows = old.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    for row in rows.collect::<Result<Vec<(i64, String, String, Option<Vec<u8>>)>, _>>()? {
        let (id, kind, text, image) = row;
        let files = (kind == "files")
            .then(|| serde_json::to_string(&text.split('\n').collect::<Vec<_>>()))
            .transpose()?;
        let thumb = image.and_then(|bytes| thumbnail(&bytes).ok());
        tx.execute(
            "UPDATE clip SET folded = ?2, files = ?3, thumb = ?4 WHERE id = ?1",
            params![id, text.to_lowercase(), files, thumb],
        )?;
    }
    drop(old);
    // Pictures that cannot be shown are not worth keeping.
    tx.execute(
        "DELETE FROM clip WHERE kind = 'image' AND thumb IS NULL",
        [],
    )?;
    tx.pragma_update(None, "user_version", 2)?;
    Ok(tx.commit()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Reply, Request};

    fn text(text: &str) -> ClipBody {
        ClipBody::Text(text.into())
    }

    /// A real picture, padded to `size` bytes. Decoders ignore what follows the picture.
    fn picture(width: u32, height: u32, size: usize) -> ClipBody {
        let mut bytes = Vec::new();
        let blank = image::DynamicImage::new_rgb8(width, height);
        blank
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes.resize(size.max(bytes.len()), 0);
        ClipBody::Image {
            mime: "image/png".into(),
            bytes,
        }
    }

    fn previews(clips: &Clips, search: &str) -> Vec<String> {
        let page = clips.page(search, 0, 100).unwrap();
        page.into_iter().map(|c| c.preview).collect()
    }

    #[test]
    fn every_kind_comes_back_exactly() {
        let clips = Clips::in_memory().unwrap();
        let bodies = [
            text("Grüße 👋\r\n\ttwo lines\n"),
            ClipBody::Link("https://example.org/?a=1&b=ü".into()),
            ClipBody::Rich {
                html: "<b>bold</b>".into(),
                text: "bold".into(),
            },
            picture(3, 2, 0),
            ClipBody::Files(vec!["/a b".into(), "/ü".into(), "/two\nlines".into()]),
        ];
        for (at, body) in bodies.iter().enumerate() {
            let id = clips.add(body, None, at as i64).unwrap();
            assert!(clips.body(id).unwrap().as_ref() == Some(body), "{body:?}");
        }
        assert_eq!(clips.counts().unwrap(), (5, 0));
        assert_eq!(clips.body(99).unwrap(), None);
    }

    #[test]
    fn copying_something_again_moves_it_to_the_top() {
        let clips = Clips::in_memory().unwrap();
        let first = clips.add(&text("a"), None, 1).unwrap();
        clips.add(&text("b"), None, 2).unwrap();
        clips.pin(first, true).unwrap();
        clips.pin(first, false).unwrap();
        assert_eq!(previews(&clips, ""), ["b", "a"]);
        // The same text, recognized as a link by another program.
        let again = clips
            .add(&ClipBody::Link("a".into()), Some("Phone"), 3)
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(previews(&clips, ""), ["a", "b"]);
        assert_eq!(
            clips.page("", 0, 1).unwrap()[0].origin.as_deref(),
            Some("Phone")
        );
    }

    #[test]
    fn a_search_takes_its_text_literally() {
        let clips = Clips::in_memory().unwrap();
        for (at, entry) in ["100% sure", "1000 things", "Under_score"]
            .iter()
            .enumerate()
        {
            clips.add(&text(entry), None, at as i64).unwrap();
        }
        assert_eq!(previews(&clips, "100%"), ["100% sure"]);
        assert_eq!(previews(&clips, "R_S"), ["Under_score"]);
        assert_eq!(previews(&clips, "'; --"), Vec::<String>::new());
    }

    #[test]
    fn old_and_surplus_entries_go_but_pinned_ones_stay() {
        let clips = Clips::in_memory().unwrap();
        for at in 0..10 {
            let id = clips.add(&text(&at.to_string()), None, at * DAY).unwrap();
            clips.pin(id, at == 0).unwrap();
        }
        assert!(clips.expire(5, 3, 10 * DAY).unwrap());
        assert_eq!(previews(&clips, ""), ["0", "9", "8", "7"]);
        assert!(!clips.expire(5, 3, 10 * DAY).unwrap());
        assert!(clips.expire(2, 3, 10 * DAY).unwrap());
        assert_eq!(previews(&clips, ""), ["0", "9", "8"]);
        clips.clear(false).unwrap();
        assert_eq!(previews(&clips, ""), ["0"]);
        clips.clear(true).unwrap();
        assert_eq!(clips.counts().unwrap(), (0, 0));
    }

    #[test]
    fn too_many_bytes_push_out_the_oldest() {
        let clips = Clips::in_memory().unwrap();
        for at in 0..3 {
            let body = picture(1, at as u32 + 1, MAX_TOTAL as usize * 2 / 5);
            clips.add(&body, None, at).unwrap();
        }
        clips.expire(1, 100, 3).unwrap();
        let left: Vec<i64> = clips.page("", 0, 9).unwrap().iter().map(|c| c.at).collect();
        assert_eq!(left, [2, 1]);
    }

    #[test]
    fn removed_text_is_gone_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clips.db");
        let memory = Clips::in_memory().unwrap();
        memory.add(&text("remarkable-needle"), None, 1).unwrap();
        let kept = memory.moved_to(Some(&file)).unwrap();
        let holds = |file: &Path| {
            let raw = std::fs::read(file).unwrap();
            raw.windows(17).any(|w| w == b"remarkable-needle")
        };
        assert!(holds(&file));
        let id = kept.page("", 0, 1).unwrap()[0].id;
        kept.remove(id).unwrap();
        assert!(!holds(&file));
        // A file written before is found again.
        kept.add(&text("later"), None, 2).unwrap();
        drop(kept);
        let back = Clips::open(&file).unwrap().moved_to(None).unwrap();
        assert_eq!(previews(&back, ""), ["later"]);
    }

    #[test]
    fn contents_are_not_printed() {
        assert_eq!(format!("{:?}", text("secret")), "Text of 6 bytes");
        assert_eq!(format!("{:?}", Hidden("secret".into())), "6 bytes");
        let clips = Clips::in_memory().unwrap();
        clips.add(&text("secret"), None, 1).unwrap();
        let shown = format!("{:?}", clips.page("", 0, 1).unwrap());
        assert!(!shown.contains("secret"), "{shown}");
        let secret = || Hidden("secret".into());
        let shown = [
            format!("{:?}", Request::AddClip { text: secret() }),
            format!(
                "{:?}",
                Request::Clips {
                    search: secret(),
                    offset: 0,
                    limit: 1
                }
            ),
            format!("{:?}", Reply::ClipText(secret())),
            format!("{:?}", Reply::ClipPicture(secret())),
            format!("{:?}", Reply::Clips(clips.page("", 0, 1).unwrap())),
        ];
        assert!(
            shown.iter().all(|line| !line.contains("secret")),
            "{shown:?}"
        );
    }

    #[test]
    fn a_picture_is_shrunk_once_when_it_arrives() {
        let clips = Clips::in_memory().unwrap();
        let id = clips.add(&picture(1000, 600, 0), None, 1).unwrap();
        let small = image::load_from_memory(&clips.thumb(id).unwrap().unwrap()).unwrap();
        assert_eq!((small.width(), small.height()), (320, 192));
        // What cannot be shown is not kept at all.
        let nonsense = ClipBody::Image {
            mime: "image/png".into(),
            bytes: vec![1, 2, 3],
        };
        assert!(matches!(
            clips.add(&nonsense, None, 2),
            Err(ClipError::NoPicture(_))
        ));
        assert_eq!(clips.counts().unwrap(), (1, 0));
    }

    #[test]
    fn a_huge_picture_is_refused_before_it_is_decoded() {
        // 67 megapixels of one colour, which is a small file but 200 MB decoded.
        let huge = picture(8200, 8200, 0);
        let clips = Clips::in_memory().unwrap();
        let Err(ClipError::NoPicture(why)) = clips.add(&huge, None, 1) else {
            panic!("a picture of 67 megapixels was accepted");
        };
        assert!(why.contains("megapixels"), "{why}");
    }

    #[test]
    fn a_search_ignores_case_beyond_ascii() {
        let clips = Clips::in_memory().unwrap();
        clips.add(&text("Äpfel und Öl"), None, 1).unwrap();
        assert_eq!(previews(&clips, "äPFEL"), ["Äpfel und Öl"]);
        assert_eq!(previews(&clips, "öl"), ["Äpfel und Öl"]);
    }

    #[test]
    fn pinned_entries_leave_room_for_new_ones() {
        let clips = Clips::in_memory().unwrap();
        let big = clips
            .add(&picture(1, 1, (MAX_TOTAL - RESERVE) as usize), None, 1)
            .unwrap();
        let small = clips.add(&text("small"), None, 2).unwrap();
        assert!(clips.pin(big, true).unwrap());
        assert!(matches!(clips.pin(small, true), Err(ClipError::NoRoom)));
        // Pinning again, or unpinning, never needs room.
        assert!(clips.pin(big, true).unwrap());
        assert!(!clips.pin(99, false).unwrap());
        // A new entry that could never stay is not added.
        let huge = picture(1, 2, RESERVE as usize + 1);
        assert!(matches!(clips.add(&huge, None, 3), Err(ClipError::NoRoom)));
        assert_eq!(clips.counts().unwrap(), (2, 1));
    }

    #[test]
    fn a_history_from_before_thumbnails_is_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clips.db");
        let old = Connection::open(&file).unwrap();
        old.execute_batch(
            "CREATE TABLE clip (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL,
               text TEXT NOT NULL, html TEXT, mime TEXT, image BLOB, bytes INTEGER NOT NULL,
               digest BLOB NOT NULL UNIQUE, origin TEXT, at INTEGER NOT NULL,
               pinned INTEGER NOT NULL DEFAULT 0) STRICT;
             INSERT INTO clip (kind, text, bytes, digest, at) VALUES
               ('text', 'Grüße', 7, x'01', 1), ('files', '/a' || char(10) || '/b', 4, x'02', 2),
               ('image', '', 3, x'03', 3);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(old);
        let clips = Clips::open(&file).unwrap();
        assert_eq!(previews(&clips, "GRÜ"), ["Grüße"]);
        let id = clips.page("", 0, 9).unwrap()[0].id;
        assert_eq!(
            clips.body(id).unwrap(),
            Some(ClipBody::Files(vec!["/a".into(), "/b".into()]))
        );
        // The picture was no picture, so it is gone.
        assert_eq!(clips.counts().unwrap().0, 2);
    }
}
