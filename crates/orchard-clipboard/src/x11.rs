//! X11 selections (ICCCM) and XFIXES. Large values move in INCR chunks both ways.

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError};
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::xfixes::{self, ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SelectionNotifyEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

use crate::content::{self, Selection};
use crate::sys::{self, BURST, MARKER_WAIT, Worker};
use crate::{Callback, Change, ClipboardError, Event, MARKER, MAX_TYPES, Offers, Snapshot, failed};

/// Larger values are sent in pieces. Safely below the smallest request the server accepts.
const CHUNK: usize = 64 * 1024;
/// A requestor that stops collecting pieces is dropped after this.
const STALLED: Duration = Duration::from_secs(30);
/// Names in a TARGETS answer that describe the protocol, not the content.
const META: [&str; 5] = ["TARGETS", "TIMESTAMP", "MULTIPLE", "SAVE_TARGETS", "DELETE"];

impl From<ConnectionError> for ClipboardError {
    fn from(error: ConnectionError) -> Self {
        Self::Disconnected(error.to_string())
    }
}

impl From<ReplyError> for ClipboardError {
    fn from(error: ReplyError) -> Self {
        match error {
            ReplyError::ConnectionError(error) => error.into(),
            error => failed(error),
        }
    }
}

impl From<ReplyOrIdError> for ClipboardError {
    fn from(error: ReplyOrIdError) -> Self {
        match error {
            ReplyOrIdError::ConnectionError(error) => error.into(),
            error => failed(error),
        }
    }
}

impl From<ConnectError> for ClipboardError {
    fn from(error: ConnectError) -> Self {
        failed(error)
    }
}

/// How long past its own deadline a read may take before it is given up on: the
/// calls that cannot be given a deadline end then.
const GRACE: Duration = Duration::from_millis(250);

fn intern(conn: &RustConnection, name: &str) -> Result<Atom, ClipboardError> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

struct Conn {
    conn: RustConnection,
    window: Window,
    clipboard: Atom,
    targets: Atom,
    incr: Atom,
    timestamp: Atom,
    /// Where answers to our own conversion requests arrive.
    property: Atom,
    /// Every wait ends here, so one slow owner cannot stretch a whole read.
    deadline: Instant,
    stop: Option<OwnedFd>,
    /// The selection changed while this connection was busy with something else.
    dirty: bool,
}

impl Conn {
    /// The handshake has no deadline of its own: call this inside `sys::bounded`.
    fn connect(deadline: Instant) -> Result<Self, ClipboardError> {
        let (conn, screen) = RustConnection::connect(None)?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| failed("the X server has no such screen"))?
            .root;
        let window = conn.generate_id()?;
        // Input-only and never mapped: only a place for answers to arrive.
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        let [clipboard, targets, incr, timestamp, property] = {
            let cookies = [
                "CLIPBOARD",
                "TARGETS",
                "INCR",
                "TIMESTAMP",
                "ORCHARD_CLIPBOARD",
            ]
            .map(|name| conn.intern_atom(false, name.as_bytes()));
            let mut atoms = [0; 5];
            for (atom, cookie) in atoms.iter_mut().zip(cookies) {
                *atom = cookie?.reply()?.atom;
            }
            atoms
        };
        Ok(Self {
            conn,
            window,
            clipboard,
            targets,
            incr,
            timestamp,
            property,
            deadline,
            stop: None,
            dirty: false,
        })
    }

    fn atom(&self, name: &str) -> Result<Atom, ClipboardError> {
        intern(&self.conn, name)
    }

    /// The next event, or `None` at the deadline. Fails when the owner stops this
    /// connection or the server goes away.
    fn next(&mut self, deadline: Option<Instant>) -> Result<Option<XEvent>, ClipboardError> {
        loop {
            if let Some(event) = self.conn.poll_for_event()? {
                if matches!(event, XEvent::XfixesSelectionNotify(_)) {
                    self.dirty = true;
                }
                return Ok(Some(event));
            }
            let mut fds = vec![PollFd::new(self.conn.stream(), PollFlags::IN)];
            fds.extend(
                self.stop
                    .as_ref()
                    .map(|stop| PollFd::new(stop, PollFlags::IN)),
            );
            if !sys::wait(&mut fds, deadline)? {
                return Ok(None);
            }
            if fds.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
                return Err(failed("the clipboard was closed"));
            }
        }
    }

    fn wait_for<T>(
        &mut self,
        mut want: impl FnMut(&XEvent) -> Option<T>,
    ) -> Result<T, ClipboardError> {
        loop {
            match self.next(Some(self.deadline))? {
                Some(event) => {
                    if let Some(found) = want(&event) {
                        return Ok(found);
                    }
                }
                None => return Err(ClipboardError::Timeout),
            }
        }
    }

    /// Asks the owner for one type; the answer is left in `self.property`.
    fn convert(&mut self, target: Atom) -> Result<bool, ClipboardError> {
        self.conn.delete_property(self.window, self.property)?;
        self.conn.convert_selection(
            self.window,
            self.clipboard,
            target,
            self.property,
            CURRENT_TIME,
        )?;
        self.conn.flush()?;
        let (window, clipboard) = (self.window, self.clipboard);
        let answered = self.wait_for(|event| match event {
            XEvent::SelectionNotify(notice)
                if notice.requestor == window
                    && notice.selection == clipboard
                    && notice.target == target =>
            {
                Some(notice.property != NONE)
            }
            _ => None,
        })?;
        Ok(answered)
    }

    fn stopped(&self) -> bool {
        self.stop.as_ref().is_some_and(sys::readable)
    }

    /// Reports owner changes of the clipboard as `dirty`.
    fn follow_owner(&self) -> Result<(), ClipboardError> {
        self.conn.xfixes_query_version(5, 0)?.reply()?;
        self.conn.xfixes_select_selection_input(
            self.window,
            self.clipboard,
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )?;
        self.conn.flush()?;
        Ok(())
    }

    /// Takes in every event the server sent so far.
    fn settle(&mut self) -> Result<(), ClipboardError> {
        self.conn.get_input_focus()?.reply()?;
        while self.next(Some(Instant::now()))?.is_some() {}
        Ok(())
    }

    fn types(&mut self) -> Result<Vec<String>, ClipboardError> {
        if self
            .conn
            .get_selection_owner(self.clipboard)?
            .reply()?
            .owner
            == NONE
            || !self.convert(self.targets)?
        {
            return Ok(Vec::new());
        }
        let reply = self
            .conn
            .get_property(
                true,
                self.window,
                self.property,
                AtomEnum::ATOM,
                0,
                u32::try_from(MAX_TYPES).unwrap_or(u32::MAX),
            )?
            .reply()?;
        let cookies = reply
            .value32()
            .into_iter()
            .flatten()
            .map(|atom| self.conn.get_atom_name(atom))
            .collect::<Result<Vec<_>, _>>()?;
        let mut types = Vec::new();
        for cookie in cookies {
            match cookie.reply() {
                Ok(name) => {
                    let name = String::from_utf8_lossy(&name.name).into_owned();
                    if !META.contains(&name.as_str()) {
                        types.push(name);
                    }
                }
                // An owner may list atoms that do not exist; only the connection matters.
                Err(ReplyError::ConnectionError(error)) => return Err(error.into()),
                Err(_) => {}
            }
        }
        Ok(types)
    }

    fn change(&mut self) -> Result<Change, ClipboardError> {
        let types = self.types()?;
        let origin = if types.iter().any(|t| t == MARKER) {
            self.fetch(MARKER, 256)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        } else {
            None
        };
        Ok(Change { types, origin })
    }

    /// The property that holds the answer, read without going past `limit`.
    fn take(&mut self, limit: usize) -> Result<(Atom, Vec<u8>), ClipboardError> {
        // One more word than the limit needs, so excess shows up as `bytes_after`.
        let words = u32::try_from(limit / 4 + 1).unwrap_or(u32::MAX);
        let reply = self
            .conn
            .get_property(true, self.window, self.property, AtomEnum::ANY, 0, words)?
            .reply()?;
        if reply.bytes_after > 0 || reply.value.len() > limit {
            self.conn.delete_property(self.window, self.property)?;
            return Err(ClipboardError::TooLarge { limit });
        }
        Ok((reply.type_, reply.value))
    }
}

