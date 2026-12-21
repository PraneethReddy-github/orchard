// Included by `wayland.rs` once per protocol. The aliases `Manager`, `Device`,
// `Offer` and `Source` and the modules `device`, `offer` and `source` come from there.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::pipe::{PipeFlags, pipe_with};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child};

use super::{Base, drive, flush, global, registry, roundtrip};
use crate::content::{self, Selection};
use crate::sys::{self, BURST, MARKER_WAIT, PASTE_IDLE, PASTE_TOTAL, PASTES, Worker};
use crate::{
    Callback, Change, ClipboardError, Event, MARKER, MAX_TYPES, Offers, Snapshot, failed,
};

/// The types an offer announces, filled in by its events.
type Mimes = Mutex<Vec<String>>;

#[derive(Default)]
struct State {
    base: Base,
    selection: Option<Offer>,
    changed: bool,
    /// The compositor ended our access.
    lost: bool,
    /// Another program copied, so our source is no longer the clipboard.
    cancelled: bool,
    /// Pending requests to paste from our source.
    sends: Vec<(String, OwnedFd)>,
}

plumbing!(State);

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: Manager);

impl Dispatch<Device, ()> for State {
    fn event(
        state: &mut Self,
        _: &Device,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut state.selection, id) {
                    old.destroy();
                }
                state.changed = true;
            }
            // Only the clipboard is wanted, not the middle-click selection.
            device::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            device::Event::Finished => state.lost = true,
            _ => {}
        }
    }

    event_created_child!(State, Device, [
        device::EVT_DATA_OFFER_OPCODE => (Offer, Mimes::default()),
    ]);
}

impl Dispatch<Offer, Mimes> for State {
    fn event(
        _: &mut Self,
        _: &Offer,
        event: offer::Event,
        mimes: &Mimes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let offer::Event::Offer { mime_type } = event {
            note_type(mimes, mime_type);
        }
    }
}

/// A source cannot make this list grow without end.
fn note_type(mimes: &Mimes, mime_type: String) {
    let mut mimes = mimes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if mimes.len() < MAX_TYPES {
        mimes.push(mime_type);
    }
}

impl Dispatch<Source, ()> for State {
    fn event(
        state: &mut Self,
        _: &Source,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            source::Event::Send { mime_type, fd } => state.sends.push((mime_type, fd)),
            source::Event::Cancelled => state.cancelled = true,
            _ => {}
        }
    }
}

struct Link {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: Manager,
    device: Device,
    /// Reads and round trips give up here.
    deadline: Instant,
    /// Becomes readable when the owner of this link is dropped.
    stop: Option<OwnedFd>,
}

impl Link {
    /// Connects and receives the current selection.
    fn connect(deadline: Instant) -> Result<Self, ClipboardError> {
        let (conn, mut queue, mut state, registry) = registry::<State>(deadline)?;
        let qh = queue.handle();
        let missing = || failed("the compositor does not offer clipboard control");
        let manager: Manager = registry.bind(
            global(&mut state, Manager::interface().name).ok_or_else(missing)?,
            1,
            &qh,
            (),
        );
        let seat: WlSeat = registry.bind(
            global(&mut state, "wl_seat").ok_or_else(missing)?,
            1,
            &qh,
            (),
        );
        let device = manager.get_data_device(&seat, &qh, ());
        roundtrip(&conn, &mut queue, &mut state, None, deadline)?;
        Ok(Self {
            conn,
            queue,
            state,
            manager,
            device,
            deadline,
            stop: None,
        })
    }

    fn stop(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.stop.as_ref().map(AsFd::as_fd)
    }

    fn stopped(&self) -> bool {
        self.stop.as_ref().is_some_and(sys::readable)
    }

    /// Handles compositor events until something arrives, `until` passes, or the
    /// owner stops this link. True means stop.
    fn pump(&mut self, until: Option<Instant>) -> Result<bool, ClipboardError> {
        let stop = self.stop.as_ref().map(AsFd::as_fd);
        drive(&self.conn, &mut self.queue, &mut self.state, stop, until)
    }

    /// Returns once every event the compositor sent so far has been handled.
    fn sync(&mut self) -> Result<(), ClipboardError> {
        let stop = self.stop.as_ref().map(AsFd::as_fd);
        roundtrip(&self.conn, &mut self.queue, &mut self.state, stop, self.deadline)
    }

    fn change(&mut self) -> Change {
        let types = self.types();
        let origin = if types.iter().any(|t| t == MARKER) {
            self.fetch(MARKER, 256)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        } else {
            None
        };
        Change { types, origin }
    }
}

