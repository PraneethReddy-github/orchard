//! Browsing: the catalog in memory and the pictures shown for it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use orchard_core::catalog::{Asset, Catalog, Files, Filter, Outline, Piece, View};
use orchard_core::media::{Format, Part, format, is_raw};
use orchard_core::preview::{PreviewError, render};
use orchard_core::protocol::{ErrorCode, Failure, PictureSize};
use orchard_core::source::SourceError;
use orchard_core::store::Store;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::hub::{lock, storage};
use crate::importer::Importer;

const PAGE: usize = 500;
/// Decoding a large photo takes memory, so only a few run at once.
const RENDERERS: usize = 3;
/// Originals wait in memory while they come from a device.
const READERS: usize = 3;
/// How long a file that could not be shown is left alone.
const FAILED: Duration = Duration::from_secs(600);
const MOST_FAILED: usize = 10_000;
const CACHE_LIMIT: u64 = 512 << 20;
const CACHE_AFTER_CLEANUP: u64 = 384 << 20;
const PICTURES_PER_CLEANUP: u32 = 1000;
/// The device's own thumbnails, best first.
const THUMBNAILS: [&str; 2] = ["5005.JPG", "5003.JPG"];
const LARGEST_THUMBNAIL: u64 = 8 << 20;
const LARGEST_PHOTO: u64 = 150 << 20;

pub struct Gallery {
    store: Arc<Mutex<Store>>,
    importer: Arc<Importer>,
    pictures: PathBuf,
    scratch: PathBuf,
    cached: Mutex<Option<Cached>>,
    renderers: Semaphore,
    readers: Semaphore,
    failed: Mutex<HashMap<PathBuf, (Instant, String)>>,
    written: AtomicU32,
}

struct Cached {
    revision: u64,
    catalog: Catalog,
    view: Option<(Filter, View)>,
}

/// What a picture is made from.
struct Subject {
    device: String,
    piece: Piece,
    /// Copies on drives that may or may not be connected.
    copies: Vec<PathBuf>,
}

impl Gallery {
    pub fn new(
        store: Arc<Mutex<Store>>,
        importer: Arc<Importer>,
        pictures: PathBuf,
        scratch: PathBuf,
    ) -> Arc<Self> {
        let gallery = Arc::new(Self {
            store,
            importer,
            pictures,
            scratch,
            cached: Mutex::default(),
            renderers: Semaphore::new(RENDERERS),
            readers: Semaphore::new(READERS),
            failed: Mutex::default(),
            written: AtomicU32::new(0),
        });
        let folder = gallery.pictures.clone();
        std::thread::spawn(move || clean(&folder, CACHE_LIMIT, CACHE_AFTER_CLEANUP));
        gallery
    }

    pub fn browse(&self, filter: &Filter) -> Result<Outline, Failure> {
        self.with_view(filter, |_, view| view.outline.clone())
    }

    /// The revision tells which outline the items belong to.
    pub fn assets(
        &self,
        filter: &Filter,
        offset: usize,
        limit: usize,
    ) -> Result<(u64, Vec<Asset>), Failure> {
        self.with_view(filter, |catalog, view| {
            let assets = catalog.page(view, offset, limit.min(PAGE));
            (view.outline.revision, assets)
        })
    }

    /// Keys of everything saved that fits, by device.
    pub fn saved(&self, filter: &Filter) -> Result<BTreeMap<String, Vec<String>>, Failure> {
        self.with_view(filter, |catalog, view| {
            let mut found: BTreeMap<_, Vec<_>> = BTreeMap::new();
            for asset in catalog.page(view, 0, usize::MAX) {
                if asset.saved > 0 {
                    found.entry(asset.device).or_default().push(asset.key);
                }
            }
            found
        })
    }

