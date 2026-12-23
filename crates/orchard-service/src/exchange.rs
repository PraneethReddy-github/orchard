//! What paired phones can reach: a shared clipboard, files for them, and files from them.
//!
//! The network side lives in `orchard-gateway` and knows only [`Door`].

use std::collections::HashSet;
use std::fs::DirBuilder;
use std::io;
use std::net::IpAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, TryLockError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use orchard_core::clips::ClipBody;
use orchard_core::protocol::{
    ErrorCode, ExchangeState, Exchanged, Failure, Grant, NoteKind, Phone, PhoneRequest, Rights,
    SharedClipboard, Wireless, WirelessState,
};
use orchard_core::store::{Store, StoreError};
use orchard_gateway::{
    Action, Backend, BackendError, Bytes, Clip, Device, Download, ImageFormat, NoteKind as OutKind,
    OfferFile, OfferState, OutNote, OutboxItem, Pairing, Scope, Sink, TokenHash, Upload,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tokio::sync::{oneshot, watch};

use crate::controls::{Controls, summary};
use crate::hub::{Hub, lock, now, storage};
use crate::notes::Notes;
use crate::pack::pack;
use crate::pasteboard::Pasteboard;

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// How long an exchange stays possible.
const LIFETIME: i64 = DAY;
/// How long somebody has to look at an offer.
const PATIENCE: i64 = HOUR;
/// How long finished exchanges stay in the list.
const KEPT: i64 = 7 * DAY;
/// An entry that was fetched can be fetched again this long, because an answer can get lost.
const AGAIN: i64 = 60_000;
const ONCE: i64 = 10 * 60_000;
const LONGEST_SHARE: u32 = 8 * 60;
const LONGEST_CONTROL: u32 = 8 * 60;
/// Left free on the drive that receives files.
const RESERVE: u64 = 1 << 30;
const MAX_PHONES: usize = 16;
const MAX_OFFERS: usize = 4;
/// Offers of one phone that are not over, answered or not.
const MAX_OPEN: usize = 32;
/// Ended exchanges that stay in the list.
const MAX_ENDED: usize = 200;
/// Free space is looked at again after this much arrived, because sizes can be unknown.
const LOOK: u64 = 64 << 20;
const MAX_SENT: usize = 100;
const NAMES: usize = 5;
const PROGRESS: Duration = Duration::from_millis(500);
const CANCELLED: BackendError = BackendError::Refused("This was cancelled at the computer.");
const PART: &str = ".orchard-part-";

pub struct Exchange {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    pasteboard: Arc<Pasteboard>,
    pub(crate) pairing: Pairing,
    pub notes: Arc<Notes>,
    pub controls: Arc<Controls>,
    /// Used unless the settings name another folder.
    folder: PathBuf,
    /// Holds only packed folders that wait for a phone.
    outgoing: PathBuf,
    packing: Mutex<()>,
    inner: Mutex<Inner>,
    /// The ids of all phones, for requests that must end with their phone.
    present: watch::Sender<HashSet<String>>,
}

struct Inner {
    state: WirelessState,
    phones: Vec<(Phone, TokenHash)>,
    /// Who gets the next key, if it is no new phone.
    renewing: Option<String>,
    asking: Option<(PhoneRequest, oneshot::Sender<Option<Rights>>)>,
    asked: u32,
    shared: Option<Shared>,
    records: Vec<Record>,
    /// Files that are being received.
    busy: HashSet<(String, usize)>,
    told: Instant,
}

struct Shared {
    until: i64,
    /// Without it, whatever is on the clipboard is shared.
    entry: Option<ClipBody>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    summary: Exchanged,
    files: Vec<File>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct File {
    name: String,
    /// Zero while a phone could not tell.
    size: u64,
    done: bool,
    /// The phone does not want it.
    #[serde(default)]
    refused: bool,
    /// What is sent. Absent for files from a phone.
    source: Option<Source>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Source {
    path: PathBuf,
    modified: u64,
    /// The phone fetched all of it, so it may say that it is saved.
    fetched: bool,
}

impl File {
    /// Whether what was chosen is still at its place.
    fn is_unchanged(&self) -> bool {
        self.source.as_ref().is_some_and(|source| {
            source.path.metadata().is_ok_and(|found| {
                found.is_file() && found.len() == self.size && modified(&found) == source.modified
            })
        })
    }
}

impl Record {
    fn count(&mut self) {
        self.summary.bytes = self.files.iter().map(|f| f.size).sum();
        let done = self.files.iter().filter(|f| f.done);
        self.summary.done_files = done.clone().count() as u64;
        self.summary.done_bytes = done.map(|f| f.size).sum();
    }

    fn is_open(&self) -> bool {
        matches!(
            self.summary.state,
            ExchangeState::Waiting | ExchangeState::Accepted
        )
    }
}

impl Exchange {
    pub fn new(
        hub: Arc<Hub>,
        store: Arc<Mutex<Store>>,
        pasteboard: Arc<Pasteboard>,
        folder: PathBuf,
        outgoing: PathBuf,
    ) -> Result<Arc<Self>, StoreError> {
        let (phones, records) = {
            let store = lock(&store);
            (store.phones()?, store.exchanges::<Record>()?)
        };
        let notes = Notes::new(hub.clone(), store.clone())?;
        let controls = Controls::new(hub.clone(), "wpctl".into());
        let ids = phones.iter().map(|(phone, _)| phone.id.clone()).collect();
        let phones = phones
            .into_iter()
            .map(|(phone, token)| (phone, TokenHash::from_bytes(token)))
            .collect();
        let exchange = Arc::new(Self {
            hub,
            store,
            pasteboard,
            pairing: Pairing::default(),
            notes,
            controls,
            folder,
            outgoing,
            packing: Mutex::default(),
            inner: Mutex::new(Inner {
                state: WirelessState::Off,
                phones,
                asking: None,
                renewing: None,
                asked: 0,
                shared: None,
                records,
                busy: HashSet::new(),
                told: Instant::now(),
            }),
            present: watch::channel(ids).0,
        });
        exchange.tidy();
        exchange.sweep();
        Ok(exchange)
    }

    /// Removes what was cut off when the computer or this service stopped suddenly.
    fn sweep(&self) {
        let chosen = lock(&self.store).settings().ok();
        let folder = chosen.and_then(|s| s.wireless.folder).map(PathBuf::from);
        let Ok(entries) = std::fs::read_dir(folder.as_ref().unwrap_or(&self.folder)) else {
            return;
        };
        for entry in entries.flatten() {
            let is_part = entry.file_name().to_string_lossy().starts_with(PART);
            // Another service may be receiving into the same folder.
            let is_old = entry.metadata().is_ok_and(|found| {
                let age = found
                    .modified()
                    .map(|time| time.elapsed().unwrap_or_default());
                found.is_file() && age.is_ok_and(|age| age > Duration::from_secs(3600))
            });
            if is_part
                && is_old
                && let Err(error) = std::fs::remove_file(entry.path())
            {
                tracing::warn!(%error, "could not remove an unfinished file");
            }
        }
    }

    pub(crate) fn set_state(&self, state: WirelessState) {
        lock(&self.inner).state = state;
        self.publish();
    }

    pub fn pairing_code(&self) -> Result<(String, i64), Failure> {
        if !matches!(lock(&self.inner).state, WirelessState::On { .. }) {
            return Err(refused("The connection for phones is not ready."));
        }
        let code = self.pairing.new_code().map_err(|error| Failure {
            code: ErrorCode::Internal,
            message: format!("No code could be made: {error}."),
        })?;
        Ok((code, now() + 300_000))
    }

    /// `replaces` is a phone that is known already and only gets a new key.
    pub fn answer_phone(
        &self,
        request: u32,
        rights: Option<Rights>,
        replaces: Option<String>,
    ) -> Result<(), Failure> {
        let asking = {
            let mut inner = lock(&self.inner);
            let is_known = |id: &String| inner.phones.iter().any(|(phone, _)| phone.id == *id);
            if replaces.as_ref().is_some_and(|id| !is_known(id)) {
                return Err(unknown());
            }
            let asking = inner
                .asking
                .take_if(|(asking, _)| asking.request == request);
            if asking.is_some() {
                inner.renewing = replaces;
            }
            asking
        };
        let answered = asking.is_some_and(|(_, answer)| answer.send(rights).is_ok());
        self.publish();
        if answered {
            Ok(())
        } else {
            Err(refused("The phone stopped waiting. Start again on it."))
        }
    }

    pub fn change_phone(&self, id: &str, name: &str, rights: Rights) -> Result<(), Failure> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
            return Err(refused("Give the phone a name of up to 64 characters."));
        }
        {
            let mut inner = lock(&self.inner);
            let phone = inner.phones.iter_mut().find(|(phone, _)| phone.id == id);
            let (phone, token) = phone.ok_or_else(unknown)?;
            let changed = Phone {
                name: name.into(),
                rights,
                ..phone.clone()
            };
            lock(&self.store)
                .save_phone(&changed, token.as_bytes())
                .map_err(storage)?;
            *phone = changed;
        }
        self.publish();
        Ok(())
    }

    pub fn remove_phone(&self, id: &str) -> Result<(), Failure> {
        {
            let mut inner = lock(&self.inner);
            // It loses its access here even if the database cannot be written.
            inner.phones.retain(|(phone, _)| phone.id != id);
            inner.records.retain(|record| record.summary.phone != id);
        }
        self.present.send_modify(|present| {
            present.remove(id);
        });
        self.publish();
        self.notes.forget_phone(id);
        self.controls.refuse(id);
        self.rest();
        self.drop_packed();
        lock(&self.store).remove_phone(id).map_err(storage)
    }

    pub fn share_clipboard(&self, minutes: Option<u32>) -> Result<(), Failure> {
        lock(&self.inner).shared = minutes.filter(|m| *m > 0).map(|minutes| Shared {
            until: now() + i64::from(minutes.min(LONGEST_SHARE)) * 60_000,
            entry: None,
        });
        self.publish();
        Ok(())
    }

    /// Lets a phone do more for a while. Pairing never gives this.
    pub fn allow_control(
        &self,
        id: &str,
        grant: Grant,
        minutes: Option<u32>,
    ) -> Result<(), Failure> {
        let minutes = minutes.filter(|m| *m > 0);
        let until = minutes.map(|m| now() + i64::from(m.min(LONGEST_CONTROL)) * 60_000);
        {
            let mut inner = lock(&self.inner);
            let phone = inner.phones.iter_mut().find(|(phone, _)| phone.id == id);
            let (phone, token) = phone.ok_or_else(unknown)?;
            let before = phone.clone();
            match grant {
                Grant::Actions => phone.control = until,
                Grant::Summary => phone.summary = until,
            }
            let saved = lock(&self.store).save_phone(phone, token.as_bytes());
            if let Err(error) = saved {
                // Taking it away works for now even if it cannot be written.
                if until.is_some() {
                    *phone = before;
                }
                return Err(storage(error));
            }
        }
        self.publish();
        if grant == Grant::Actions && until.is_none() {
            self.controls.refuse(id);
            self.rest();
        }
        Ok(())
    }

    fn may_control(&self, id: &str) -> bool {
        let inner = lock(&self.inner);
        let phone = inner.phones.iter().find(|(phone, _)| phone.id == id);
        phone.is_some_and(|(phone, _)| phone.control.is_some_and(|until| until > now()))
    }

    /// Gives the permission to press keys back once nobody may use it.
    fn rest(&self) {
        let time = now();
        let is_used = |(phone, _): &(Phone, TokenHash)| phone.control.is_some_and(|u| u > time);
        let is_needed = lock(&self.inner).phones.iter().any(is_used);
        if !is_needed && let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let controls = self.controls.clone();
            runtime.spawn(async move { controls.rest().await });
        }
    }

    pub fn send_note(&self, phone: &str, kind: NoteKind, text: &str) -> Result<(), Failure> {
        self.may_note(phone)?;
        self.notes.add(phone, false, kind, text)
    }

    fn may_note(&self, phone: &str) -> Result<(), Failure> {
        let inner = lock(&self.inner);
        let phone = inner.phones.iter().find(|(p, _)| p.id == phone);
        let (phone, _) = phone.ok_or_else(unknown)?;
        if phone.rights.notes {
            Ok(())
        } else {
            Err(refused("This phone may not exchange notes."))
        }
    }

    /// Moves a picture of the screen to what waits for a phone.
    fn send_picture(&self, phone: &str, picture: &Path) -> Result<(), Failure> {
        let done = self.may_add(phone, 1).and_then(|()| {
            let _turn = lock(&self.packing);
            let id = uuid::Uuid::new_v4().simple();
            let to = self.outgoing.join(format!("{id}.png"));
            let copied = DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.outgoing)
                .and_then(|()| std::fs::copy(picture, &to));
            copied.map_err(|error| refused(&format!("The picture has no place: {error}.")))?;
            let time = chrono::Local::now().format("%Y-%m-%d %H-%M-%S");
            let file = File {
                name: format!("Screen {time}.png"),
                ..to_send(&to)?
            };
            let added = now();
            self.add(record(phone, false, vec![file], added, added + LIFETIME))
        });
        // The desktop made it only for this.
        if let Err(error) = std::fs::remove_file(picture) {
            tracing::warn!(%error, "a picture of the screen stays where the desktop put it");
        }
        self.publish();
        self.drop_packed();
        done
    }

    pub fn share_clip(&self, id: i64) -> Result<(), Failure> {
        let entry = self.pasteboard.body(id)?;
        lock(&self.inner).shared = Some(Shared {
            until: now() + ONCE,
            entry: Some(entry),
        });
        self.publish();
        Ok(())
    }

    /// Offers files to a phone. Folders are packed first, which can take minutes.
    pub fn send_files(&self, phone: &str, paths: &[String]) -> Result<(), Failure> {
        if paths.is_empty() {
            return Err(refused("Choose at least one file."));
        }
        self.may_add(phone, paths.len())?;
        // Asked once, so that a folder is never packed without its turn.
        let chosen: Vec<(&Path, bool)> = paths
            .iter()
            .map(|path| (Path::new(path), Path::new(path).is_dir()))
            .collect();
        // Everything is looked at before the long part begins.
        for (path, _) in chosen.iter().filter(|(_, is_folder)| !is_folder) {
            to_send(path)?;
        }
        let has_folder = chosen.iter().any(|(_, is_folder)| *is_folder);
        let turn = has_folder.then(|| lock(&self.packing));
        let files = chosen
            .iter()
            .map(|(path, is_folder)| {
                if *is_folder {
                    self.packed(phone, path)
                } else {
                    to_send(path)
                }
            })
            .collect::<Result<Vec<_>, _>>();
        let added = now();
        let done = files.and_then(|files| {
            // Much can have changed while a folder was packed.
            self.may_add(phone, files.len())?;
            self.add(record(phone, false, files, added, added + LIFETIME))
        });
        drop(turn);
        self.publish();
        self.drop_packed();
        done
    }

    /// Whether a phone may fetch files, and so many more can wait for it.
    fn may_add(&self, phone: &str, files: usize) -> Result<(), Failure> {
        self.may_get_files(phone)?;
        let open = |r: &&Record| r.is_open() && r.summary.phone == phone && !r.summary.incoming;
        let waiting: usize = lock(&self.inner)
            .records
            .iter()
            .filter(open)
            .map(|r| r.files.len())
            .sum();
        if waiting + files > MAX_SENT {
            return Err(refused("At most 100 files can wait for one phone."));
        }
        Ok(())
    }

    fn may_get_files(&self, phone: &str) -> Result<(), Failure> {
        let inner = lock(&self.inner);
        let phone = inner.phones.iter().find(|(p, _)| p.id == phone);
        let (phone, _) = phone.ok_or_else(unknown)?;
        if phone.rights.get_files {
            Ok(())
        } else {
            Err(refused("This phone may not fetch files."))
        }
    }

    /// Packs a folder for a phone. Only while `packing` is held.
    fn packed(&self, phone: &str, folder: &Path) -> Result<File, Failure> {
        let shown = folder.display();
        if !folder.is_absolute() {
            return Err(refused(&format!("{shown} is no full path.")));
        }
        let name = folder.file_name().and_then(|name| name.to_str());
        let name = name.ok_or_else(|| refused(&format!("{shown} cannot be sent as a whole.")))?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.outgoing)
            .map_err(|error| refused(&format!("The ZIP file has no place: {error}.")))?;
        // It would pack itself, and Orchard's own records with it.
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.into());
        if real(&self.outgoing).starts_with(real(folder)) {
            return Err(refused(&format!(
                "{shown} holds Orchard's own data. Send a part of it."
            )));
        }
        let id = uuid::Uuid::new_v4().simple();
        let to = self.outgoing.join(format!("{id}.zip"));
        let may_go_on = || {
            self.may_get_files(phone)
                .map_err(|failure| failure.message)?;
            has_room(&self.outgoing, 0)
                .map_err(|_| "There is not enough free space to pack the folder.".to_owned())
        };
        pack(folder, name, &to, &may_go_on).map_err(|message| refused(&message))?;
        Ok(File {
            name: format!("{name}.zip"),
            ..to_send(&to)?
        })
    }

    /// Removes the packed folders that no phone can fetch any more.
    fn drop_packed(&self) {
        // Whoever is packing does this afterwards.
        let _turn = match self.packing.try_lock() {
            Ok(turn) => turn,
            Err(TryLockError::Poisoned(turn)) => turn.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let Ok(entries) = std::fs::read_dir(&self.outgoing) else {
            return;
        };
        let wanted: HashSet<PathBuf> = lock(&self.inner)
            .records
            .iter()
            .filter(|record| record.is_open())
            .flat_map(|record| &record.files)
            .filter(|file| !file.done && !file.refused)
            .filter_map(|file| file.source.as_ref())
            .map(|source| source.path.clone())
            .collect();
        for path in entries.flatten().map(|entry| entry.path()) {
            if !wanted.contains(&path)
                && let Err(error) = std::fs::remove_file(&path)
            {
                tracing::warn!(%error, "could not remove a packed folder");
            }
        }
    }

    pub fn answer_offer(&self, id: &str, accept: bool) -> Result<(), Failure> {
        self.change(id, |record| {
            if !record.summary.incoming || record.summary.state != ExchangeState::Waiting {
                return Err(refused("This offer was answered already."));
            }
            if accept {
                record.summary.state = ExchangeState::Accepted;
                record.summary.until = now() + LIFETIME;
            } else {
                record.summary.state = ExchangeState::Declined;
            }
            Ok(())
        })
    }

    pub fn remove_exchange(&self, id: &str) -> Result<(), Failure> {
        lock(&self.inner).records.retain(|r| r.summary.id != id);
        self.publish();
        self.drop_packed();
        lock(&self.store).remove_exchange(id).map_err(storage)
    }

    /// Ends what is over. Called about once a minute.
    pub(crate) fn tidy(&self) {
        let time = now();
        for (phone, _) in &mut lock(&self.inner).phones {
            phone.control.take_if(|until| *until <= time);
            phone.summary.take_if(|until| *until <= time);
        }
        self.rest();
        self.notes.tidy();
        let mut ended = Vec::new();
        let mut old = Vec::new();
        {
            let mut inner = lock(&self.inner);
            inner.shared.take_if(|shared| shared.until <= time);
            for record in &mut inner.records {
                if record.is_open() && record.summary.until <= time {
                    record.summary.state = ExchangeState::Expired;
                    ended.push(record.clone());
                }
            }
            let ended_now = inner.records.iter().filter(|r| !r.is_open()).count();
            let mut surplus = ended_now.saturating_sub(MAX_ENDED);
            inner.records.retain(|record| {
                // The oldest come first.
                let is_old =
                    !record.is_open() && (surplus > 0 || record.summary.added + KEPT <= time);
                surplus = surplus.saturating_sub(usize::from(is_old));
                if is_old {
                    old.push(record.summary.id.clone());
                }
                !is_old
            });
        }
        {
            let store = lock(&self.store);
            for record in ended {
                if let Err(error) = store.save_exchange(&record.summary, &record) {
                    tracing::error!(%error, "could not save the end of an exchange");
                }
            }
            for id in old {
                if let Err(error) = store.remove_exchange(&id) {
                    tracing::error!(%error, "could not remove an old exchange");
                }
            }
        }
        self.publish();
        self.drop_packed();
    }

    /// The folder for files from phones, created if it is the usual one.
    fn target(&self) -> Result<PathBuf, BackendError> {
        let chosen = lock(&self.store)
            .settings()
            .map_err(|error| failed("the settings", &error))?
            .wireless
            .folder;
        match chosen.map(PathBuf::from) {
            // A folder that is missing may be on a drive that is not connected.
            Some(folder) if folder.is_dir() => Ok(folder),
            Some(_) => Err(BackendError::Refused(
                "The folder for received files is not there. Its drive may not be connected.",
            )),
            None => {
                std::fs::create_dir_all(&self.folder)
                    .map_err(|error| failed("the folder for received files", &error))?;
                Ok(self.folder.clone())
            }
        }
    }

    fn add(&self, record: Record) -> Result<(), Failure> {
        lock(&self.store)
            .save_exchange(&record.summary, &record)
            .map_err(storage)?;
        lock(&self.inner).records.push(record);
        Ok(())
    }

    /// Changes a record here and in the database, or nowhere.
    fn change<T>(
        &self,
        id: &str,
        work: impl FnOnce(&mut Record) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let answer = {
            let mut inner = lock(&self.inner);
            let record = inner.records.iter_mut().find(|r| r.summary.id == id);
            let record = record.ok_or_else(unknown)?;
            let mut changed = record.clone();
            let answer = work(&mut changed);
            if answer.is_ok() {
                lock(&self.store)
                    .save_exchange(&changed.summary, &changed)
                    .map_err(storage)?;
                *record = changed;
            }
            answer
        };
        self.publish();
        answer
    }

    fn publish(&self) {
        let folder = lock(&self.store)
            .settings()
            .ok()
            .and_then(|settings| settings.wireless.folder)
            .unwrap_or_else(|| self.folder.to_string_lossy().into_owned());
        // Held until it is handed over, so that states arrive in order.
        let mut inner = lock(&self.inner);
        inner.told = Instant::now();
        self.hub.set_wireless(Wireless {
            state: inner.state.clone(),
            phones: inner
                .phones
                .iter()
                .map(|(phone, _)| phone.clone())
                .collect(),
            request: inner.asking.as_ref().map(|(request, _)| request.clone()),
            shared: inner.shared.as_ref().map(|shared| SharedClipboard {
                until: shared.until,
                once: shared.entry.is_some(),
            }),
            exchanges: inner
                .records
                .iter()
                .rev()
                .map(|r| r.summary.clone())
                .collect(),
            folder,
        });
    }

    /// Counts bytes for the screen. The database only learns about whole files. False when the
    /// exchange was cancelled.
    fn progress(&self, id: &str, bytes: u64) -> bool {
        let is_due = {
            let mut inner = lock(&self.inner);
            let Some(record) = inner.records.iter_mut().find(|r| r.summary.id == id) else {
                return false;
            };
            record.summary.done_bytes += bytes;
            inner.told.elapsed() >= PROGRESS
        };
        if is_due {
            self.publish();
        }
        true
    }

    fn is_listed(&self, id: &str) -> bool {
        let inner = lock(&self.inner);
        inner.records.iter().any(|r| r.summary.id == id)
    }

    fn mark_fetched(&self, id: &str, index: usize) {
        let mut inner = lock(&self.inner);
        let record = inner.records.iter_mut().find(|r| r.summary.id == id);
        let file = record.and_then(|r| r.files.get_mut(index));
        if let Some(source) = file.and_then(|f| f.source.as_mut()) {
            source.fetched = true;
        }
    }

    /// Takes back what was counted for a file that did not arrive.
    fn recount(&self, id: &str) {
        if let Some(record) = lock(&self.inner)
            .records
            .iter_mut()
            .find(|r| r.summary.id == id)
        {
            record.count();
        }
        self.publish();
    }

    /// Finds a file for a phone, by the id that `outbox` gave out.
    fn outgoing(&self, device: &Device, item: &str) -> Result<(String, usize, File), BackendError> {
        let (id, index) = item.rsplit_once('_').ok_or(BackendError::NotFound)?;
        let index: usize = index.parse().map_err(|_| BackendError::NotFound)?;
        let inner = lock(&self.inner);
        let record = inner
            .records
            .iter()
            .find(|r| r.summary.id == id && r.summary.phone == device.id && !r.summary.incoming);
        let record = record.ok_or(BackendError::NotFound)?;
        let file = record.files.get(index).ok_or(BackendError::NotFound)?;
        let is_settled = file.done || file.refused;
        if !is_settled && (!record.is_open() || record.summary.until <= now()) {
            return Err(BackendError::NotFound);
        }
        Ok((id.into(), index, file.clone()))
    }

    fn incoming(&self, device: &Device, offer: &str) -> Result<Record, BackendError> {
        let inner = lock(&self.inner);
        let record = inner
            .records
            .iter()
            .find(|r| r.summary.id == offer && r.summary.phone == device.id && r.summary.incoming);
        record.cloned().ok_or(BackendError::NotFound)
    }
}

