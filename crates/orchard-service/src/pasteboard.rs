//! Follows the clipboard of this computer while the user wants a history of it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use orchard_clipboard::{Clipboard, ClipboardError, Content, Event, Ownership, Reason, Watch};
use orchard_core::clips::{Clip, ClipBody, ClipError, Clips};
use orchard_core::protocol::{
    ClipboardAccess, ClipboardState, ClipboardStorage, ErrorCode, Failure, MAX_LINE, Private,
};
use orchard_core::store::{ClipboardSettings, Store, StoreError};
use tokio::sync::{Notify, mpsc};

use crate::hub::{Hub, lock, now, storage, stored_settings};

/// More than this is not kept. Everything larger is better sent as a file.
const LIMIT: usize = 16 * 1024 * 1024;
const PAGE: usize = 200;
/// Until a lost display is looked for again.
const RETRY: Duration = Duration::from_secs(5);
/// A desktop that does not offer access will hardly learn it while it runs.
const RARELY: Duration = Duration::from_secs(600);
const PRIVATE: &str = "clipboard_private";

pub type Open = Box<dyn Fn() -> Result<Arc<dyn Clipboard>, ClipboardError> + Send + Sync>;

/// Everything but the entries. Locked only for a moment, so that private mode never waits
/// for a search, a backup or a VACUUM, which hold the lock of the entries.
struct Inner {
    settings: ClipboardSettings,
    private: Option<Private>,
    clipboard: Option<Arc<dyn Clipboard>>,
    access: ClipboardAccess,
    /// Keeps what was copied last available to other programs.
    held: Option<Ownership>,
    revision: u64,
    entries: u64,
    pinned: u64,
    storage: ClipboardStorage,
}

pub struct Pasteboard {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    file: PathBuf,
    open: Open,
    /// Locked first when both are needed.
    clips: Mutex<Clips>,
    inner: Mutex<Inner>,
    /// Settings or private mode changed.
    changed: Notify,
}

impl Pasteboard {
    pub fn new(
        hub: Arc<Hub>,
        store: Arc<Mutex<Store>>,
        file: PathBuf,
        open: Open,
    ) -> Result<Arc<Self>, StoreError> {
        let (settings, private) = {
            let store = lock(&store);
            (
                stored_settings(&store).clipboard,
                store.value(PRIVATE)?.flatten(),
            )
        };
        let kept = settings.persist.then(|| Clips::open(&file));
        let (clips, storage) = match kept {
            Some(Ok(clips)) => (clips, ClipboardStorage::Disk),
            Some(Err(error)) => {
                tracing::error!(%error, "the stored clipboard history cannot be read");
                (Clips::in_memory()?, ClipboardStorage::Failed)
            }
            None => {
                remove_files(&file);
                (Clips::in_memory()?, ClipboardStorage::Memory)
            }
        };
        // Whatever an earlier run left behind is not wanted without a history.
        if !settings.history {
            clips.clear(true)?;
        }
        let (entries, pinned) = clips.counts()?;
        let inner = Inner {
            settings,
            private,
            clipboard: None,
            access: ClipboardAccess::Starting,
            held: None,
            revision: 0,
            entries,
            pinned,
            storage,
        };
        let this = Self {
            hub,
            store,
            file,
            open,
            clips: Mutex::new(clips),
            inner: Mutex::new(inner),
            changed: Notify::new(),
        };
        this.publish();
        Ok(Arc::new(this))
    }

    /// Runs until the service ends.
    pub async fn run(self: Arc<Self>) {
        let (tell, mut events) = mpsc::unbounded_channel();
        let mut watch: Option<Watch> = None;
        loop {
            // Waiting for a display or a disk must not hold up other work.
            let (this, tell, old) = (self.clone(), tell.clone(), watch.take());
            let turn = tokio::task::spawn_blocking(move || this.turn(old, &tell));
            let pause = match turn.await {
                Ok((next, pause)) => {
                    watch = next;
                    pause
                }
                Err(error) => {
                    tracing::error!(%error, "following the clipboard failed");
                    RETRY
                }
            };
            tokio::select! {
                () = self.changed.notified() => {}
                () = tokio::time::sleep(pause) => {}
                Some(first) = events.recv() => {
                    let mut latest = first;
                    // Only what is on the clipboard now can still be read.
                    while let Ok(event) = events.try_recv() {
                        if !matches!(latest, Event::Disconnected(_)) {
                            latest = event;
                        }
                    }
                    match latest {
                        Event::Changed(change) if change.is_own() => {}
                        Event::Changed(_) => {
                            let this = self.clone();
                            let _ = tokio::task::spawn_blocking(move || this.capture()).await;
                        }
                        Event::Disconnected(reason) => {
                            tracing::info!(reason, "the clipboard connection ended");
                            watch = None;
                            let mut inner = lock(&self.inner);
                            inner.clipboard = None;
                            inner.held = None;
                        }
                    }
                }
            }
        }
    }

