//! Tests against a real display and the real programs wl-copy, wl-paste and xclip.
//! They never run in a plain `cargo test`: run `tools/clipboard/check`, which starts
//! a headless compositor or X server inside the container and names it in
//! `ORCHARD_CLIPBOARD_ENV`. They refuse to run anywhere else, because they would
//! overwrite a person's clipboard.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use orchard_clipboard::{
    Access, Change, Clipboard, ClipboardError, Content, Event, KDE_HINT, MARKER, Reason, Route,
    Snapshot, System, probe,
};
use x11rb::connection::Connection;
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
    Property, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

const MAX: usize = 64 << 20;
const PNG: [u8; 67] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];
const TEXTS: [&str; 7] = [
    "plain",
    "héllo wörld — ünïcode",
    "emoji 😀👨‍👩‍👧‍👦🏳️‍🌈",
    "line one\nline two\r\nline three",
    "trailing newline\n",
    "  padded with spaces  ",
    "tab\tseparated\n\n",
];

static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Wayland,
    X11,
}

/// The external programs of one environment. Only one test uses the clipboard at a time.
struct Env {
    kind: Kind,
    _serial: MutexGuard<'static, ()>,
}

/// Fails loudly unless the script prepared exactly this environment.
fn require(name: &str) {
    assert!(
        Path::new("/run/.containerenv").exists(),
        "display tests must run in the container, never on a real desktop"
    );
    let found = std::env::var("ORCHARD_CLIPBOARD_ENV").unwrap_or_default();
    assert_eq!(found, name, "run these tests through tools/clipboard/check");
}

