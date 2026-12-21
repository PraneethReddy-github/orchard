//! The desktop clipboard for a background service that has no window.
//!
//! Wayland is reached through ext-data-control or wlr-data-control, X11 through
//! selections and XFIXES. Desktops that offer neither (GNOME today) are reported
//! as [`Access::Unavailable`] with a reason a person can read.

mod content;
#[cfg(any(feature = "fake", test))]
mod fake;
mod files;
mod sys;
mod wayland;
mod x11;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub use content::{Content, Snapshot};
#[cfg(any(feature = "fake", test))]
pub use fake::Fake;

/// Marks content written by this crate. The value is [`Ownership::token`].
pub const MARKER: &str = "application/x-orchard-origin";
/// Password managers set this to `secret` (KDE Klipper, KeePassXC, CopyQ).
pub const KDE_HINT: &str = "x-kde-passwordManagerHint";
/// Also honoured when present, whatever its value. Specified at nspasteboard.org.
pub const CONCEALED_HINT: &str = "org.nspasteboard.ConcealedType";

/// How long a source application gets to answer before a read gives up.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// Types listed per clipboard content at most; the rest are ignored.
pub(crate) const MAX_TYPES: usize = 4096;

pub type Callback = Box<dyn Fn(Event) + Send>;
/// Every type offered by a writer with the bytes behind it.
pub(crate) type Offers = Vec<(String, Arc<[u8]>)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    WaylandExt,
    WaylandWlr,
    X11,
}

/// Why the clipboard cannot be used. [`fmt::Display`] is written for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NoDisplay,
    /// A Wayland desktop that lets only focused windows use the clipboard.
    NoDataControl,
    Unreachable(String),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDisplay => f.write_str(
                "There is no graphical session: neither WAYLAND_DISPLAY nor DISPLAY is set, so the clipboard cannot be reached.",
            ),
            Self::NoDataControl => f.write_str(
                "This Wayland desktop only lets the focused window use the clipboard (it offers neither ext-data-control nor wlr-data-control), so a background service cannot read it. GNOME works this way today.",
            ),
            Self::Unreachable(why) => write!(f, "The display could not be reached: {why}."),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    Full(Route),
    Unavailable(Reason),
}

/// Finds the route that works in this session. A Wayland session never falls back to
/// X11, because XWayland does not see what native Wayland programs copy.
pub fn probe() -> Access {
    probe_within(DEFAULT_TIMEOUT)
}

fn probe_within(timeout: Duration) -> Access {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if set("WAYLAND_DISPLAY") {
        return match wayland::probe(timeout) {
            Ok(Some(route)) => Access::Full(route),
            Ok(None) => Access::Unavailable(Reason::NoDataControl),
            Err(error) => Access::Unavailable(Reason::Unreachable(error.to_string())),
        };
    }
    if set("DISPLAY") {
        return match x11::probe(timeout) {
            Ok(()) => Access::Full(Route::X11),
            Err(error) => Access::Unavailable(Reason::Unreachable(error.to_string())),
        };
    }
    Access::Unavailable(Reason::NoDisplay)
}

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("the clipboard is not available: {0}")]
    Unavailable(Reason),
    #[error("the clipboard holds more than {limit} bytes")]
    TooLarge { limit: usize },
    #[error("the display or the program that owns the clipboard did not answer in time")]
    Timeout,
    #[error("the display connection was lost: {0}")]
    Disconnected(String),
    /// Something that cannot be offered on the clipboard.
    #[error("{0}")]
    Unsupported(String),
    #[error("clipboard access failed: {0}")]
    Failed(String),
}

pub(crate) fn failed(error: impl fmt::Display) -> ClipboardError {
    ClipboardError::Failed(error.to_string())
}

/// What a watcher is told. The content is not read; the caller decides whether to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Empty when the clipboard was emptied, or when its owner could not be asked.
    pub types: Vec<String>,
    /// The [`MARKER`] value, if the owner offers one.
    pub origin: Option<String>,
}