fn has_room(folder: &Path, bytes: u64) -> Result<(), BackendError> {
    let stats = rustix::fs::statvfs(folder)
        .map_err(|error| failed("the folder for received files", &error))?;
    let free = stats.f_bavail.saturating_mul(stats.f_frsize);
    if free < bytes.saturating_add(RESERVE) {
        return Err(BackendError::Refused(
            "There is not enough free space on the computer.",
        ));
    }
    Ok(())
}

fn record(phone: &str, incoming: bool, files: Vec<File>, added: i64, until: i64) -> Record {
    Record {
        summary: Exchanged {
            id: uuid::Uuid::new_v4().simple().to_string(),
            phone: phone.into(),
            incoming,
            state: ExchangeState::Waiting,
            added,
            until,
            names: files.iter().take(NAMES).map(|f| f.name.clone()).collect(),
            files: files.len() as u64,
            bytes: files.iter().map(|f| f.size).sum(),
            done_files: 0,
            done_bytes: 0,
        },
        files,
    }
}

fn to_send(path: &Path) -> Result<File, Failure> {
    let shown = path.display();
    if !path.is_absolute() {
        return Err(refused(&format!("{shown} is no full path.")));
    }
    let found = path
        .metadata()
        .map_err(|error| refused(&format!("{shown} cannot be sent: {error}.")))?;
    if !found.is_file() {
        return Err(refused(&format!("{shown} is no file.")));
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Ok(File {
        name: name.into_owned(),
        size: found.len(),
        done: false,
        refused: false,
        source: Some(Source {
            path: path.into(),
            modified: modified(&found),
            fetched: false,
        }),
    })
}

fn modified(found: &std::fs::Metadata) -> u64 {
    let time = found.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |age| u64::try_from(age.as_nanos()).unwrap_or(u64::MAX))
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

fn unknown() -> Failure {
    refused("This is not in the list any more.")
}

fn failed(what: &str, error: &dyn std::fmt::Display) -> BackendError {
    tracing::error!(%error, "could not use {what}");
    BackendError::Failed
}

fn scopes(rights: Rights) -> Vec<Scope> {
    [
        (rights.notes, Scope::Notes),
        (rights.send_clipboard, Scope::ClipboardSend),
        (rights.get_clipboard, Scope::ClipboardGet),
        (rights.send_files, Scope::FilesSend),
        (rights.get_files, Scope::FilesGet),
    ]
    .into_iter()
    .filter_map(|(on, scope)| on.then_some(scope))
    .collect()
}

/// Work with files and the database, away from the network's threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, BackendError> + Send + 'static,
) -> Result<T, BackendError> {
    let done = tokio::task::spawn_blocking(work).await;
    done.unwrap_or_else(|error| Err(failed("a worker", &error)))
}