impl Selection for Link {
    fn types(&self) -> Vec<String> {
        self.state
            .selection
            .as_ref()
            .and_then(|offer| offer.data::<Mimes>())
            .map(|mimes| {
                mimes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_default()
    }

    fn fetch(&mut self, mime: &str, limit: usize) -> Result<Vec<u8>, ClipboardError> {
        let offer = self
            .state
            .selection
            .as_ref()
            .ok_or_else(|| failed("the clipboard was emptied while reading"))?;
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).map_err(failed)?;
        offer.receive(mime.into(), writer.as_fd());
        drop(writer);
        flush(&self.conn)?;
        sys::read_limited(&reader, limit, self.deadline, self.stop())
    }
}

/// Reads the selection as one consistent value. An offer replaced meanwhile makes
/// the read come out empty or cut, so it is repeated against the new one.
pub(crate) fn read(limit: usize, timeout: Duration) -> Result<Option<Snapshot>, ClipboardError> {
    let mut link = Link::connect(Instant::now() + timeout)?;
    for _ in 0..3 {
        link.state.changed = false;
        let result = content::snapshot(&mut link, limit);
        link.sync()?;
        if !link.state.changed {
            return result;
        }
    }
    Err(ClipboardError::Timeout)
}

/// Returns once the clipboard is ours. The worker serves pastes until the compositor
/// hands the clipboard to someone else or the worker is dropped.
pub(crate) fn write(
    offers: Offers,
    held: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<Worker, ClipboardError> {
    let mut link = Link::connect(Instant::now() + timeout)?;
    let qh = link.queue.handle();
    let source = link.manager.create_data_source(&qh, ());
    for (mime, _) in &offers {
        source.offer(mime.clone());
    }
    link.device.set_selection(Some(&source));
    link.sync()?;
    Worker::spawn(move |stop| {
        link.stop = Some(stop);
        serve(link, &source, &offers);
        held.store(false, Ordering::Release);
    })
}

fn serve(mut link: Link, source: &Source, offers: &Offers) {
    let pasting = Arc::new(AtomicUsize::new(0));
    loop {
        for (mime, fd) in std::mem::take(&mut link.state.sends) {
            let Some((_, data)) = offers.iter().find(|(offered, _)| *offered == mime) else {
                continue;
            };
            // A slow reader gets its own thread, so it never delays the next paste.
            // Past the limit the descriptor is just closed.
            if pasting.fetch_add(1, Ordering::AcqRel) >= PASTES {
                pasting.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let (data, count) = (data.clone(), pasting.clone());
            let started = std::thread::Builder::new()
                .name("orchard-clipboard-paste".into())
                .spawn(move || {
                    sys::write_all(fd, &data, PASTE_IDLE, PASTE_TOTAL);
                    count.fetch_sub(1, Ordering::AcqRel);
                });
            if started.is_err() {
                pasting.fetch_sub(1, Ordering::AcqRel);
            }
        }
        if link.state.cancelled || link.state.lost || !matches!(link.pump(None), Ok(false)) {
            break;
        }
    }
    // Withdraws the clipboard if it is still ours.
    source.destroy();
    let _ = flush(&link.conn);
}

pub(crate) fn watch(on_event: Callback, timeout: Duration) -> Result<Worker, ClipboardError> {
    let mut link = Link::connect(Instant::now() + timeout)?;
    // What is on the clipboard now is not a change.
    link.state.changed = false;
    Worker::spawn(move |stop| {
        link.stop = Some(stop);
        follow(link, &on_event);
    })
}

fn follow(mut link: Link, on_event: &Callback) {
    let mut due: Option<Instant> = None;
    // Nothing is reported once the watch is being dropped.
    let report = |link: &Link, event| {
        if !link.stopped() {
            on_event(event);
        }
    };
    loop {
        match link.pump(due) {
            Ok(false) => {}
            Ok(true) => return,
            Err(error) => return report(&link, Event::Disconnected(error.to_string())),
        }
        if link.state.lost {
            return report(
                &link,
                Event::Disconnected("the compositor ended clipboard access".into()),
            );
        }
        if std::mem::take(&mut link.state.changed) && due.is_none() {
            due = Some(Instant::now() + BURST);
        }
        if due.is_some_and(|due| Instant::now() >= due) {
            due = None;
            link.deadline = Instant::now() + MARKER_WAIT;
            let change = link.change();
            report(&link, Event::Changed(change));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offer_lists_at_most_max_types() {
        let mimes = Mimes::default();
        for n in 0..MAX_TYPES + 500 {
            note_type(&mimes, format!("x/{n}"));
        }
        let mimes = mimes.lock().unwrap();
        assert_eq!(mimes.len(), MAX_TYPES);
        assert_eq!(mimes[0], "x/0");
    }
}