impl Selection for Reading<'_> {
    fn types(&self) -> Vec<String> {
        self.types.clone()
    }

    fn fetch(&mut self, mime: &str, limit: usize) -> Result<Vec<u8>, ClipboardError> {
        self.conn.fetch(mime, limit)
    }
}

impl Conn {
    fn fetch(&mut self, mime: &str, limit: usize) -> Result<Vec<u8>, ClipboardError> {
        let target = self.atom(mime)?;
        if !self.convert(target)? {
            return Err(failed("the owner does not offer that type"));
        }
        let (kind, mut data) = self.take(limit)?;
        if kind != self.incr {
            return Ok(data);
        }
        // What was read is only the announced size.
        data.clear();
        // The owner now sends pieces; each new value is one piece, and an empty one ends it.
        loop {
            let (window, property) = (self.window, self.property);
            self.wait_for(|event| match event {
                XEvent::PropertyNotify(notice)
                    if notice.window == window
                        && notice.atom == property
                        && notice.state == Property::NEW_VALUE =>
                {
                    Some(())
                }
                _ => None,
            })?;
            let (_, piece) = self.take(limit - data.len())?;
            if piece.is_empty() {
                return Ok(data);
            }
            data.extend(piece);
        }
    }
}

struct Reading<'a> {
    conn: &'a mut Conn,
    types: Vec<String>,
}