    /// Brings everything in line with the settings, the time and the display.
    fn turn(
        &self,
        watch: Option<Watch>,
        tell: &mpsc::UnboundedSender<Event>,
    ) -> (Option<Watch>, Duration) {
        self.tidy();
        let mut pause = Duration::from_secs(3600);
        if lock(&self.inner).clipboard.is_none() {
            match (self.open)() {
                Ok(clipboard) => {
                    let mut inner = lock(&self.inner);
                    inner.clipboard = Some(clipboard);
                    inner.access = ClipboardAccess::Full;
                }
                Err(error) => {
                    pause = self.missing(&error);
                }
            }
        }
        let (clipboard, wanted, until) = {
            let inner = lock(&self.inner);
            let until = inner.private.and_then(|p| p.until);
            (inner.clipboard.clone(), inner.is_watching(), until)
        };
        let watch = match (clipboard, watch) {
            (Some(_), Some(watch)) if wanted => Some(watch),
            (Some(clipboard), None) if wanted => {
                let tell = tell.clone();
                let started = clipboard.watch(Box::new(move |event| {
                    let _ = tell.send(event);
                }));
                match started {
                    Ok(watch) => Some(watch),
                    Err(error) => {
                        lock(&self.inner).clipboard = None;
                        pause = self.missing(&error);
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some(until) = until {
            // Past already means that the end could not be stored. Trying later is enough.
            let left =
                u64::try_from(until - now()).map_or(RETRY, |ms| Duration::from_millis(ms + 1));
            pause = pause.min(left);
        }
        self.publish();
        (watch, pause)
    }

    fn missing(&self, error: &ClipboardError) -> Duration {
        let (reason, pause) = match error {
            ClipboardError::Unavailable(reason) => {
                let lasting = matches!(reason, Reason::NoDisplay | Reason::NoDataControl);
                (reason.to_string(), if lasting { RARELY } else { RETRY })
            }
            other => (other.to_string(), RETRY),
        };
        tracing::info!(reason, "the clipboard cannot be watched");
        lock(&self.inner).access = ClipboardAccess::Unavailable { reason };
        pause
    }

    /// Ends private mode in time and removes what is too old.
    fn tidy(&self) {
        drop(self.fresh());
        let over = lock(&self.inner)
            .private
            .is_some_and(|p| p.until.is_some_and(|until| until <= now()));
        if !over {
            return;
        }
        // Stored first, like every end of private mode.
        match lock(&self.store).set_value(PRIVATE, &None::<Private>) {
            Ok(()) => lock(&self.inner).private = None,
            Err(error) => tracing::error!(%error, "could not save the end of private mode"),
        }
    }

    /// Reads what somebody just copied and keeps it.
    fn capture(&self) {
        let clipboard = {
            let inner = lock(&self.inner);
            if !inner.is_watching() {
                return;
            }
            inner.clipboard.clone()
        };
        let Some(clipboard) = clipboard else { return };
        let found = match clipboard.read(LIMIT) {
            Ok(Some(found)) if !found.sensitive => found,
            Ok(_) => return,
            Err(error) => {
                tracing::info!(%error, "a copied value was not kept");
                return;
            }
        };
        let Some(body) = body_of(found.content) else {
            return;
        };
        {
            let clips = self.fresh();
            // Private mode may have started while the other program answered, or while
            // somebody else held the entries.
            if !lock(&self.inner).is_watching() {
                return;
            }
            if let Err(error) = clips.add(&body, None, now()) {
                tracing::info!(%error, "a copied value was not kept");
                return;
            }
            self.expire(&clips);
            self.counted(&clips);
        }
        self.publish();
    }

    /// Follows changed settings. The history moves to the disk or back to memory, and is
    /// removed when it is no longer wanted.
    pub fn configure(&self) -> Result<(), Failure> {
        let mut wanted = lock(&self.store).settings().map_err(storage)?.clipboard;
        let mut clips = lock(&self.clips);
        let before = lock(&self.inner).settings.clone();
        let mut moved = Ok(());
        if wanted.persist != before.persist {
            let target = wanted.persist.then_some(self.file.as_path());
            match clips.moved_to(target) {
                Ok(next) => {
                    *clips = next;
                    if !wanted.persist {
                        remove_files(&self.file);
                    }
                    lock(&self.inner).storage = if wanted.persist {
                        ClipboardStorage::Disk
                    } else {
                        ClipboardStorage::Memory
                    };
                }
                Err(error) => {
                    // The setting must not claim what does not exist.
                    wanted.persist = before.persist;
                    let store = lock(&self.store);
                    if let Err(error) = store.settings().and_then(|mut all| {
                        all.clipboard.persist = before.persist;
                        store.save_settings(&all)
                    }) {
                        tracing::error!(%error, "could not undo the change of a setting");
                    }
                    moved = Err(storage(error));
                }
            }
        }
        if before.history && !wanted.history {
            clips.clear(true).map_err(storage)?;
            // A file that could not be opened still holds what was copied.
            if lock(&self.inner).storage == ClipboardStorage::Failed {
                remove_files(&self.file);
            }
        }
        lock(&self.inner).settings = wanted;
        self.counted(&clips);
        drop(clips);
        self.changed.notify_one();
        self.publish();
        moved
    }

    pub fn set_private(&self, on: bool, minutes: Option<u32>) -> Result<(), Failure> {
        let private = on.then(|| Private {
            until: minutes.map(|m| now() + i64::from(m) * 60_000),
        });
        // Turning it on takes effect before it is stored, and stays if storing fails.
        // Turning it off only counts once it is stored.
        if on {
            lock(&self.inner).private = private;
        }
        let stored = lock(&self.store)
            .set_value(PRIVATE, &private)
            .map_err(storage);
        if !on && stored.is_ok() {
            lock(&self.inner).private = None;
        }
        self.changed.notify_one();
        self.publish();
        stored
    }

    pub fn page(&self, search: &str, offset: usize, limit: usize) -> Result<Vec<Clip>, Failure> {
        self.fresh()
            .page(search, offset, limit.min(PAGE))
            .map_err(storage)
    }

    pub fn add_text(&self, text: String) -> Result<(), Failure> {
        if !lock(&self.inner).settings.history {
            return Err(refused("The clipboard history is off."));
        }
        if text.is_empty() {
            return Err(refused("There is no text."));
        }
        self.change(|clips| {
            clips
                .add(&ClipBody::Text(text), None, now())
                .map(drop)
                .map_err(kept)
        })
    }

    /// Puts something from a phone on the clipboard, and into the history if there is one.
    pub fn receive(&self, body: ClipBody, origin: &str) -> Result<(), &'static str> {
        let clipboard = lock(&self.inner).clipboard.clone();
        let written = clipboard.map(|clipboard| clipboard.write(&content_of(body.clone()), false));
        let mut held = match written {
            Some(Ok(held)) => Some(held),
            Some(Err(error)) => {
                tracing::info!(%error, "something from a phone was not put on the clipboard");
                None
            }
            None => None,
        };
        let is_copied = held.is_some();
        let is_kept = {
            let clips = self.fresh();
            // Asked only now, because private mode may have started meanwhile.
            let is_kept = lock(&self.inner).is_watching()
                && match clips.add(&body, Some(origin), now()) {
                    Ok(_) => true,
                    Err(error) => {
                        tracing::info!(%error, "something from a phone was not kept");
                        false
                    }
                };
            if is_kept {
                self.expire(&clips);
                self.counted(&clips);
            }
            is_kept
        };
        if is_copied {
            std::mem::swap(&mut lock(&self.inner).held, &mut held);
        }
        // The previous content is given up only here, outside of the locks.
        drop(held);
        self.publish();
        if is_copied || is_kept {
            Ok(())
        } else {
            Err("The clipboard of the computer cannot be changed from here.")
        }
    }

    pub(crate) fn is_private(&self) -> bool {
        lock(&self.inner).private.is_some()
    }

    /// What is on the clipboard now, for a phone that may see it.
    pub fn current(&self) -> Result<Option<ClipBody>, &'static str> {
        let clipboard = {
            let inner = lock(&self.inner);
            if inner.private.is_some() {
                return Err("Private mode is on at the computer.");
            }
            inner.clipboard.clone()
        };
        let clipboard = clipboard.ok_or("The clipboard of the computer cannot be read.")?;
        let found = clipboard.read(LIMIT).map_err(|error| {
            tracing::info!(%error, "the clipboard could not be read for a phone");
            "The clipboard of the computer cannot be read."
        })?;
        // The other program may have taken a while to answer.
        if lock(&self.inner).private.is_some() {
            return Err("Private mode is on at the computer.");
        }
        match found {
            Some(found) if found.sensitive => Err("What is copied is marked as secret."),
            Some(found) => Ok(body_of(found.content)),
            None => Ok(None),
        }
    }

    /// Makes an entry available to every other program.
    pub fn copy(&self, id: i64) -> Result<(), Failure> {
        let body = self.body(id)?;
        let clipboard = lock(&self.inner).clipboard.clone();
        let Some(clipboard) = clipboard else {
            return Err(unavailable("this desktop lets only windows copy"));
        };
        let held = clipboard
            .write(&content_of(body), false)
            .map_err(|error| unavailable(&error.to_string()))?;
        let mut old = Some(held);
        let touched = self.change(|clips| clips.touch(id, now()).map_err(storage));
        std::mem::swap(&mut lock(&self.inner).held, &mut old);
        // The previous content is given up only here, outside of the locks.
        drop(old);
        touched
    }

    pub fn text(&self, id: i64) -> Result<String, Failure> {
        let text = match self.body(id)? {
            ClipBody::Text(text) | ClipBody::Link(text) | ClipBody::Rich { text, .. } => text,
            ClipBody::Files(paths) => paths.join("\n"),
            ClipBody::Image { .. } => return Err(refused("This entry is a picture.")),
        };
        let line = serde_json::to_string(&text).map_or(usize::MAX, |line| line.len());
        if line > MAX_LINE - 1024 {
            return Err(refused("This text is too long to be handed to a window."));
        }
        Ok(text)
    }

    /// Base64 of the small picture that was made when the entry arrived.
    pub fn picture(&self, id: i64) -> Result<String, Failure> {
        let thumb = self.fresh().thumb(id).map_err(storage)?;
        let thumb = thumb.ok_or_else(|| Failure {
            code: ErrorCode::NoPicture,
            message: "This entry has no picture.".into(),
        })?;
        Ok(BASE64_STANDARD.encode(thumb))
    }

    pub fn pin(&self, id: i64, on: bool) -> Result<(), Failure> {
        self.change(|clips| known(clips.pin(id, on).map_err(kept)))
    }

    pub fn remove(&self, id: i64) -> Result<(), Failure> {
        self.change(|clips| known(clips.remove(id).map_err(storage)))
    }

    pub fn clear(&self) -> Result<(), Failure> {
        self.change(|clips| clips.clear(false).map_err(storage))
    }

    pub(crate) fn body(&self, id: i64) -> Result<ClipBody, Failure> {
        let body = self.fresh().body(id).map_err(storage)?;
        body.ok_or_else(unknown)
    }

    /// The entries, after what is too old or too much has gone.
    fn fresh(&self) -> MutexGuard<'_, Clips> {
        let clips = lock(&self.clips);
        if self.expire(&clips) {
            self.counted(&clips);
            self.publish();
        }
        clips
    }

    fn expire(&self, clips: &Clips) -> bool {
        let (days, items) = {
            let inner = lock(&self.inner);
            (inner.settings.days, inner.settings.items)
        };
        clips.expire(days, items, now()).unwrap_or_else(|error| {
            tracing::error!(%error, "could not tidy the clipboard history");
            false
        })
    }

    /// Takes in a change of the entries. Called while they are locked, so that the counts
    /// and the revision reach the hub in order.
    fn counted(&self, clips: &Clips) {
        let (entries, pinned) = clips.counts().unwrap_or_else(|error| {
            tracing::error!(%error, "could not count the clipboard history");
            (0, 0)
        });
        let mut inner = lock(&self.inner);
        inner.entries = entries;
        inner.pinned = pinned;
        inner.revision += 1;
    }

    fn change(&self, work: impl FnOnce(&Clips) -> Result<(), Failure>) -> Result<(), Failure> {
        {
            let clips = self.fresh();
            work(&clips)?;
            self.expire(&clips);
            self.counted(&clips);
        }
        self.publish();
        Ok(())
    }

    fn publish(&self) {
        // Held until it is handed over, so that states arrive in order.
        let inner = lock(&self.inner);
        self.hub.set_clipboard(ClipboardState {
            access: inner.access.clone(),
            private: inner.private,
            entries: inner.entries,
            pinned: inner.pinned,
            storage: inner.storage,
            revision: inner.revision,
        });
    }
}

impl Inner {
    fn is_watching(&self) -> bool {
        self.settings.history && self.private.is_none()
    }
}

/// The database and the files SQLite keeps next to it. Nothing is overwritten first.
fn remove_files(file: &Path) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut name = file.as_os_str().to_owned();
        name.push(suffix);
        match std::fs::remove_file(&name) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::error!(%error, "could not remove the stored clipboard history"),
        }
    }
}