    pub fn pieces(&self, udid: &str, key: &str) -> Result<Vec<Piece>, Failure> {
        let (mut pieces, folders) = {
            let store = lock(&self.store);
            let read = store
                .pieces(udid, key)
                .and_then(|pieces| Ok((pieces, store.archives()?)));
            read.map_err(storage)?
        };
        for piece in &mut pieces {
            for copy in &mut piece.copies {
                copy.in_place = folders
                    .iter()
                    .find(|a| a.id == copy.archive)
                    .is_some_and(|a| {
                        is_same_size(&Path::new(&a.path).join(&copy.path), piece.size)
                    });
            }
        }
        Ok(pieces)
    }

    /// The photo or video that a file on a device belongs to.
    pub fn asset_at(&self, udid: &str, path: &str) -> Result<Option<Asset>, Failure> {
        let key = lock(&self.store).asset_at(udid, path).map_err(storage)?;
        let Some(key) = key else { return Ok(None) };
        let filter = Filter {
            device: Some(udid.into()),
            text: key.clone(),
            ..Filter::default()
        };
        self.with_view(&filter, |catalog, view| {
            let mut found = catalog.page(view, 0, usize::MAX).into_iter();
            found.find(|asset| asset.key == key)
        })
    }

    /// A JPEG of any picture, or nothing if it cannot be shown.
    pub fn preview(&self, name: &str, bytes: Vec<u8>, side: u32) -> Option<Vec<u8>> {
        let _turn = tokio::runtime::Handle::current()
            .block_on(self.renderers.acquire())
            .ok()?;
        let name = name.into();
        self.render_private(&Found { bytes, name }, side).ok()
    }