/// The only part of the service that the network reaches.
pub struct Door(pub Arc<Exchange>);

#[async_trait]
impl Backend for Door {
    fn computer_name(&self) -> String {
        let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let name = name.trim();
        if name.is_empty() { "Linux" } else { name }.into()
    }

    async fn device(&self, token: &TokenHash) -> Option<Device> {
        let time = now();
        let (device, seen) = {
            let mut inner = lock(&self.0.inner);
            let (phone, _) = inner.phones.iter_mut().find(|(_, known)| known == token)?;
            let mut scopes = scopes(phone.rights);
            let lasts = |until: Option<i64>| until.is_some_and(|until| until > time);
            scopes.extend(lasts(phone.control).then_some(Scope::Control));
            scopes.extend(lasts(phone.summary).then_some(Scope::Status));
            let device = Device {
                id: phone.id.clone(),
                name: phone.name.clone(),
                scopes,
            };
            let is_news = phone.seen.is_none_or(|seen| time - seen >= 60_000);
            let seen = is_news.then(|| {
                phone.seen = Some(time);
                phone.id.clone()
            });
            (device, seen)
        };
        if let Some(id) = seen {
            let exchange = self.0.clone();
            tokio::task::spawn_blocking(move || {
                // It may have been changed or removed meanwhile, and that must stay so.
                let inner = lock(&exchange.inner);
                if let Some((phone, token)) = inner.phones.iter().find(|(p, _)| p.id == id)
                    && let Err(error) = lock(&exchange.store).save_phone(phone, token.as_bytes())
                {
                    tracing::error!(%error, "could not note when a phone was seen");
                }
                drop(inner);
                exchange.publish();
            });
        }
        Some(device)
    }