impl Change {
    /// True when this process wrote the content, so it must not be copied again.
    pub fn is_own(&self) -> bool {
        self.origin.as_deref().is_some_and(sys::is_own_token)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Changed(Change),
    /// The display connection ended. Nothing is reported after this.
    Disconnected(String),
}

/// The clipboard while this value lives: dropping it releases the clipboard if
/// nobody else has taken it.
pub struct Ownership {
    token: String,
    held: Arc<AtomicBool>,
    _guard: Box<dyn Send>,
}

impl Ownership {
    pub(crate) fn new(token: String, held: Arc<AtomicBool>, guard: impl Send + 'static) -> Self {
        Self {
            token,
            held,
            _guard: Box::new(guard),
        }
    }

    /// The marker value offered with the content.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// False once another program has copied something.
    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }
}

impl fmt::Debug for Ownership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ownership")
            .field("held", &self.is_held())
            .finish()
    }
}

/// Stops reporting when dropped. Dropping waits for a callback that is running (up to
/// five seconds, then the thread is left to end alone); no callback starts afterwards.
pub struct Watch(#[expect(dead_code, reason = "held for its Drop")] Box<dyn Send>);

impl Watch {
    pub(crate) fn new(guard: impl Send + 'static) -> Self {
        Self(Box::new(guard))
    }
}

pub trait Clipboard: Send + Sync {
    /// `None` when nothing usable is on the clipboard. Content over `limit` bytes
    /// in total is never read past the limit and gives [`ClipboardError::TooLarge`].
    fn read(&self, limit: usize) -> Result<Option<Snapshot>, ClipboardError>;

    /// Offers the content until another program copies or the result is dropped.
    /// A sensitive value is marked so that clipboard managers do not keep it.
    fn write(&self, content: &Content, sensitive: bool) -> Result<Ownership, ClipboardError>;

    /// Calls `on_event` from another thread, once per burst of changes. Content
    /// that already was on the clipboard is not reported. Never called after the
    /// returned [`Watch`] is dropped.
    fn watch(&self, on_event: Callback) -> Result<Watch, ClipboardError>;
}

/// The real clipboard of this session.
pub struct System {
    route: Route,
    timeout: Duration,
}

impl System {
    pub fn open() -> Result<Self, ClipboardError> {
        Self::open_with_timeout(DEFAULT_TIMEOUT)
    }

    pub fn open_with_timeout(timeout: Duration) -> Result<Self, ClipboardError> {
        match probe_within(timeout) {
            Access::Full(route) => Ok(Self { route, timeout }),
            Access::Unavailable(reason) => Err(ClipboardError::Unavailable(reason)),
        }
    }

    pub fn route(&self) -> Route {
        self.route
    }
}

impl Clipboard for System {
    fn read(&self, limit: usize) -> Result<Option<Snapshot>, ClipboardError> {
        match self.route {
            Route::WaylandExt => wayland::ext::read(limit, self.timeout),
            Route::WaylandWlr => wayland::wlr::read(limit, self.timeout),
            Route::X11 => x11::read(limit, self.timeout),
        }
    }

    fn write(&self, content: &Content, sensitive: bool) -> Result<Ownership, ClipboardError> {
        let token = sys::new_token()?;
        let offers = content::offers(content, sensitive, &token)?;
        let held = Arc::new(AtomicBool::new(true));
        let worker = match self.route {
            Route::WaylandExt => wayland::ext::write(offers, held.clone(), self.timeout),
            Route::WaylandWlr => wayland::wlr::write(offers, held.clone(), self.timeout),
            Route::X11 => x11::write(offers, held.clone(), self.timeout),
        }?;
        Ok(Ownership::new(token, held, worker))
    }

    fn watch(&self, on_event: Callback) -> Result<Watch, ClipboardError> {
        let worker = match self.route {
            Route::WaylandExt => wayland::ext::watch(on_event, self.timeout),
            Route::WaylandWlr => wayland::wlr::watch(on_event, self.timeout),
            Route::X11 => x11::watch(on_event, self.timeout),
        }?;
        Ok(Watch::new(worker))
    }
}