    /// Removes the pictures made from a forgotten device.
    pub fn forget(&self, udid: &str) {
        let folder = self.pictures.join(folder_name(udid));
        if let Err(error) = std::fs::remove_dir_all(folder)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not remove the pictures of a forgotten device");
        }
    }

    pub fn clear_pictures(&self) {
        clean(&self.pictures, 0, 0);
    }

    fn with_view<T>(
        &self,
        filter: &Filter,
        use_it: impl FnOnce(&Catalog, &View) -> T,
    ) -> Result<T, Failure> {
        let mut cached = lock(&self.cached);
        let changed = {
            let store = lock(&self.store);
            let revision = store.catalog_revision();
            if cached.as_ref().is_none_or(|c| c.revision != revision) {
                Some((revision, Files::read(&store).map_err(storage)?))
            } else {
                None
            }
        };
        if let Some((revision, files)) = changed {
            *cached = Some(Cached {
                revision,
                catalog: Catalog::new(files),
                view: None,
            });
        }
        let Some(cached) = cached.as_mut() else {
            unreachable!("filled above")
        };
        if cached.view.as_ref().is_none_or(|(f, _)| f != filter) {
            let view = cached.catalog.view(filter, cached.revision);
            cached.view = Some((filter.clone(), view));
        }
        let Some((_, view)) = &cached.view else {
            unreachable!("filled above")
        };
        Ok(use_it(&cached.catalog, view))
    }

    /// Returns the file of a picture, and makes it first if needed.
    pub async fn picture(
        self: &Arc<Self>,
        udid: String,
        key: String,
        size: PictureSize,
    ) -> Result<PathBuf, Failure> {
        let gallery = self.clone();
        let subject = blocking(move || gallery.subject(&udid, &key)).await??;
        let target = self.pictures.join(cache_name(&subject, size));
        if target.exists() {
            return Ok(target);
        }
        let known = lock(&self.failed)
            .get(&target)
            .filter(|(at, _)| at.elapsed() < FAILED)
            .map(|(_, reason)| reason.clone());
        if let Some(reason) = known {
            return Err(no_picture(&reason));
        }
        let side = match size {
            PictureSize::Small => 360,
            PictureSize::Large => 2400,
        };
        let copy = subject
            .copies
            .iter()
            .find(|path| is_same_size(path, subject.piece.size));
        let mut _reading = None;
        let input = match copy {
            Some(path) => Input::Copy(path.clone()),
            None => {
                let turn = self.readers.acquire().await;
                _reading = Some(turn.map_err(|_| no_picture("the service is stopping"))?);
                let gallery = self.clone();
                Input::Bytes(blocking(move || gallery.look_on_device(&subject, size)).await??)
            }
        };
        let _turn = self
            .renderers
            .acquire()
            .await
            .map_err(|_| no_picture("the service is stopping"))?;
        let (gallery, path) = (self.clone(), target.clone());
        blocking(move || gallery.make(input, side, &path)).await??;
        Ok(target)
    }

    fn subject(&self, udid: &str, key: &str) -> Result<Subject, Failure> {
        let (pieces, archives) = {
            let store = lock(&self.store);
            let read = store
                .pieces(udid, key)
                .and_then(|pieces| Ok((pieces, store.archives()?)));
            read.map_err(storage)?
        };
        let piece = pieces
            .into_iter()
            .filter_map(|piece| Some((rank(&piece)?, piece)))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, piece)| piece)
            .ok_or_else(|| no_picture("this item has no photo or video"))?;
        let copies = piece
            .copies
            .iter()
            .filter_map(|copy| {
                let archive = archives.iter().find(|a| a.id == copy.archive)?;
                Some(Path::new(&archive.path).join(&copy.path))
            })
            .collect();
        Ok(Subject {
            device: udid.into(),
            piece,
            copies,
        })
    }

    fn look_on_device(&self, subject: &Subject, size: PictureSize) -> Result<Found, Failure> {
        let path = &subject.piece.path;
        let look = |path: &str, limit| self.importer.look_at(&subject.device, path, limit);
        let away = |error: SourceError| match error {
            SourceError::Gone => {
                no_picture("neither the device nor a drive with a copy is connected")
            }
            other => no_picture(&other.to_string()),
        };
        let is_photo = format(path) == Format::Image;
        let original = || {
            Ok(Found {
                bytes: look(path, LARGEST_PHOTO).map_err(away)?,
                name: path.clone(),
            })
        };
        if is_photo && size == PictureSize::Large {
            return original();
        }
        for name in THUMBNAILS {
            match look(
                &format!("PhotoData/Thumbnails/V2/{path}/{name}"),
                LARGEST_THUMBNAIL,
            ) {
                Ok(bytes) => {
                    return Ok(Found {
                        bytes,
                        name: name.into(),
                    });
                }
                Err(error) if error.ends_session() => return Err(away(error)),
                Err(_) => {}
            }
        }
        if is_photo {
            original()
        } else {
            Err(no_picture("this video can be shown once it is imported"))
        }
    }

    fn make(&self, input: Input, side: u32, target: &Path) -> Result<(), Failure> {
        let jpeg = match input {
            Input::Copy(path) => render(&path, side),
            Input::Bytes(found) => self.render_private(&found, side),
        };
        let jpeg = jpeg.map_err(|error| {
            tracing::info!(?error, "a picture could not be made");
            if !matches!(error, PreviewError::MissingTool(_) | PreviewError::Io(_)) {
                let mut failed = lock(&self.failed);
                if failed.len() >= MOST_FAILED {
                    failed.clear();
                }
                failed.insert(target.into(), (Instant::now(), error.to_string()));
            }
            no_picture(&error.to_string())
        })?;
        if let Err(error) = save(target, &jpeg) {
            tracing::warn!(%error, "could not keep a picture");
            return Err(no_picture("the cache folder cannot be written"));
        }
        if self.written.fetch_add(1, Ordering::Relaxed) % PICTURES_PER_CLEANUP
            == PICTURES_PER_CLEANUP - 1
        {
            clean(&self.pictures, CACHE_LIMIT, CACHE_AFTER_CLEANUP);
        }
        Ok(())
    }

    fn render_private(&self, found: &Found, side: u32) -> Result<Vec<u8>, PreviewError> {
        let folder = self.scratch.join(uuid::Uuid::new_v4().to_string());
        let extension = Path::new(&found.name).extension().unwrap_or_default();
        let path = folder.join("picture").with_extension(extension);
        let jpeg = private_folder(&folder)
            .and_then(|()| write_private(&path, &found.bytes))
            .map_err(PreviewError::from)
            .and_then(|()| render(&path, side));
        let _ = std::fs::remove_dir_all(&folder);
        jpeg
    }
}