    async fn revoked(&self, device: &str) {
        let mut present = self.0.present.subscribe();
        // An error means that the service ends, which ends every request, too.
        let _ = present.wait_for(|ids| !ids.contains(device)).await;
    }

    async fn approve_pairing(
        &self,
        name: &str,
        from: IpAddr,
    ) -> Result<Option<Vec<Scope>>, BackendError> {
        let exchange = &self.0;
        let (answer, answered) = oneshot::channel();
        let request = {
            let mut inner = lock(&exchange.inner);
            if inner.asking.is_some() {
                return Err(BackendError::Refused("Another phone is being paired."));
            }
            if inner.phones.len() >= MAX_PHONES {
                return Err(BackendError::Refused(
                    "Too many phones are paired. Remove one at the computer.",
                ));
            }
            inner.asked += 1;
            let request = PhoneRequest {
                request: inner.asked,
                name: name.into(),
                from: from.to_canonical().to_string(),
            };
            let number = request.request;
            inner.asking = Some((request, answer));
            number
        };
        // The phone may stop waiting, which drops this future.
        let _question = Question(exchange, request);
        exchange.publish();
        let rights = answered.await.ok().flatten();
        Ok(rights.map(scopes))
    }

    async fn enroll(
        &self,
        name: &str,
        token: &TokenHash,
        scopes: &[Scope],
    ) -> Result<Device, BackendError> {
        let phone = Phone {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: name.into(),
            rights: Rights {
                send_clipboard: scopes.contains(&Scope::ClipboardSend),
                get_clipboard: scopes.contains(&Scope::ClipboardGet),
                send_files: scopes.contains(&Scope::FilesSend),
                get_files: scopes.contains(&Scope::FilesGet),
                without_asking: false,
                notes: scopes.contains(&Scope::Notes),
            },
            added: now(),
            seen: None,
            control: None,
            summary: None,
        };
        let device = Device {
            id: phone.id.clone(),
            name: phone.name.clone(),
            scopes: scopes.to_vec(),
        };
        let (exchange, token) = (self.0.clone(), token.clone());
        blocking(move || {
            let mut inner = lock(&exchange.inner);
            let known = inner.renewing.take();
            let known = known.and_then(|id| inner.phones.iter().position(|(p, _)| p.id == id));
            let (phone, device) = match known.map(|at| &inner.phones[at].0) {
                None => (phone, device),
                Some(old) => {
                    let rights = Rights {
                        without_asking: old.rights.without_asking && phone.rights.send_files,
                        ..phone.rights
                    };
                    let (id, name) = (old.id.clone(), old.name.clone());
                    let device = Device { id, name, ..device };
                    let renewed = Phone {
                        id: device.id.clone(),
                        name: device.name.clone(),
                        rights,
                        ..phone
                    };
                    (renewed, device)
                }
            };
            lock(&exchange.store)
                .save_phone(&phone, token.as_bytes())
                .map_err(|error| failed("the list of phones", &error))?;
            exchange.present.send_modify(|present| {
                present.insert(phone.id.clone());
            });
            match known {
                Some(at) => inner.phones[at] = (phone, token),
                None => inner.phones.push((phone, token)),
            }
            drop(inner);
            exchange.publish();
            Ok(device)
        })
        .await
    }