pub(crate) fn probe(timeout: Duration) -> Result<(), ClipboardError> {
    sys::bounded(timeout, |_| {
        let (conn, _) = RustConnection::connect(None)?;
        if conn
            .extension_information(xfixes::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Err(failed("the X server has no XFIXES extension"));
        }
        Ok(())
    })
}

pub(crate) fn read(limit: usize, timeout: Duration) -> Result<Option<Snapshot>, ClipboardError> {
    let deadline = Instant::now() + timeout;
    sys::bounded(timeout + GRACE, move |_| read_within(limit, deadline))
}

/// Types, hint and content must come from one owner, so the read is repeated when the
/// selection changed meanwhile.
fn read_within(limit: usize, deadline: Instant) -> Result<Option<Snapshot>, ClipboardError> {
    let mut conn = Conn::connect(deadline)?;
    conn.follow_owner()?;
    for _ in 0..3 {
        conn.dirty = false;
        let result = conn.types().and_then(|types| {
            content::snapshot(
                &mut Reading {
                    conn: &mut conn,
                    types,
                },
                limit,
            )
        });
        conn.settle()?;
        if !conn.dirty {
            return result;
        }
    }
    Err(ClipboardError::Timeout)
}

/// A value being sent in pieces to a program that asked for more than fits at once.
struct Transfer {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Arc<[u8]>,
    sent: usize,
    last: Instant,
}