fn env(kind: Kind, name: &str) -> Env {
    require(name);
    let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    Env {
        kind,
        _serial: serial,
    }
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "gave up waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Env {
    fn tool(&self) -> &'static str {
        match self.kind {
            Kind::Wayland => "wl-copy",
            Kind::X11 => "xclip",
        }
    }

    /// The type this environment's tools use for UTF-8 text.
    fn text(&self) -> &'static str {
        match self.kind {
            Kind::Wayland => "text/plain;charset=utf-8",
            Kind::X11 => "UTF8_STRING",
        }
    }

    fn system(&self, timeout: Duration) -> System {
        let system = System::open_with_timeout(timeout).expect("a route");
        match self.kind {
            Kind::Wayland => assert!(matches!(
                system.route(),
                Route::WaylandExt | Route::WaylandWlr
            )),
            Kind::X11 => assert_eq!(system.route(), Route::X11),
        }
        system
    }

    fn client(&self) -> System {
        self.system(Duration::from_secs(3))
    }

    /// Another program copies. Returns once it is serving.
    fn copy_unchecked(&self, mime: &str, data: &[u8]) {
        let mut command = match self.kind {
            Kind::Wayland => {
                let mut command = Command::new("wl-copy");
                command.args(["--type", mime]);
                command
            }
            Kind::X11 => {
                let mut command = Command::new("xclip");
                command.args(["-selection", "clipboard", "-t", mime, "-i"]);
                command
            }
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(data).unwrap();
        assert!(child.wait().unwrap().success());
        eventually("the copy to show up", || {
            self.types().iter().any(|t| t.eq_ignore_ascii_case(mime))
        });
    }

    fn copy(&self, mime: &str, data: &[u8]) {
        self.copy_unchecked(mime, data);
        eventually("the copy to carry its data", || {
            self.paste(mime).as_deref() == Some(data)
        });
    }

    /// What another program pastes; `None` when the type is not offered.
    fn paste(&self, mime: &str) -> Option<Vec<u8>> {
        let mut command = Command::new("timeout");
        command.arg("5");
        match self.kind {
            Kind::Wayland => command.args(["wl-paste", "--no-newline", "--type", mime]),
            Kind::X11 => command.args(["xclip", "-selection", "clipboard", "-t", mime, "-o"]),
        };
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        output.status.success().then_some(output.stdout)
    }

    fn types(&self) -> Vec<String> {
        let mut command = Command::new("timeout");
        command.arg("5");
        match self.kind {
            Kind::Wayland => command.args(["wl-paste", "--list-types"]),
            Kind::X11 => command.args(["xclip", "-selection", "clipboard", "-t", "TARGETS", "-o"]),
        };
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn signal(&self, signal: &str) {
        let _ = Command::new("pkill")
            .args([signal, "-x", self.tool()])
            .status();
    }
}

/// Leaves nothing behind for the next test, not even a stopped owner.
impl Drop for Env {
    fn drop(&mut self) {
        self.signal("-KILL");
    }
}

fn text(text: &str) -> Content {
    Content::Text(text.into())
}

fn read(clip: &System) -> Content {
    clip.read(MAX)
        .unwrap()
        .expect("something on the clipboard")
        .content
}

fn next_change(events: &Receiver<Event>) -> Change {
    match events.recv_timeout(Duration::from_secs(5)) {
        Ok(Event::Changed(change)) => change,
        other => panic!("expected a change, got {other:?}"),
    }
}

fn watched(clip: &System) -> (orchard_clipboard::Watch, Receiver<Event>) {
    let (sender, events) = mpsc::channel();
    let watch = clip
        .watch(Box::new(move |event| drop(sender.send(event))))
        .unwrap();
    (watch, events)
}

fn text_round_trip(env: &Env) {
    let clip = env.client();
    for sample in TEXTS {
        env.copy(env.text(), sample.as_bytes());
        assert_eq!(read(&clip), text(sample), "reading {sample:?}");

        let own = clip.write(&text(sample), false).unwrap();
        assert_eq!(
            env.paste(env.text()).as_deref(),
            Some(sample.as_bytes()),
            "pasting {sample:?}"
        );
        assert_eq!(env.paste("text/plain").as_deref(), Some(sample.as_bytes()));
        assert_eq!(read(&clip), text(sample), "own {sample:?}");
        drop(own);
    }
    // An empty string is a value, not an empty clipboard.
    let own = clip.write(&text(""), false).unwrap();
    assert_eq!(read(&clip), text(""));
    assert_eq!(env.paste(env.text()), Some(Vec::new()));
    drop(own);
}

fn links_and_html(env: &Env) {
    let clip = env.client();
    env.copy(env.text(), b"https://example.com/a?b=c#d");
    assert_eq!(
        read(&clip),
        Content::Link("https://example.com/a?b=c#d".into())
    );
    let own = clip
        .write(&Content::Link("https://example.org".into()), false)
        .unwrap();
    assert_eq!(
        env.paste(env.text()).as_deref(),
        Some(b"https://example.org".as_slice())
    );
    drop(own);

    let html = "<p>Hello <b>wörld</b> 😀</p>\n";
    let content = Content::Html {
        html: html.into(),
        text: "Hello wörld 😀".into(),
    };
    let own = clip.write(&content, false).unwrap();
    assert_eq!(env.paste("text/html").as_deref(), Some(html.as_bytes()));
    assert_eq!(
        env.paste(env.text()).as_deref(),
        Some("Hello wörld 😀".as_bytes())
    );
    assert_eq!(read(&clip), content);
    drop(own);

    // wl-copy offers the same bytes as plain text too; xclip does not, so the
    // text is made from the HTML there.
    env.copy("text/html", html.as_bytes());
    let Content::Html { html: found, text } = read(&clip) else {
        panic!("not HTML");
    };
    assert_eq!(found, html);
    if env.kind == Kind::X11 {
        assert_eq!(text, "Hello wörld 😀\n");
    }
}

fn images(env: &Env) {
    let clip = env.client();
    // Large enough to need several chunks on X11 in both directions.
    let big: Vec<u8> = PNG
        .iter()
        .copied()
        .chain((0..1_500_000u32).map(|n| n.to_le_bytes()[0] ^ 0x5a))
        .collect();
    for (mime, bytes) in [
        ("image/png", PNG.to_vec()),
        ("image/png", big),
        ("image/jpeg", vec![0xff, 0xd8, 0, 1, 2, 0xff, 0xd9]),
    ] {
        env.copy(mime, &bytes);
        let content = Content::Image {
            mime: mime.into(),
            bytes: bytes.clone(),
        };
        assert_eq!(read(&clip), content, "{mime} {} bytes in", bytes.len());

        env.signal("-KILL");
        eventually("the owner to go", || clip.read(MAX).unwrap().is_none());
        let own = clip.write(&content, false).unwrap();
        assert_eq!(
            env.paste(mime),
            Some(bytes.clone()),
            "{mime} {} bytes out",
            bytes.len()
        );
        assert_eq!(read(&clip), content);
        drop(own);
    }
}

fn files(env: &Env) {
    let clip = env.client();
    let list = "# copied\r\nfile:///tmp/x%20y\r\nfile://localhost/etc/hosts\r\nfile:///tmp/%C3%A9%F0%9F%98%80\r\n";
    env.copy("text/uri-list", list.as_bytes());
    let expected = Content::Files(vec![
        "/tmp/x y".into(),
        "/etc/hosts".into(),
        "/tmp/é😀".into(),
    ]);
    assert_eq!(read(&clip), expected);

    for hostile in [
        "file://evil.example/etc/passwd\r\n",
        "file:///a/..%2f..%2fetc\r\n",
        "file:///a%00b\r\n",
    ] {
        env.copy("text/uri-list", hostile.as_bytes());
        // wl-copy adds plain text types, so only that this is no list of files is certain.
        let read = clip.read(MAX).unwrap();
        assert!(
            !matches!(
                read,
                Some(Snapshot {
                    content: Content::Files(_),
                    ..
                })
            ),
            "{hostile:?}"
        );
    }

    let paths: Vec<PathBuf> = vec!["/tmp/a b.txt".into(), "/tmp/é😀#?.png".into()];
    let own = clip.write(&Content::Files(paths.clone()), false).unwrap();
    let wire = env.paste("text/uri-list").unwrap();
    assert_eq!(
        String::from_utf8(wire).unwrap(),
        "file:///tmp/a%20b.txt\r\nfile:///tmp/%C3%A9%F0%9F%98%80%23%3F.png"
    );
    assert_eq!(read(&clip), Content::Files(paths));
    drop(own);
}

fn too_large(env: &Env) {
    let clip = env.client();
    env.copy("image/png", &[7; 1000]);
    assert!(matches!(
        clip.read(999),
        Err(ClipboardError::TooLarge { limit: 999 })
    ));
    assert!(clip.read(1000).unwrap().is_some());

    // The rest of 16 MiB must stay unread, and quickly so.
    env.copy_unchecked(env.text(), &vec![b'a'; 16 << 20]);
    let start = Instant::now();
    assert!(matches!(
        clip.read(1 << 20),
        Err(ClipboardError::TooLarge { limit: 1048576 })
    ));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    assert!(matches!(
        clip.write(&text(&"b".repeat(1 << 20)), false)
            .map(|_| clip.read(1 << 10)),
        Ok(Err(ClipboardError::TooLarge { .. }))
    ));
}

fn silent_source(env: &Env) {
    let clip = env.system(Duration::from_millis(700));
    env.copy(env.text(), b"never delivered");
    env.signal("-STOP");
    let start = Instant::now();
    let result = clip.read(MAX);
    assert!(matches!(result, Err(ClipboardError::Timeout)), "{result:?}");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

fn watcher_reports_changes_and_origin(env: &Env) {
    let clip = env.client();
    env.copy(env.text(), b"already there");
    let (watch, events) = watched(&clip);
    assert!(
        events.recv_timeout(Duration::from_millis(500)).is_err(),
        "old content is not a change"
    );

    let own = clip.write(&text("mine"), false).unwrap();
    let change = next_change(&events);
    assert!(change.is_own());
    assert_eq!(change.origin.as_deref(), Some(own.token()));
    assert!(change.types.iter().any(|t| t == MARKER));
    assert!(change.types.iter().any(|t| t == "text/plain"));

    env.copy(env.text(), b"theirs");
    let change = next_change(&events);
    assert!(!change.is_own());
    assert_eq!(change.origin, None);
    assert!(
        change
            .types
            .iter()
            .any(|t| t.eq_ignore_ascii_case(env.text()))
    );

    // Stopping is clean: the thread is gone and the callback released.
    let start = Instant::now();
    drop(watch);
    assert!(start.elapsed() < Duration::from_secs(2));
    while events.try_recv().is_ok() {}
    env.copy(env.text(), b"after");
    assert!(matches!(
        events.recv_timeout(Duration::from_millis(500)),
        Err(RecvTimeoutError::Disconnected)
    ));
}

fn watcher_collapses_bursts(env: &Env) {
    let clip = env.client();
    let (_watch, events) = watched(&clip);
    let mut last = String::new();
    for n in 0..20 {
        let own = clip.write(&text(&format!("burst {n}")), false).unwrap();
        last = own.token().to_owned();
        // Handing the clipboard to the next write is the point; keep nothing alive.
        std::mem::forget(own);
    }
    let mut changes = vec![next_change(&events)];
    while let Ok(event) = events.recv_timeout(Duration::from_millis(600)) {
        let Event::Changed(change) = event else {
            panic!("{event:?}")
        };
        changes.push(change);
    }
    assert!(
        changes.len() < 20,
        "{} events for 20 changes",
        changes.len()
    );
    assert_eq!(
        changes.last().unwrap().origin.as_deref(),
        Some(last.as_str())
    );
}

fn ownership_and_repeated_pastes(env: &Env) {
    let clip = env.client();
    let own = clip.write(&text("offered to everyone"), false).unwrap();
    assert!(own.is_held());
    // The writer keeps serving while this thread does other things.
    for _ in 0..25 {
        assert_eq!(
            env.paste(env.text()).as_deref(),
            Some(b"offered to everyone".as_slice())
        );
    }
    assert!(own.is_held());

    env.copy(env.text(), b"somebody else");
    eventually("ownership to be reported lost", || !own.is_held());
    assert_eq!(read(&clip), text("somebody else"));

    let second = clip.write(&text("second"), false).unwrap();
    drop(second);
    eventually("the clipboard to be released", || {
        clip.read(MAX).unwrap().is_none()
    });
}

fn sensitive_hint(env: &Env) {
    let clip = env.client();
    let own = clip.write(&text("hunter2"), true).unwrap();
    assert!(
        env.types().iter().any(|t| t == KDE_HINT),
        "{:?}",
        env.types()
    );
    assert_eq!(env.paste(KDE_HINT).as_deref(), Some(b"secret".as_slice()));
    let snapshot = clip.read(MAX).unwrap().unwrap();
    assert!(snapshot.sensitive);
    assert_eq!(snapshot.content, text("hunter2"));
    drop(own);

    let own = clip.write(&text("not secret"), false).unwrap();
    assert!(!env.types().iter().any(|t| t == KDE_HINT));
    assert!(!clip.read(MAX).unwrap().unwrap().sensitive);
    drop(own);
}

fn route_is_full(env: &Env) {
    let access = probe();
    match env.kind {
        Kind::Wayland => assert!(
            matches!(access, Access::Full(Route::WaylandExt | Route::WaylandWlr)),
            "{access:?}"
        ),
        Kind::X11 => assert_eq!(access, Access::Full(Route::X11)),
    }
}

/// Waits for a change that lists `mime`, passing over others.
fn change_with(events: &Receiver<Event>, mime: &str) -> Change {
    loop {
        let change = next_change(events);
        if change.types.iter().any(|t| t.eq_ignore_ascii_case(mime)) {
            return change;
        }
    }
}

#[derive(Clone, Copy)]
enum Mischief {
    /// Lists atoms that do not exist among its types.
    InvalidAtoms,
    /// Lets go of the clipboard right after it told what it offers.
    Vanish,
    /// Sends 1 byte every 0.6 seconds, in INCR pieces, and never finishes.
    Dribble,
}

/// A small X11 program that owns the clipboard and misbehaves on purpose.
struct Hostile {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Hostile {
    fn start(mischief: Mischief) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (ready, started) = mpsc::channel();
        let thread = thread::spawn(move || {
            let (conn, screen) = RustConnection::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            let window = conn.generate_id().unwrap();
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
                &CreateWindowAux::new(),
            )
            .unwrap();
            let atom = |name: &str| {
                conn.intern_atom(false, name.as_bytes())
                    .unwrap()
                    .reply()
                    .unwrap()
                    .atom
            };
            let (clipboard, targets, utf8, incr) = (
                atom("CLIPBOARD"),
                atom("TARGETS"),
                atom("UTF8_STRING"),
                atom("INCR"),
            );
            conn.set_selection_owner(window, clipboard, CURRENT_TIME)
                .unwrap();
            conn.flush().unwrap();
            ready.send(()).unwrap();
            let mut pieces = Vec::new();
            while !flag.load(Ordering::Acquire) {
                let Some(event) = conn.poll_for_event().unwrap() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                match event {
                    XEvent::SelectionRequest(request) => {
                        let (requestor, property) = (request.requestor, request.property);
                        let mut answered = property;
                        if request.target == targets {
                            let list = match mischief {
                                Mischief::InvalidAtoms => vec![targets, 0x00ff_ffff, 0, utf8],
                                Mischief::Dribble | Mischief::Vanish => vec![targets, utf8],
                            };
                            conn.change_property32(
                                PropMode::REPLACE,
                                requestor,
                                property,
                                AtomEnum::ATOM,
                                &list,
                            )
                            .unwrap();
                        } else if request.target == utf8 {
                            match mischief {
                                Mischief::InvalidAtoms => drop(
                                    conn.change_property8(
                                        PropMode::REPLACE,
                                        requestor,
                                        property,
                                        utf8,
                                        b"hello",
                                    )
                                    .unwrap(),
                                ),
                                Mischief::Vanish => {}
                                Mischief::Dribble => {
                                    conn.change_window_attributes(
                                        requestor,
                                        &ChangeWindowAttributesAux::new()
                                            .event_mask(EventMask::PROPERTY_CHANGE),
                                    )
                                    .unwrap();
                                    conn.change_property32(
                                        PropMode::REPLACE,
                                        requestor,
                                        property,
                                        incr,
                                        &[1000],
                                    )
                                    .unwrap();
                                    pieces.push((requestor, property));
                                }
                            }
                        } else {
                            answered = NONE;
                        }
                        let notice = SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: request.time,
                            requestor,
                            selection: request.selection,
                            target: request.target,
                            property: answered,
                        };
                        conn.send_event(false, requestor, EventMask::NO_EVENT, notice)
                            .unwrap();
                        conn.flush().unwrap();
                        if matches!(mischief, Mischief::Vanish) && request.target == targets {
                            conn.set_selection_owner(NONE, clipboard, CURRENT_TIME)
                                .unwrap();
                            conn.flush().unwrap();
                        }
                    }
                    XEvent::PropertyNotify(notice)
                        if notice.state == Property::DELETE
                            && pieces.contains(&(notice.window, notice.atom)) =>
                    {
                        thread::sleep(Duration::from_millis(600));
                        conn.change_property8(
                            PropMode::REPLACE,
                            notice.window,
                            notice.atom,
                            utf8,
                            b"x",
                        )
                        .unwrap();
                        conn.flush().unwrap();
                    }
                    _ => {}
                }
            }
        });
        started.recv().unwrap();
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Hostile {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// An owner that lists atoms that do not exist must neither end a watch nor a read.
fn invalid_atoms_in_targets(env: &Env) {
    let clip = env.client();
    let (_watch, events) = watched(&clip);
    let hostile = Hostile::start(Mischief::InvalidAtoms);
    let change = change_with(&events, "UTF8_STRING");
    assert_eq!(change.types, ["UTF8_STRING"]);
    assert_eq!(read(&clip), text("hello"));
    drop(hostile);
    // Still watching.
    env.copy("UTF8_STRING", b"after");
    change_with(&events, "UTF8_STRING");
}

/// The owner changes after the types were read: types and content must not be mixed.
fn owner_changes_between_types_and_content(env: &Env) {
    let clip = env.client();
    let _hostile = Hostile::start(Mischief::Vanish);
    assert_eq!(clip.read(MAX).unwrap(), None);
}

/// One slow INCR piece after the other must not stretch a read past its timeout.
fn dribbling_source(env: &Env) {
    let clip = env.system(Duration::from_secs(1));
    let _hostile = Hostile::start(Mischief::Dribble);
    let start = Instant::now();
    let result = clip.read(MAX);
    assert!(matches!(result, Err(ClipboardError::Timeout)), "{result:?}");
    assert!(
        start.elapsed() < Duration::from_millis(2500),
        "{:?}",
        start.elapsed()
    );
}

/// The old owner answers late, after somebody else copied: the result is the new content.
fn replaced_while_reading(env: &Env) {
    let clip = env.system(Duration::from_secs(8));
    env.copy(env.text(), b"old");
    env.signal("-STOP");
    let found = thread::scope(|scope| {
        let reader = scope.spawn(|| clip.read(MAX));
        thread::sleep(Duration::from_millis(500));
        env.copy(env.text(), b"new");
        thread::sleep(Duration::from_millis(200));
        env.signal("-CONT");
        reader.join().unwrap()
    });
    assert_eq!(found.unwrap().unwrap().content, text("new"));
}

struct Resume(&'static str);

impl Drop for Resume {
    fn drop(&mut self) {
        let _ = Command::new("pkill").args(["-CONT", "-x", self.0]).status();
    }
}

/// A display that stops answering costs one timeout per call, and no thread piles up.
fn stalled_display(env: &Env) {
    let clip = env.system(Duration::from_secs(1));
    let own = clip.write(&text("held"), false).unwrap();
    let (watch, _events) = watched(&clip);
    let display = match env.kind {
        Kind::Wayland => "sway",
        Kind::X11 => "Xvfb",
    };
    let _resume = Resume(display);
    assert!(
        Command::new("pkill")
            .args(["-STOP", "-x", display])
            .status()
            .unwrap()
            .success()
    );

    let quick = |what: &str, failed: bool, start: Instant| {
        assert!(failed, "{what} succeeded on a display that does not answer");
        assert!(
            start.elapsed() < Duration::from_millis(2500),
            "{what}: {:?}",
            start.elapsed()
        );
    };
    let start = Instant::now();
    quick("read", clip.read(MAX).is_err(), start);
    let start = Instant::now();
    quick("write", clip.write(&text("x"), false).is_err(), start);
    let start = Instant::now();
    quick("watch", clip.watch(Box::new(|_| {})).is_err(), start);
    let start = Instant::now();
    quick(
        "open",
        System::open_with_timeout(Duration::from_secs(1)).is_err(),
        start,
    );

    // Stopping what already runs does not wait for the display either.
    let start = Instant::now();
    drop(watch);
    drop(own);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );

    drop(_resume);
    eventually("the display to work again", || clip.read(MAX).is_ok());
}

/// A callback that is running finishes before the drop returns, and none starts after.
fn no_callback_after_drop(env: &Env) {
    let clip = env.client();
    let calls = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let (seen, done) = (calls.clone(), finished.clone());
    let watch = clip
        .watch(Box::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(600));
            done.store(true, Ordering::SeqCst);
        }))
        .unwrap();
    env.copy(env.text(), b"one");
    eventually("the callback to start", || {
        calls.load(Ordering::SeqCst) == 1
    });
    // A second change is waiting while the callback sleeps.
    env.copy(env.text(), b"two");
    drop(watch);
    assert!(
        finished.load(Ordering::SeqCst),
        "the drop did not wait for the callback"
    );
    thread::sleep(Duration::from_millis(900));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// Readers that stop reading hold at most 8 pastes; the others are closed at once.
fn paste_threads_are_limited(env: &Env) {
    let clip = env.client();
    let big = "a".repeat(4 << 20);
    let own = clip.write(&text(&big), false).unwrap();
    // wl-paste writes into a pipe that nobody empties, so it stops reading.
    let mut stuck: Vec<_> = (0..12)
        .map(|_| {
            Command::new("sh")
                .args(["-c", "wl-paste --no-newline --type text/plain | sleep 60"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    thread::sleep(Duration::from_millis(1500));
    let start = Instant::now();
    let pasted = env.paste("text/plain");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    assert!(
        pasted.is_none_or(|bytes| bytes.len() < big.len()),
        "a ninth paste was served"
    );
    for tool in ["sleep", "wl-paste"] {
        let _ = Command::new("pkill").args(["-KILL", "-x", tool]).status();
    }
    for child in &mut stuck {
        let _ = child.wait();
    }
    eventually("pastes to work again", || {
        env.paste("text/plain")
            .is_some_and(|bytes| bytes.len() == big.len())
    });
    drop(own);
}

macro_rules! scenarios {
    (
        shared: $($name:ident),* $(,)?;
        wayland: $($wayland:ident),* $(,)?;
        x11: $($x11:ident),* $(,)?
    ) => {
        mod wayland {
            use super::*;
            $(#[test] #[ignore = "needs a display: run tools/clipboard/check"]
            fn $name() { super::$name(&env(Kind::Wayland, "wayland")) })*
            $(#[test] #[ignore = "needs a display: run tools/clipboard/check"]
            fn $wayland() { super::$wayland(&env(Kind::Wayland, "wayland")) })*
        }
        mod x11 {
            use super::*;
            $(#[test] #[ignore = "needs a display: run tools/clipboard/check"]
            fn $name() { super::$name(&env(Kind::X11, "x11")) })*
            $(#[test] #[ignore = "needs a display: run tools/clipboard/check"]
            fn $x11() { super::$x11(&env(Kind::X11, "x11")) })*
        }
    };
}

scenarios!(
    shared:
    route_is_full,
    text_round_trip,
    links_and_html,
    images,
    files,
    too_large,
    silent_source,
    watcher_reports_changes_and_origin,
    watcher_collapses_bursts,
    ownership_and_repeated_pastes,
    sensitive_hint,
    replaced_while_reading,
    stalled_display,
    no_callback_after_drop;
    wayland: paste_threads_are_limited;
    x11: invalid_atoms_in_targets, dribbling_source, owner_changes_between_types_and_content
);

/// A Wayland desktop without either protocol, like GNOME. The script runs weston.
#[test]
#[ignore = "needs a display: run tools/clipboard/check"]
fn weston_without_data_control_is_unavailable() {
    require("weston");
    assert_eq!(probe(), Access::Unavailable(Reason::NoDataControl));
    let Err(ClipboardError::Unavailable(reason)) = System::open() else {
        panic!("opened a clipboard that cannot work");
    };
    assert!(reason.to_string().contains("ext-data-control"));
}

#[test]
#[ignore = "needs a display: run tools/clipboard/check"]
fn no_display_is_its_own_reason() {
    require("none");
    assert_eq!(probe(), Access::Unavailable(Reason::NoDisplay));
    assert!(matches!(
        System::open(),
        Err(ClipboardError::Unavailable(Reason::NoDisplay))
    ));
}

#[test]
#[ignore = "needs a display: run tools/clipboard/check"]
fn unreachable_displays_are_reported() {
    require("unreachable-x11");
    assert!(matches!(
        probe(),
        Access::Unavailable(Reason::Unreachable(_))
    ));
}

/// The environment has an X server, but the Wayland socket is gone: no quiet fallback.
#[test]
#[ignore = "needs a display: run tools/clipboard/check"]
fn a_broken_wayland_session_does_not_fall_back_to_x11() {
    require("unreachable-wayland");
    assert!(std::env::var_os("DISPLAY").is_some());
    assert!(matches!(
        probe(),
        Access::Unavailable(Reason::Unreachable(_))
    ));
}

/// The script runs this one last in its own session and this test ends the display.
fn display_loss(name: &str, kind: Kind, end: &mut Command) {
    require(name);
    let env = env(kind, name);
    let clip = env.client();
    let (_watch, events) = watched(&clip);
    // swaymsg cannot get an answer from a compositor that is exiting, so the status says nothing.
    end.status().unwrap();
    match events.recv_timeout(Duration::from_secs(5)) {
        Ok(Event::Disconnected(reason)) => assert!(!reason.is_empty()),
        other => panic!("expected the loss to be reported, got {other:?}"),
    }
    assert!(events.recv_timeout(Duration::from_millis(500)).is_err());
}

#[test]
#[ignore = "needs a display: run tools/clipboard/check"]
fn wayland_display_loss_is_reported() {
    display_loss(
        "wayland-loss",
        Kind::Wayland,
        Command::new("swaymsg").arg("exit"),
    );
}

#[test]
#[ignore = "needs a display: run tools/clipboard/check"]
fn x11_display_loss_is_reported() {
    display_loss(
        "x11-loss",
        Kind::X11,
        Command::new("pkill").args(["-x", "Xvfb"]),
    );
}