/// Nothing for file names that are no text, because they could not be shown.
fn body_of(content: Content) -> Option<ClipBody> {
    Some(match content {
        Content::Text(text) if text.is_empty() => return None,
        Content::Text(text) => ClipBody::Text(text),
        Content::Link(link) => ClipBody::Link(link),
        Content::Html { html, text } => ClipBody::Rich { html, text },
        Content::Image { mime, bytes } => ClipBody::Image { mime, bytes },
        Content::Files(paths) => ClipBody::Files(
            paths
                .into_iter()
                .map(|path| path.into_os_string().into_string())
                .collect::<Result<_, _>>()
                .ok()?,
        ),
    })
}

fn content_of(body: ClipBody) -> Content {
    match body {
        ClipBody::Text(text) => Content::Text(text),
        ClipBody::Link(link) => Content::Link(link),
        ClipBody::Rich { html, text } => Content::Html { html, text },
        ClipBody::Image { mime, bytes } => Content::Image { mime, bytes },
        ClipBody::Files(paths) => Content::Files(paths.into_iter().map(PathBuf::from).collect()),
    }
}

fn known(found: Result<bool, Failure>) -> Result<(), Failure> {
    if found? { Ok(()) } else { Err(unknown()) }
}

fn kept(error: ClipError) -> Failure {
    match error {
        ClipError::Store(error) => storage(error),
        ClipError::NoRoom => refused(
            "There is not enough room next to the pinned entries. Unpin something to make room.",
        ),
        ClipError::NoPicture(why) => refused(&format!("This picture cannot be kept: {why}.")),
    }
}