    async fn note_in(
        &self,
        device: &Device,
        kind: OutKind,
        text: String,
    ) -> Result<(), BackendError> {
        let (exchange, id) = (self.0.clone(), device.id.clone());
        blocking(move || {
            // Its access may have ended while the text was on its way.
            exchange.may_note(&id).map_err(|_| BackendError::NotFound)?;
            let kind = match kind {
                OutKind::Text => NoteKind::Text,
                OutKind::Task => NoteKind::Task,
                OutKind::Link => NoteKind::Link,
            };
            exchange.notes.add(&id, true, kind, &text).map_err(|error| {
                if error.code == ErrorCode::BadRequest {
                    BackendError::Refused("Too many notes wait at the computer.")
                } else {
                    BackendError::Failed
                }
            })
        })
        .await
    }

    async fn notes_out(&self, device: &Device) -> Result<Vec<OutNote>, BackendError> {
        let waiting = self.0.notes.waiting(&device.id).into_iter();
        let waiting = waiting.map(|note| OutNote {
            id: note.id,
            kind: match note.kind {
                NoteKind::Text => OutKind::Text,
                NoteKind::Task => OutKind::Task,
                NoteKind::Link => OutKind::Link,
            },
            text: note.text,
        });
        Ok(waiting.collect())
    }