pub(crate) fn write(
    offers: Offers,
    held: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<Worker, ClipboardError> {
    let deadline = Instant::now() + timeout;
    sys::bounded(timeout + GRACE, move |abandoned| {
        let mut conn = Conn::connect(deadline)?;
        // A real server time, so that older requests can be told apart from newer ones.
        conn.conn.change_property8(
            PropMode::APPEND,
            conn.window,
            conn.property,
            AtomEnum::STRING,
            &[],
        )?;
        conn.conn.flush()?;
        let window = conn.window;
        let time = conn.wait_for(|event| match event {
            XEvent::PropertyNotify(notice) if notice.window == window => Some(notice.time),
            _ => None,
        })?;
        let mut served = Vec::new();
        for (mime, data) in offers {
            served.push((conn.atom(&mime)?, data));
        }
        // Too late is not a write: the caller was told it failed.
        if abandoned.load(Ordering::Acquire) {
            return Err(ClipboardError::Timeout);
        }
        conn.conn
            .set_selection_owner(window, conn.clipboard, time)?;
        if conn
            .conn
            .get_selection_owner(conn.clipboard)?
            .reply()?
            .owner
            != window
        {
            return Err(failed("another program took the clipboard first"));
        }
        Worker::spawn(move |stop| {
            conn.stop = Some(stop);
            let _ = serve(&mut conn, &served, time, &held);
            // Withdraws the clipboard if it is still ours; closing the connection would too.
            if held.swap(false, Ordering::AcqRel) {
                let _ = conn.conn.set_selection_owner(NONE, conn.clipboard, time);
                let _ = conn.conn.flush();
            }
        })
    })
}

fn serve(
    conn: &mut Conn,
    served: &[(Atom, Arc<[u8]>)],
    time: u32,
    held: &AtomicBool,
) -> Result<(), ClipboardError> {
    let mut transfers: Vec<Transfer> = Vec::new();
    loop {
        let deadline = (!transfers.is_empty()).then(|| Instant::now() + Duration::from_secs(1));
        transfers.retain(|transfer| transfer.last.elapsed() < STALLED);
        match conn.next(deadline)? {
            Some(XEvent::SelectionRequest(request)) => {
                let property = answer(conn, &request, served, time, &mut transfers)?;
                let notice = SelectionNotifyEvent {
                    response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property,
                };
                conn.conn
                    .send_event(false, request.requestor, EventMask::NO_EVENT, notice)?;
                conn.conn.flush()?;
            }
            Some(XEvent::SelectionClear(clear)) if clear.selection == conn.clipboard => {
                held.store(false, Ordering::Release);
                return Ok(());
            }
            Some(XEvent::PropertyNotify(notice)) if notice.state == Property::DELETE => {
                if let Some(at) = transfers.iter().position(|transfer| {
                    transfer.requestor == notice.window && transfer.property == notice.atom
                }) && send_piece(conn, &mut transfers[at])?
                {
                    transfers.remove(at);
                }
            }
            _ => {}
        }
    }
}

/// Sends the next piece; true once the closing empty piece went out.
fn send_piece(conn: &Conn, transfer: &mut Transfer) -> Result<bool, ClipboardError> {
    let finished = transfer.sent == transfer.data.len();
    let end = (transfer.sent + CHUNK).min(transfer.data.len());
    conn.conn.change_property8(
        PropMode::REPLACE,
        transfer.requestor,
        transfer.property,
        transfer.target,
        &transfer.data[transfer.sent..end],
    )?;
    conn.conn.flush()?;
    transfer.sent = end;
    transfer.last = Instant::now();
    Ok(finished)
}

/// Stores the answer where the requestor asked. Gives `NONE` for what is refused.
fn answer(
    conn: &Conn,
    request: &x11rb::protocol::xproto::SelectionRequestEvent,
    served: &[(Atom, Arc<[u8]>)],
    time: u32,
    transfers: &mut Vec<Transfer>,
) -> Result<Atom, ClipboardError> {
    // Old clients leave the property out and expect the target's name.
    let property = if request.property == NONE {
        request.target
    } else {
        request.property
    };
    let stale = request.time != CURRENT_TIME && request.time < time;
    if request.selection != conn.clipboard || stale {
        return Ok(NONE);
    }
    let (requestor, target) = (request.requestor, request.target);
    if target == conn.targets {
        let mut list = vec![conn.targets, conn.timestamp];
        list.extend(served.iter().map(|(atom, _)| *atom));
        conn.conn.change_property32(
            PropMode::REPLACE,
            requestor,
            property,
            AtomEnum::ATOM,
            &list,
        )?;
    } else if target == conn.timestamp {
        conn.conn.change_property32(
            PropMode::REPLACE,
            requestor,
            property,
            AtomEnum::INTEGER,
            &[time],
        )?;
    } else if let Some((_, data)) = served.iter().find(|(atom, _)| *atom == target) {
        if data.len() <= CHUNK {
            conn.conn
                .change_property8(PropMode::REPLACE, requestor, property, target, data)?;
        } else {
            // Watch the requestor delete the property, which is its call for the next piece.
            conn.conn.change_window_attributes(
                requestor,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )?;
            let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
            conn.conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                conn.incr,
                &[size],
            )?;
            transfers.push(Transfer {
                requestor,
                property,
                target,
                data: data.clone(),
                sent: 0,
                last: Instant::now(),
            });
        }
    } else {
        return Ok(NONE);
    }
    Ok(property)
}

pub(crate) fn watch(on_event: Callback, timeout: Duration) -> Result<Worker, ClipboardError> {
    let deadline = Instant::now() + timeout;
    sys::bounded(timeout + GRACE, move |_| {
        let conn = Conn::connect(deadline)?;
        conn.follow_owner()?;
        Worker::spawn(move |stop| {
            let mut conn = conn;
            conn.stop = Some(stop);
            follow(conn, &on_event);
        })
    })
}

fn follow(mut conn: Conn, on_event: &Callback) {
    let mut due: Option<Instant> = None;
    // Nothing is reported once the watch is being dropped.
    let report = |conn: &Conn, event| {
        if !conn.stopped() {
            on_event(event);
        }
    };
    loop {
        if conn.dirty && due.is_none() {
            due = Some(Instant::now() + BURST);
        }
        if due.is_some_and(|due| Instant::now() >= due) {
            due = None;
            conn.dirty = false;
            conn.deadline = Instant::now() + MARKER_WAIT;
            let change = match conn.change() {
                Ok(change) => change,
                Err(_) if conn.stopped() => return,
                Err(ClipboardError::Disconnected(why)) => {
                    return report(&conn, Event::Disconnected(why));
                }
                // What went wrong with one owner says nothing about the next one.
                Err(_) => Change {
                    types: Vec::new(),
                    origin: None,
                },
            };
            report(&conn, Event::Changed(change));
            continue;
        }
        match conn.next(due) {
            Ok(_) => {}
            Err(_) if conn.stopped() => return,
            Err(error) => return report(&conn, Event::Disconnected(error.to_string())),
        }
    }
}
