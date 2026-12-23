//! Short texts, tasks and links from and for phones. Nothing is opened or done by itself.

use std::sync::{Arc, Mutex};

use orchard_core::protocol::{ErrorCode, Failure, Memo, NoteKind};
use orchard_core::store::{Store, StoreError};
use orchard_gateway::is_link;

use crate::hub::{Hub, lock, now, storage};

const DAY: i64 = 24 * 3_600_000;
/// Whatever is not finished stays this long, and what is finished a week.
const KEPT: i64 = 30 * DAY;
const KEPT_DONE: i64 = 7 * DAY;
const MOST_OPEN: usize = 100;
const LONGEST: usize = 16 * 1024;
const PREVIEW: usize = 300;

pub struct Notes {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    notes: Mutex<Vec<Memo>>,
}

impl Notes {
    pub fn new(hub: Arc<Hub>, store: Arc<Mutex<Store>>) -> Result<Arc<Self>, StoreError> {
        let notes = lock(&store).notes()?;
        let made = Arc::new(Self {
            hub,
            store,
            notes: Mutex::new(notes),
        });
        made.tidy();
        Ok(made)
    }

    /// Ends what is over. Called about once a minute.
    pub fn tidy(&self) {
        let time = now();
        let mut notes = lock(&self.notes);
        let store = lock(&self.store);
        notes.retain(|note| {
            let stays = match note.done {
                None => note.at + KEPT > time,
                Some(done) => done + KEPT_DONE > time,
            };
            if !stays && let Err(error) = store.remove_note(&note.id) {
                tracing::error!(%error, "an old note could not be removed");
            }
            stays
        });
        drop(store);
        self.publish(&notes);
    }

    pub fn add(
        &self,
        phone: &str,
        incoming: bool,
        kind: NoteKind,
        text: &str,
    ) -> Result<(), Failure> {
        let text = text.trim();
        if text.is_empty() || text.len() > LONGEST {
            return Err(refused("Write a text of up to 16 KB. Send more as a file."));
        }
        if kind == NoteKind::Link && !is_link(text) {
            return Err(refused(
                "Only links that begin with http:// or https:// work.",
            ));
        }
        let mut notes = lock(&self.notes);
        let open = |n: &&Memo| n.done.is_none() && n.phone == phone && n.incoming == incoming;
        if notes.iter().filter(open).count() >= MOST_OPEN {
            return Err(refused(
                "Too many of these wait already. Finish some first.",
            ));
        }
        let note = Memo {
            id: uuid::Uuid::new_v4().simple().to_string(),
            phone: phone.into(),
            incoming,
            kind,
            text: text.into(),
            at: now(),
            done: None,
        };
        lock(&self.store).save_note(&note).map_err(storage)?;
        notes.insert(0, note);
        self.publish(&notes);
        Ok(())
    }

    /// Only what waits for this phone.
    pub fn waiting(&self, phone: &str) -> Vec<Memo> {
        let notes = lock(&self.notes);
        let waits = |n: &&Memo| !n.incoming && n.phone == phone && n.done.is_none();
        // The oldest first, as they were written.
        notes.iter().rev().filter(waits).cloned().collect()
    }

    /// `phone` is set if a phone says it, which may only do that for what it was sent. Saying it
    /// again is no failure.
    pub fn finish(&self, id: &str, phone: Option<&str>) -> Result<(), Failure> {
        let mut notes = lock(&self.notes);
        let note = notes
            .iter_mut()
            .find(|n| n.id == id && phone.is_none_or(|p| n.phone == p && !n.incoming))
            .ok_or_else(|| refused("This is not in the list any more."))?;
        let done = Memo {
            done: note.done.or_else(|| Some(now())),
            ..note.clone()
        };
        lock(&self.store).save_note(&done).map_err(storage)?;
        *note = done;
        self.publish(&notes);
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), Failure> {
        let mut notes = lock(&self.notes);
        lock(&self.store).remove_note(id).map_err(storage)?;
        notes.retain(|note| note.id != id);
        self.publish(&notes);
        Ok(())
    }

    /// The phone was removed, and its notes with it in the database.
    pub fn forget_phone(&self, phone: &str) {
        let mut notes = lock(&self.notes);
        notes.retain(|note| note.phone != phone);
        self.publish(&notes);
    }

    /// All of it, and whether it is a link.
    pub fn text(&self, id: &str) -> Result<(String, bool), Failure> {
        let notes = lock(&self.notes);
        let note = notes.iter().find(|note| note.id == id);
        note.map(|note| (note.text.clone(), note.kind == NoteKind::Link))
            .ok_or_else(|| refused("This is not in the list any more."))
    }

    /// Long ones are cut, because every change of the state is sent whole.
    fn publish(&self, notes: &[Memo]) {
        let short = notes.iter().map(|note| Memo {
            text: match note.text.char_indices().nth(PREVIEW) {
                Some((end, _)) => format!("{}…", &note.text[..end]),
                None => note.text.clone(),
            },
            ..note.clone()
        });
        let short = short.collect();
        self.hub.change_handoff(|handoff| handoff.notes = short);
    }
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}
