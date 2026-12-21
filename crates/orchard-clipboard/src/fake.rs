//! An in-memory clipboard behind the same trait, for tests that have no display.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::content::{self, Selection};
use crate::{
    Callback, Change, Clipboard, ClipboardError, Content, Event, MARKER, Offers, Ownership,
    Snapshot, Watch, sys,
};

type Shared = Arc<Mutex<Callback>>;

struct Entry {
    offers: Offers,
    token: Option<String>,
    held: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    current: Option<Entry>,
    watchers: Vec<(u64, Shared)>,
    next_id: u64,
}

/// Clones share one clipboard, like programs on one desktop.
#[derive(Clone, Default)]
pub struct Fake(Arc<Mutex<State>>);

impl Fake {
    pub fn new() -> Self {
        Self::default()
    }

    /// Another program copies. `Ownership` held by this process is lost.
    pub fn copy_external(&self, content: &Content, sensitive: bool) -> Result<(), ClipboardError> {
        let mut offers = content::offers(content, sensitive, "")?;
        offers.retain(|(mime, _)| mime != MARKER);
        self.replace(Some(Entry {
            offers,
            token: None,
            held: Arc::default(),
        }));
        Ok(())
    }

    /// Another program empties the clipboard.
    pub fn clear(&self) {
        self.replace(None);
    }

    /// The display goes away: watchers are told once and then forgotten.
    pub fn disconnect(&self) {
        let watchers = std::mem::take(&mut lock(&self.0).watchers);
        for (_, callback) in watchers {
            call(
                &callback,
                Event::Disconnected("the fake display ended".into()),
            );
        }
    }

    fn replace(&self, entry: Option<Entry>) {
        let (change, watchers) = {
            let mut state = lock(&self.0);
            if let Some(old) = state.current.take() {
                old.held.store(false, Ordering::Release);
            }
            let change = Change {
                types: entry
                    .iter()
                    .flat_map(|entry| entry.offers.iter().map(|(mime, _)| mime.clone()))
                    .collect(),
                origin: entry.as_ref().and_then(|entry| entry.token.clone()),
            };
            state.current = entry;
            let watchers: Vec<_> = state.watchers.iter().map(|(_, cb)| cb.clone()).collect();
            (change, watchers)
        };
        // Outside the lock, so a callback may use the clipboard.
        for callback in watchers {
            call(&callback, Event::Changed(change.clone()));
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn call(callback: &Shared, event: Event) {
    let callback = callback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (*callback)(event);
}

struct Offered(Offers);

impl Selection for Offered {
    fn types(&self) -> Vec<String> {
        self.0.iter().map(|(mime, _)| mime.clone()).collect()
    }

    fn fetch(&mut self, mime: &str, limit: usize) -> Result<Vec<u8>, ClipboardError> {
        match self.0.iter().find(|(offered, _)| offered == mime) {
            Some((_, data)) if data.len() <= limit => Ok(data.to_vec()),
            Some(_) => Err(ClipboardError::TooLarge { limit }),
            None => Err(ClipboardError::Failed("type not offered".into())),
        }
    }
}

/// Empties the clipboard again if nobody else has copied since.
struct Release(Fake, Arc<AtomicBool>);

impl Drop for Release {
    fn drop(&mut self) {
        if self.1.load(Ordering::Acquire) {
            self.0.replace(None);
        }
    }
}

struct Unwatch(Fake, u64);

impl Drop for Unwatch {
    fn drop(&mut self) {
        lock(&self.0.0).watchers.retain(|(id, _)| *id != self.1);
    }
}

impl Clipboard for Fake {
    fn read(&self, limit: usize) -> Result<Option<Snapshot>, ClipboardError> {
        let offers = lock(&self.0)
            .current
            .as_ref()
            .map(|entry| entry.offers.clone());
        match offers {
            Some(offers) => content::snapshot(&mut Offered(offers), limit),
            None => Ok(None),
        }
    }

    fn write(&self, content: &Content, sensitive: bool) -> Result<Ownership, ClipboardError> {
        let token = sys::new_token()?;
        let held = Arc::new(AtomicBool::new(true));
        self.replace(Some(Entry {
            offers: content::offers(content, sensitive, &token)?,
            token: Some(token.clone()),
            held: held.clone(),
        }));
        Ok(Ownership::new(
            token,
            held.clone(),
            Release(self.clone(), held),
        ))
    }

    fn watch(&self, on_event: Callback) -> Result<Watch, ClipboardError> {
        let mut state = lock(&self.0);
        state.next_id += 1;
        let id = state.next_id;
        state.watchers.push((id, Arc::new(Mutex::new(on_event))));
        Ok(Watch::new(Unwatch(self.clone(), id)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn text(text: &str) -> Content {
        Content::Text(text.into())
    }

    fn watched(fake: &Fake) -> (Watch, mpsc::Receiver<Event>) {
        let (sender, events) = mpsc::channel();
        let watch = fake
            .watch(Box::new(move |event| drop(sender.send(event))))
            .unwrap();
        (watch, events)
    }

    #[test]
    fn writes_read_back_with_sensitivity() {
        let fake = Fake::new();
        assert_eq!(fake.read(10).unwrap(), None);
        let _own = fake.write(&text("pässword"), true).unwrap();
        let snapshot = fake.read(100).unwrap().unwrap();
        assert_eq!(snapshot.content, text("pässword"));
        assert!(snapshot.sensitive);
        assert!(snapshot.types.contains(&MARKER.to_owned()));
        assert!(matches!(
            fake.read(3),
            Err(ClipboardError::TooLarge { limit: 3 })
        ));
    }

    #[test]
    fn ownership_is_lost_to_another_program_and_released_on_drop() {
        let fake = Fake::new();
        let own = fake.write(&text("mine"), false).unwrap();
        assert!(own.is_held());
        fake.copy_external(&text("theirs"), false).unwrap();
        assert!(!own.is_held());
        drop(own);
        assert_eq!(fake.read(100).unwrap().unwrap().content, text("theirs"));

        let own = fake.write(&text("mine"), false).unwrap();
        drop(own);
        assert_eq!(fake.read(100).unwrap(), None);
    }

    #[test]
    fn watchers_see_origin_only_for_own_writes() {
        let fake = Fake::new();
        let (watch, events) = watched(&fake);
        let own = fake.write(&text("a"), false).unwrap();
        fake.copy_external(&text("b"), false).unwrap();
        let Event::Changed(first) = events.try_recv().unwrap() else {
            panic!()
        };
        let Event::Changed(second) = events.try_recv().unwrap() else {
            panic!()
        };
        assert!(first.is_own() && first.origin.as_deref() == Some(own.token()));
        assert!(!second.is_own() && second.origin.is_none());
        assert!(second.types.contains(&"text/plain".to_owned()));
        drop(watch);
        fake.clear();
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn disconnect_is_reported() {
        let fake = Fake::new();
        let (_watch, events) = watched(&fake);
        fake.disconnect();
        assert!(matches!(events.try_recv().unwrap(), Event::Disconnected(_)));
        fake.clear();
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn a_callback_may_use_the_clipboard() {
        let fake = Fake::new();
        let inner = fake.clone();
        let _watch = fake.watch(Box::new(move |_| drop(inner.read(10)))).unwrap();
        fake.copy_external(&text("x"), false).unwrap();
    }
}