    async fn note_taken(&self, device: &Device, note: &str) -> Result<(), BackendError> {
        let (exchange, device, note) = (self.0.clone(), device.id.clone(), note.to_owned());
        blocking(move || {
            let done = exchange.notes.finish(&note, Some(&device));
            done.map_err(|error| match error.code {
                ErrorCode::BadRequest => BackendError::NotFound,
                _ => BackendError::Failed,
            })
        })
        .await
    }

    async fn control(&self, device: &Device, action: Action) -> Result<String, BackendError> {
        let exchange = &self.0;
        let controls = &exchange.controls;
        let may = || exchange.may_control(&device.id);
        let work = async {
            controls.check_unlocked().await?;
            // Both take a moment, and it may have been taken away meanwhile.
            if !may() {
                return Err(BackendError::Refused("This was not allowed any more."));
            }
            if action != Action::Screenshot {
                return controls.act(action, &may).await.map(str::to_owned);
            }
            if exchange.may_get_files(&device.id).is_err() {
                return Err(BackendError::Refused(
                    "Let this phone fetch files first. That is how it gets the picture.",
                ));
            }
            let picture = controls.screenshot(&device.id).await?;
            let (own, id) = (exchange.clone(), device.id.clone());
            blocking(move || {
                if !own.may_control(&id) {
                    let _ = std::fs::remove_file(&picture);
                    return Err(BackendError::Refused("This was not allowed any more."));
                }
                let sent = own.send_picture(&id, &picture);
                sent.map_err(|error| failed("the picture of the screen", &error.message))
            })
            .await?;
            Ok("The picture is ready. Run Get Files from Linux.".to_owned())
        };
        let done = work.await;
        controls.note(&device.id, action, &done);
        done
    }