struct Found {
    bytes: Vec<u8>,
    name: String,
}

enum Input {
    Copy(PathBuf),
    Bytes(Found),
}

/// Which file shows the asset best, the lowest first. A person expects to see the edit.
pub(crate) fn rank(piece: &Piece) -> Option<(u8, bool, Reverse<Option<i64>>)> {
    let name = piece.path.rsplit('/').next().unwrap_or_default();
    let place = match (piece.part, format(&piece.path)) {
        (Part::Edit, Format::Image) if name.starts_with("FullSizeRender") => 0,
        (Part::Original, Format::Image) if !is_raw(&piece.path) => 1,
        (Part::Original, Format::Image) => 2,
        (Part::Edit, Format::Video) if name.starts_with("FullSizeRender") => 3,
        (Part::Original | Part::Motion, Format::Video) => 4,
        _ => return None,
    };
    // Of versions that are only saved, the newest.
    Some((place, !piece.on_device, Reverse(piece.modified)))
}

fn cache_name(subject: &Subject, size: PictureSize) -> PathBuf {
    let Piece { path, modified, .. } = &subject.piece;
    let mut hash = Sha256::new();
    hash.update(path.as_bytes());
    hash.update([0]);
    hash.update(subject.piece.size.to_le_bytes());
    hash.update(modified.unwrap_or(0).to_le_bytes());
    let name = hex(hash);
    let size = match size {
        PictureSize::Small => "s",
        PictureSize::Large => "l",
    };
    Path::new(&folder_name(&subject.device)).join(format!("{name}-{size}.jpg"))
}

fn folder_name(udid: &str) -> String {
    hex(Sha256::new_with_prefix(udid))
}

fn hex(hash: Sha256) -> String {
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_same_size(path: &Path, size: u64) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == size)
}

/// Written under another name first, so that nobody ever sees half a picture.
fn save(target: &Path, jpeg: &[u8]) -> io::Result<()> {
    if let Some(folder) = target.parent() {
        private_folder(folder)?;
    }
    let partial = target.with_extension(uuid::Uuid::new_v4().to_string());
    write_private(&partial, jpeg)?;
    std::fs::rename(partial, target)
}

fn private_folder(path: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

/// Removes the oldest pictures once there are too many.
fn clean(folder: &Path, limit: u64, goal: u64) {
    let list = |path: &Path| std::fs::read_dir(path).into_iter().flatten().flatten();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = list(folder)
        .flat_map(|entry| list(&entry.path()))
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    if total <= limit {
        return;
    }
    files.sort();
    for (_, size, path) in files {
        if total <= goal {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= size;
        }
    }
}

fn no_picture(reason: &str) -> Failure {
    Failure {
        code: ErrorCode::NoPicture,
        message: format!("No picture: {reason}."),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        tracing::error!(%error, "browsing failed");
        no_picture("the service ran into an error")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_drops_its_oldest_pictures() {
        let dir = tempfile::tempdir().unwrap();
        for age in 0..4u64 {
            let path = dir.path().join(format!("0{age}/p.jpg"));
            save(&path, &[0; 1000]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - std::time::Duration::from_secs(age * 60))
                .unwrap();
        }
        clean(dir.path(), 4000, 2500);
        assert!(dir.path().join("03/p.jpg").exists());
        clean(dir.path(), 3999, 2500);
        let left = |age| dir.path().join(format!("0{age}/p.jpg")).exists();
        assert_eq!(
            [left(0), left(1), left(2), left(3)],
            [true, true, false, false]
        );
    }
}