fn unknown() -> Failure {
    Failure {
        code: ErrorCode::UnknownClip,
        message: "This entry is no longer in the clipboard history.".into(),
    }
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

fn unavailable(reason: &str) -> Failure {
    Failure {
        code: ErrorCode::ClipboardUnavailable,
        message: format!("The clipboard cannot be used: {reason}."),
    }
}

#[cfg(all(test, feature = "simulation"))]
mod tests {
    use std::sync::mpsc;

    use orchard_core::store::Settings;

    use super::*;
    use crate::hub::Timing;
    use crate::simulation::SimulatedBus;

    #[test]
    fn private_mode_does_not_wait_for_a_long_search() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("orchard.db")).unwrap();
        store.save_settings(&Settings::default()).unwrap();
        let store = Arc::new(Mutex::new(store));
        let bus = Arc::new(SimulatedBus::default());
        let hub = Hub::new(bus, store.clone(), Timing::default(), true).unwrap();
        let open = || Err(ClipboardError::Unavailable(Reason::NoDisplay));
        let pasteboard =
            Pasteboard::new(hub, store, dir.path().join("clips.db"), Box::new(open)).unwrap();
        // A search, a backup and a VACUUM all hold this lock.
        let busy = lock(&pasteboard.clips);
        let (done, finished) = mpsc::channel();
        let other = pasteboard.clone();
        std::thread::spawn(move || {
            other.set_private(true, None).unwrap();
            other.set_private(false, None).unwrap();
            done.send(()).unwrap();
        });
        let waited = finished.recv_timeout(Duration::from_secs(5));
        drop(busy);
        assert!(waited.is_ok(), "private mode waited for the entries");
    }
}