    async fn resources(&self, _: &Device) -> Result<Vec<String>, BackendError> {
        blocking(|| {
            let home = std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from);
            let power = Path::new("/sys/class/power_supply");
            Ok(summary(Path::new("/proc"), power, &home))
        })
        .await
    }

    async fn clipboard_in(&self, device: &Device, clip: Clip) -> Result<(), BackendError> {
        let (exchange, device) = (self.0.clone(), device.clone());
        blocking(move || {
            let body = match clip {
                Clip::Text(text) => ClipBody::Text(text),
                Clip::Url(link) => ClipBody::Link(link),
                Clip::Image { format, data } => picture(format, &data)?,
            };
            // Its access may have ended while the contents were on their way.
            let is_allowed = lock(&exchange.inner)
                .phones
                .iter()
                .any(|(p, _)| p.id == device.id && p.rights.send_clipboard);
            if !is_allowed {
                return Err(BackendError::NotFound);
            }
            exchange
                .pasteboard
                .receive(body, &device.name)
                .map_err(BackendError::Refused)
        })
        .await
    }

    async fn clipboard_out(&self, _: &Device) -> Result<Option<Clip>, BackendError> {
        let exchange = self.0.clone();
        blocking(move || {
            if exchange.pasteboard.is_private() {
                return Err(BackendError::Refused("Private mode is on at the computer."));
            }
            let entry = {
                let mut inner = lock(&exchange.inner);
                let time = now();
                let shared = inner.shared.as_mut().filter(|shared| shared.until > time);
                let Some(shared) = shared else {
                    return Err(BackendError::Refused(
                        "Nothing is shared. Share the clipboard in Orchard on the computer first.",
                    ));
                };
                if shared.entry.is_some() {
                    shared.until = shared.until.min(time + AGAIN);
                }
                shared.entry.clone()
            };
            exchange.publish();
            let body = match entry {
                Some(entry) => Some(entry),
                None => exchange
                    .pasteboard
                    .current()
                    .map_err(BackendError::Refused)?,
            };
            body.map(to_phone).transpose()
        })
        .await
    }

    async fn offer(
        &self,
        device: &Device,
        files: Vec<OfferFile>,
    ) -> Result<(String, OfferState), BackendError> {
        let (exchange, phone) = (self.0.clone(), device.id.clone());
        blocking(move || {
            let is_trusted = {
                let inner = lock(&exchange.inner);
                let own = |r: &&Record| r.summary.phone == phone && r.summary.incoming;
                let open: Vec<_> = inner
                    .records
                    .iter()
                    .filter(own)
                    .filter(|r| r.is_open())
                    .collect();
                if open.len() >= MAX_OPEN {
                    return Err(BackendError::Refused(
                        "Too many deliveries are unfinished. Cancel some at the computer.",
                    ));
                }
                let waits = |r: &&&Record| r.summary.state == ExchangeState::Waiting;
                if open.iter().filter(waits).count() >= MAX_OFFERS {
                    return Err(BackendError::Refused(
                        "Other files wait for an answer at the computer.",
                    ));
                }
                let phone = inner.phones.iter().find(|(p, _)| p.id == phone);
                phone.is_some_and(|(p, _)| p.rights.without_asking)
            };
            let bytes: u64 = files.iter().filter_map(|f| f.size).sum();
            let folder = exchange.target()?;
            has_room(&folder, bytes)?;
            let files = files
                .into_iter()
                .map(|file| File {
                    name: file.name,
                    size: file.size.unwrap_or(0),
                    done: false,
                    refused: false,
                    source: None,
                })
                .collect();
            let added = now();
            let mut record = record(&phone, true, files, added, added + PATIENCE);
            let state = if is_trusted {
                record.summary.state = ExchangeState::Accepted;
                record.summary.until = added + LIFETIME;
                OfferState::Accepted
            } else {
                OfferState::Waiting
            };
            let id = record.summary.id.clone();
            exchange
                .add(record)
                .map_err(|error| failed("the list of files", &error.message))?;
            exchange.publish();
            Ok((id, state))
        })
        .await
    }

    async fn offer_state(&self, device: &Device, offer: &str) -> Result<OfferState, BackendError> {
        Ok(match self.0.incoming(device, offer)?.summary.state {
            ExchangeState::Waiting => OfferState::Waiting,
            ExchangeState::Accepted | ExchangeState::Done => OfferState::Accepted,
            ExchangeState::Declined | ExchangeState::Expired => OfferState::Declined,
        })
    }

    async fn upload(
        &self,
        device: &Device,
        offer: &str,
        index: usize,
        size: Option<u64>,
    ) -> Result<Upload, BackendError> {
        let record = self.0.incoming(device, offer)?;
        let file = record.files.get(index).ok_or(BackendError::NotFound)?;
        if file.done {
            return Ok(Upload::Finished);
        }
        match record.summary.state {
            ExchangeState::Accepted if record.summary.until > now() => {}
            ExchangeState::Waiting => {
                return Err(BackendError::Refused(
                    "The computer has not accepted these files yet.",
                ));
            }
            _ => {
                return Err(BackendError::Refused(
                    "The computer does not accept these files.",
                ));
            }
        }
        let key = (offer.to_owned(), index);
        if !lock(&self.0.inner).busy.insert(key.clone()) {
            return Err(BackendError::Refused("This file is on its way already."));
        }
        let place = Place {
            exchange: self.0.clone(),
            key,
        };
        // What the offer said counts, if it said anything.
        let size = Some(file.size).filter(|size| *size > 0).or(size);
        let exchange = self.0.clone();
        let part = blocking(move || {
            let folder = exchange.target()?;
            has_room(&folder, size.unwrap_or(0))?;
            tempfile::Builder::new()
                .prefix(PART)
                .tempfile_in(&folder)
                .map_err(|error| failed("the folder for received files", &error))
        })
        .await?;
        let (part, path) = part.into_parts();
        Ok(Upload::Receive {
            size,
            sink: Box::new(Receiver {
                place,
                received: 0,
                look: LOOK,
                name: file.name.clone(),
                file: tokio::fs::File::from_std(part),
                path,
            }),
        })
    }

    async fn outbox(&self, device: &Device) -> Result<Vec<OutboxItem>, BackendError> {
        let time = now();
        let records: Vec<Record> = {
            let inner = lock(&self.0.inner);
            let sent = inner.records.iter().filter(|r| {
                let summary = &r.summary;
                !summary.incoming
                    && summary.phone == device.id
                    && r.is_open()
                    && summary.until > time
            });
            sent.cloned().collect()
        };
        blocking(move || {
            let mut items = Vec::new();
            for record in records {
                for (index, file) in record.files.into_iter().enumerate() {
                    // A shortcut ends at the first file that fails, so the others come without it.
                    if file.done || file.refused || !file.is_unchanged() {
                        continue;
                    }
                    items.push(OutboxItem {
                        id: format!("{}_{index}", record.summary.id),
                        content_type: content_type(&file.name).into(),
                        name: file.name,
                        size: file.size,
                    });
                }
            }
            Ok(items)
        })
        .await
    }

    async fn download(&self, device: &Device, item: &str) -> Result<Download, BackendError> {
        let (id, index, file) = self.0.outgoing(device, item)?;
        let source = file.source.filter(|_| !file.refused);
        let source = source.ok_or(BackendError::NotFound)?;
        let size = file.size;
        let open = blocking(move || {
            let gone = BackendError::Refused("This file is not at its place any more.");
            let Ok(open) = std::fs::File::open(&source.path) else {
                return Err(gone);
            };
            match open.metadata() {
                Ok(found)
                    if found.is_file()
                        && found.len() == size
                        && modified(&found) == source.modified =>
                {
                    Ok(open)
                }
                _ => Err(BackendError::Refused(
                    "This file changed after it was sent. Send it again at the computer.",
                )),
            }
        })
        .await?;
        self.0.recount(&id);
        if size == 0 {
            // Nobody reads the body of an empty answer.
            self.0.mark_fetched(&id, index);
        }
        Ok(Download {
            content_type: content_type(&file.name).into(),
            name: file.name,
            size,
            body: Box::new(Counted {
                exchange: self.0.clone(),
                file: tokio::fs::File::from_std(open),
                id,
                index,
                left: size,
            }),
        })
    }

    async fn saved(&self, device: &Device, item: &str) -> Result<(), BackendError> {
        let (id, index, file) = self.0.outgoing(device, item)?;
        // An answer can get lost, so saying it twice is no error.
        if file.done {
            return Ok(());
        }
        if !file.source.as_ref().is_some_and(|source| source.fetched) {
            return Err(BackendError::Refused("This file was not fetched yet."));
        }
        finish(self.0.clone(), id, index, Some(file.size)).await
    }

    async fn decline(&self, device: &Device, item: &str) -> Result<(), BackendError> {
        let (id, index, file) = self.0.outgoing(device, item)?;
        if file.done || file.refused {
            return Ok(());
        }
        finish(self.0.clone(), id, index, None).await
    }
}

