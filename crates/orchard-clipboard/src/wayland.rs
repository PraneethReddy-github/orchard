//! Wayland through the data-control protocols. The two protocols are the same apart
//! from their names, so one source file is compiled against each. Every wait has a
//! deadline, so a compositor that stops answering costs one timeout, not a hang.

use std::os::fd::BorrowedFd;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_callback::WlCallback;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue};

use crate::{ClipboardError, Route, failed, sys};

/// What every connection needs to learn from the registry and to wait for a round trip.
#[derive(Default)]
pub(crate) struct Base {
    /// Name, interface and version of each global.
    globals: Vec<(u32, String, u32)>,
    synced: bool,
}

impl Base {
    fn find(&self, interface: &str) -> Option<u32> {
        self.globals
            .iter()
            .find(|(_, name, _)| name == interface)
            .map(|(id, _, _)| *id)
    }
}

/// Registry and callback handling for a state that has a `base: Base`.
macro_rules! plumbing {
    ($state:ty) => {
        impl AsMut<$crate::wayland::Base> for $state {
            fn as_mut(&mut self) -> &mut $crate::wayland::Base {
                &mut self.base
            }
        }

        impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()>
            for $state
        {
            fn event(
                state: &mut Self,
                _: &wayland_client::protocol::wl_registry::WlRegistry,
                event: wayland_client::protocol::wl_registry::Event,
                _: &(),
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
            ) {
                $crate::wayland::note_global(&mut state.base, event);
            }
        }

        impl wayland_client::Dispatch<wayland_client::protocol::wl_callback::WlCallback, ()>
            for $state
        {
            fn event(
                state: &mut Self,
                _: &wayland_client::protocol::wl_callback::WlCallback,
                _: wayland_client::protocol::wl_callback::Event,
                _: &(),
                _: &wayland_client::Connection,
                _: &wayland_client::QueueHandle<Self>,
            ) {
                state.base.synced = true;
            }
        }
    };
}

pub(crate) fn note_global(base: &mut Base, event: wl_registry::Event) {
    if let wl_registry::Event::Global {
        name,
        interface,
        version,
    } = event
    {
        base.globals.push((name, interface, version));
    }
}

pub(crate) fn lost(error: impl std::fmt::Display) -> ClipboardError {
    ClipboardError::Disconnected(error.to_string())
}

/// A full socket buffer only delays the flush, it is not an error.
pub(crate) fn flush(conn: &Connection) -> Result<(), ClipboardError> {
    match conn.flush() {
        Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        other => other.map_err(lost),
    }
}

/// Handles compositor events until something arrives, `until` passes, or `stop`
/// becomes readable. True means stop.
pub(crate) fn drive<S: 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    stop: Option<BorrowedFd<'_>>,
    until: Option<Instant>,
) -> Result<bool, ClipboardError> {
    queue.dispatch_pending(state).map_err(lost)?;
    flush(conn)?;
    // None means more events arrived meanwhile, so dispatch them first.
    let Some(guard) = queue.prepare_read() else {
        return Ok(false);
    };
    let socket = guard.connection_fd();
    let mut fds = vec![PollFd::new(&socket, PollFlags::IN)];
    fds.extend(stop.as_ref().map(|stop| PollFd::new(stop, PollFlags::IN)));
    sys::wait(&mut fds, until)?;
    let incoming = !fds[0].revents().is_empty();
    let stopped = fds.get(1).is_some_and(|fd| !fd.revents().is_empty());
    drop(fds);
    if incoming {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(lost(error)),
        }
    }
    queue.dispatch_pending(state).map_err(lost)?;
    Ok(stopped)
}

/// Waits until the compositor has handled everything sent so far, and so until every
/// event caused by it has arrived.
pub(crate) fn roundtrip<S>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    stop: Option<BorrowedFd<'_>>,
    deadline: Instant,
) -> Result<(), ClipboardError>
where
    S: Dispatch<WlCallback, ()> + AsMut<Base> + 'static,
{
    state.as_mut().synced = false;
    conn.display().sync(&queue.handle(), ());
    while !state.as_mut().synced {
        if drive(conn, queue, state, stop, Some(deadline))? {
            return Err(failed("the clipboard was closed"));
        }
        if !state.as_mut().synced && Instant::now() >= deadline {
            return Err(ClipboardError::Timeout);
        }
    }
    Ok(())
}

/// Connects and learns the globals.
pub(crate) fn registry<S>(
    deadline: Instant,
) -> Result<(Connection, EventQueue<S>, S, WlRegistry), ClipboardError>
where
    S: Default + Dispatch<WlRegistry, ()> + Dispatch<WlCallback, ()> + AsMut<Base> + 'static,
{
    let conn = Connection::connect_to_env().map_err(failed)?;
    let mut queue = conn.new_event_queue::<S>();
    let registry = conn.display().get_registry(&queue.handle(), ());
    let mut state = S::default();
    roundtrip(&conn, &mut queue, &mut state, None, deadline)?;
    Ok((conn, queue, state, registry))
}

/// The global's id, if the compositor has it.
pub(crate) fn global<S: AsMut<Base>>(state: &mut S, interface: &str) -> Option<u32> {
    state.as_mut().find(interface)
}

#[derive(Default)]
struct Probe {
    base: Base,
}

plumbing!(Probe);

pub(crate) mod ext {
    use wayland_protocols::ext::data_control::v1::client::{
        ext_data_control_device_v1 as device, ext_data_control_manager_v1 as manager,
        ext_data_control_offer_v1 as offer, ext_data_control_source_v1 as source,
    };

    type Manager = manager::ExtDataControlManagerV1;
    type Device = device::ExtDataControlDeviceV1;
    type Offer = offer::ExtDataControlOfferV1;
    type Source = source::ExtDataControlSourceV1;

    include!("data_control.rs");
}

pub(crate) mod wlr {
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1 as device, zwlr_data_control_manager_v1 as manager,
        zwlr_data_control_offer_v1 as offer, zwlr_data_control_source_v1 as source,
    };

    type Manager = manager::ZwlrDataControlManagerV1;
    type Device = device::ZwlrDataControlDeviceV1;
    type Offer = offer::ZwlrDataControlOfferV1;
    type Source = source::ZwlrDataControlSourceV1;

    include!("data_control.rs");
}

/// Which protocol the compositor offers, if any. ext is preferred: it is the
/// standard one, and wlr-data-control is what older compositors have.
pub(crate) fn probe(timeout: Duration) -> Result<Option<Route>, ClipboardError> {
    let (_conn, _queue, mut state, _registry) = registry::<Probe>(Instant::now() + timeout)?;
    Ok(
        if global(&mut state, "ext_data_control_manager_v1").is_some() {
            Some(Route::WaylandExt)
        } else if global(&mut state, "zwlr_data_control_manager_v1").is_some() {
            Some(Route::WaylandWlr)
        } else {
            None
        },
    )
}