/// Settles one file, with its size if it arrived. The exchange ends with its last file.
async fn finish(
    exchange: Arc<Exchange>,
    id: String,
    index: usize,
    arrived: Option<u64>,
) -> Result<(), BackendError> {
    blocking(move || {
        let settled = exchange.change(&id, |record| {
            if let Some(size) = arrived {
                record.files[index].done = true;
                record.files[index].size = size;
            } else {
                // Not wanted, so it is not offered again.
                record.files[index].refused = true;
            }
            record.count();
            if record.files.iter().all(|f| f.done || f.refused) {
                let any = record.files.iter().any(|f| f.done);
                record.summary.state = if any {
                    ExchangeState::Done
                } else {
                    ExchangeState::Declined
                };
            }
            Ok(())
        });
        exchange.drop_packed();
        settled.map_err(|error| failed("the list of files", &error.message))
    })
    .await
}

/// Takes the question off the screen when nobody waits for the answer any more.
struct Question<'a>(&'a Exchange, u32);

impl Drop for Question<'_> {
    fn drop(&mut self) {
        lock(&self.0.inner)
            .asking
            .take_if(|(asking, _)| asking.request == self.1);
        self.0.publish();
    }
}

/// Keeps others from writing the same file at the same time.
struct Place {
    exchange: Arc<Exchange>,
    key: (String, usize),
}

impl Drop for Place {
    fn drop(&mut self) {
        lock(&self.exchange.inner).busy.remove(&self.key);
        self.exchange.recount(&self.key.0);
    }
}

struct Receiver {
    place: Place,
    received: u64,
    /// Free space is looked at when this much has arrived.
    look: u64,
    name: String,
    file: tokio::fs::File,
    /// Removes the file unless it gets its name.
    path: tempfile::TempPath,
}

#[async_trait]
impl Sink for Receiver {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BackendError> {
        self.file
            .write_all(&chunk)
            .await
            .map_err(|error| not_written(&error))?;
        let (id, bytes) = (&self.place.key.0, chunk.len() as u64);
        self.received += bytes;
        if !self.place.exchange.progress(id, bytes) {
            return Err(CANCELLED);
        }
        if self.received >= self.look {
            self.look = self.received + LOOK;
            let folder = self.path.parent().map(Path::to_path_buf);
            blocking(move || has_room(&folder.unwrap_or_default(), 0)).await?;
        }
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<(), BackendError> {
        self.file
            .flush()
            .await
            .map_err(|error| not_written(&error))?;
        self.file
            .sync_all()
            .await
            .map_err(|error| not_written(&error))?;
        let Self {
            place,
            received,
            name,
            path,
            ..
        } = *self;
        let (id, index) = place.key.clone();
        let (exchange, listed) = (place.exchange.clone(), id.clone());
        blocking(move || {
            if !exchange.is_listed(&listed) {
                return Err(CANCELLED);
            }
            give_name(path, &name)
        })
        .await?;
        finish(place.exchange.clone(), id, index, Some(received)).await
    }
}

fn not_written(error: &io::Error) -> BackendError {
    if error.kind() == io::ErrorKind::StorageFull {
        return BackendError::Refused("The drive of the computer is full.");
    }
    failed("a received file", error)
}

/// Never replaces a file that is there already.
fn give_name(mut path: tempfile::TempPath, name: &str) -> Result<(), BackendError> {
    let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    for number in 1..1000 {
        let target = if number == 1 {
            folder.join(name)
        } else {
            folder.join(format!("{stem} ({number}){extension}"))
        };
        match path.persist_noclobber(&target) {
            Ok(()) => {
                // Without this the name can be lost with the power.
                let synced = std::fs::File::open(&folder).and_then(|f| f.sync_all());
                return synced.map_err(|error| not_written(&error));
            }
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => path = error.path,
            Err(error) => return Err(not_written(&error.error)),
        }
    }
    Err(BackendError::Refused(
        "The folder has too many files of this name.",
    ))
}

/// Notices when a phone has fetched a whole file.
struct Counted {
    exchange: Arc<Exchange>,
    file: tokio::fs::File,
    id: String,
    index: usize,
    left: u64,
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let read = Pin::new(&mut self.file).poll_read(context, buffer);
        let bytes = (buffer.filled().len() - before) as u64;
        if bytes > 0 {
            self.left = self.left.saturating_sub(bytes);
            if !self.exchange.progress(&self.id, bytes) {
                return Poll::Ready(Err(io::Error::other("cancelled")));
            }
        }
        if self.left == 0 && matches!(read, Poll::Ready(Ok(()))) {
            self.exchange.mark_fetched(&self.id, self.index);
        }
        read
    }
}

/// Other programs know HEIC pictures from phones rarely, so they get a common format.
fn picture(format: ImageFormat, data: &Bytes) -> Result<ClipBody, BackendError> {
    let (mime, bytes) = match format {
        ImageFormat::Png => ("image/png", data.to_vec()),
        ImageFormat::Jpeg => ("image/jpeg", data.to_vec()),
        ImageFormat::Heic => {
            let unusable = |_| BackendError::Refused("The computer cannot read this picture.");
            let file = tempfile::Builder::new().suffix(".heic").tempfile();
            let mut file = file.map_err(|error| not_written(&error))?;
            io::Write::write_all(&mut file, data).map_err(|error| not_written(&error))?;
            let bytes = orchard_core::preview::render(file.path(), 4096).map_err(unusable)?;
            ("image/jpeg", bytes)
        }
    };
    Ok(ClipBody::Image {
        mime: mime.into(),
        bytes,
    })
}

fn to_phone(body: ClipBody) -> Result<Clip, BackendError> {
    Ok(match body {
        ClipBody::Text(text) | ClipBody::Rich { text, .. } => Clip::Text(text),
        ClipBody::Link(link) => Clip::Url(link),
        ClipBody::Image { mime, bytes } => {
            let (format, bytes) = match mime.as_str() {
                "image/png" => (ImageFormat::Png, bytes),
                "image/jpeg" => (ImageFormat::Jpeg, bytes),
                _ => {
                    let small = orchard_core::preview::small(&bytes, 4096).map_err(|_| {
                        BackendError::Refused("The copied picture has an unusual format.")
                    })?;
                    (ImageFormat::Jpeg, small)
                }
            };
            Clip::Image {
                format,
                data: bytes.into(),
            }
        }
        // Paths mean nothing on a phone, and would tell what is on this computer.
        ClipBody::Files(_) => {
            return Err(BackendError::Refused(
                "Files are on the clipboard. Send them with Orchard on the computer.",
            ));
        }
    })
}

/// Helps the phone to choose an app. A wrong guess does no harm.
fn content_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "webp" => "image/webp",
        "mov" => "video/quicktime",
        "mp4" | "m4v" => "video/mp4",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" | "md" | "log" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "epub" => "application/epub+zip",
        _ => "application/octet-stream",
    }
}
