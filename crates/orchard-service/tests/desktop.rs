//! The tray, notifications and shortcuts against stand-ins on a private message bus.
//! Run by `tools/desktop/check`, never on the bus of a real session.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_clipboard::{ClipboardError, Reason};
use orchard_core::protocol::{DesktopState, Imports, Snapshot};
use orchard_core::store::{DesktopSettings, JobState, JobSummary, Settings, Store, WaitFor};
use orchard_service::desktop::{Desktop, tell_once};
use orchard_service::hub::{Hub, Timing};
use orchard_service::pasteboard::Pasteboard;
use orchard_service::simulation::SimulatedBus;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use zbus::object_server::SignalEmitter;
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant, fdo, interface};

const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";

struct Panel(UnboundedSender<String>);

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Panel {
    fn register_status_notifier_item(&self, service: String) {
        let _ = self.0.send(service);
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
}

/// What the desktop was asked to show, or which notification to close.
#[derive(Debug, PartialEq)]
enum Bubble {
    Shown(u32, String, String),
    Closed(u32),
}

struct Bubbles(UnboundedSender<Bubble>, u32);

#[interface(name = "org.freedesktop.Notifications")]
impl Bubbles {
    #[expect(clippy::too_many_arguments, reason = "the specification wants them")]
    fn notify(
        &mut self,
        _app: String,
        _replaces: u32,
        _icon: String,
        title: String,
        body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        _expires: i32,
    ) -> u32 {
        self.1 += 1;
        let _ = self.0.send(Bubble::Shown(self.1, title, body));
        self.1
    }

    fn close_notification(&self, id: u32) {
        let _ = self.0.send(Bubble::Closed(id));
    }
}

struct Registry(Arc<Mutex<Option<String>>>);

#[interface(name = "org.freedesktop.host.portal.Registry")]
impl Registry {
    fn register(&self, app: String, _options: HashMap<String, OwnedVariant>) {
        *self.0.lock().unwrap() = Some(app);
    }
}

struct Open(UnboundedSender<String>, String);

#[interface(name = "org.freedesktop.portal.Session")]
impl Open {
    fn close(&self) {
        let _ = self.0.send(self.1.clone());
    }
}

struct Portal {
    bound: UnboundedSender<(String, Vec<String>)>,
    closed: UnboundedSender<String>,
    /// The person dismisses the dialog.
    refuses: Arc<AtomicBool>,
}

impl Portal {
    /// Every answer of a portal arrives as a signal on a path the caller can foresee.
    async fn answer(
        bus: &zbus::Connection,
        sender: &str,
        token: &str,
        response: u32,
        results: HashMap<&str, Variant<'_>>,
    ) -> OwnedObjectPath {
        let sender = sender.trim_start_matches(':').replace('.', "_");
        let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
        bus.emit_signal(
            None::<&str>,
            path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(response, results),
        )
        .await
        .unwrap();
        ObjectPath::try_from(path).unwrap().into()
    }
}

fn token(options: &HashMap<String, OwnedVariant>, name: &str) -> String {
    let value = options.get(name).unwrap();
    String::try_from(value.try_clone().unwrap()).unwrap()
}

#[interface(name = "org.freedesktop.portal.GlobalShortcuts")]
impl Portal {
    async fn create_session(
        &self,
        options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> OwnedObjectPath {
        let sender = header.sender().unwrap().to_string();
        let name = sender.trim_start_matches(':').replace('.', "_");
        let session = format!(
            "/org/freedesktop/portal/desktop/session/{name}/{}",
            token(&options, "session_handle_token")
        );
        let open = Open(self.closed.clone(), session.clone());
        bus.object_server()
            .at(session.as_str(), open)
            .await
            .unwrap();
        let results = HashMap::from([("session_handle", Variant::from(session))]);
        Self::answer(bus, &sender, &token(&options, "handle_token"), 0, results).await
    }

    async fn bind_shortcuts(
        &self,
        session: OwnedObjectPath,
        shortcuts: Vec<(String, HashMap<String, OwnedVariant>)>,
        _window: String,
        options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> OwnedObjectPath {
        let names = shortcuts.into_iter().map(|(name, _)| name).collect();
        let _ = self.bound.send((session.to_string(), names));
        let bound: Vec<(String, HashMap<String, OwnedVariant>)> = Vec::new();
        let results = HashMap::from([("shortcuts", Variant::from(bound))]);
        let sender = header.sender().unwrap().to_string();
        let response = u32::from(self.refuses.load(Ordering::Relaxed));
        let token = token(&options, "handle_token");
        Self::answer(bus, &sender, &token, response, results).await
    }

    #[zbus(signal)]
    async fn activated(
        emitter: &SignalEmitter<'_>,
        session: ObjectPath<'_>,
        shortcut: &str,
        at: u64,
        options: HashMap<String, Variant<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(property, name = "version")]
    fn version(&self) -> fdo::Result<u32> {
        Ok(1)
    }
}

async fn next<T>(from: &mut UnboundedReceiver<T>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(5), from.recv())
        .await
        .unwrap_or_else(|_| panic!("{what} did not arrive"))
        .unwrap()
}

fn job(state: JobState, waiting_for: Option<WaitFor>) -> Imports {
    Imports {
        jobs: vec![JobSummary {
            id: 1,
            device: "d".into(),
            archive: "a".into(),
            state,
            waiting_for,
            created: 0,
            finished: None,
            files: 9,
            bytes: 9,
            settled_files: 3,
            settled_bytes: 3,
            imported: 9,
            already_present: 0,
            skipped: 0,
            failed: 0,
        }],
        ..Imports::default()
    }
}

async fn until(updates: &mut watch::Receiver<Snapshot>, what: &str, is: fn(&Snapshot) -> bool) {
    tokio::time::timeout(Duration::from_secs(5), updates.wait_for(is))
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"))
        .unwrap();
}

/// Time for something that must not happen.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// Stands beside this test's program, where the service looks for the window.
struct Window {
    program: std::path::PathBuf,
    opened: std::path::PathBuf,
}

impl Window {
    fn new(dir: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let program = std::env::current_exe()
            .unwrap()
            .with_file_name("orchard-desktop");
        let opened = dir.join("opened");
        let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", opened.display());
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        Self { program, opened }
    }

    fn times(&self) -> usize {
        std::fs::read_to_string(&self.opened).map_or(0, |text| text.lines().count())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.program);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a private message bus, see tools/desktop/check"]
async fn the_desktop_shows_the_state_and_reaches_the_service() {
    assert!(
        Path::new("/run/.containerenv").exists(),
        "never on a real session"
    );
    let dir = tempfile::tempdir().unwrap();
    let window = Window::new(dir.path());
    let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
    let simulated = Arc::new(SimulatedBus::default());
    let hub = Hub::new(simulated, store.clone(), Timing::default(), true).unwrap();
    let no_display = || Err(ClipboardError::Unavailable(Reason::NoDisplay));
    let file = dir.path().join("clips.db");
    let pasteboard = Pasteboard::new(hub.clone(), store, file, Box::new(no_display)).unwrap();
    hub.set_imports(job(JobState::Running, None));
    let mut updates = hub.subscribe();
    let mut settings = Settings {
        desktop: DesktopSettings {
            shortcuts: true,
            ..DesktopSettings::default()
        },
        ..Settings::default()
    };
    hub.save_settings(&settings).unwrap();
    tokio::spawn(Desktop::new(hub.clone(), pasteboard).run());

    // A desktop without any of this. What is missing is said only once it is needed.
    until(&mut updates, "missing tray and shortcuts", |s| {
        s.desktop.no_tray && s.desktop.no_shortcuts
    })
    .await;
    assert!(!hub.snapshot().desktop.no_notifications);
    hub.set_imports(job(JobState::Waiting, Some(WaitFor::Space)));
    until(&mut updates, "missing notifications", |s| {
        s.desktop.no_notifications
    })
    .await;
    // What is switched off is not missing.
    settings.desktop = DesktopSettings {
        tray: false,
        notifications: false,
        shortcuts: false,
        ..settings.desktop
    };
    hub.save_settings(&settings).unwrap();
    until(&mut updates, "nothing missing", |s| {
        s.desktop == DesktopState::default()
    })
    .await;
    settings.desktop.tray = true;
    settings.desktop.notifications = true;
    hub.save_settings(&settings).unwrap();
    until(&mut updates, "missing tray", |s| s.desktop.no_tray).await;
    hub.set_imports(job(JobState::Running, None));

    // Now the desktop starts.
    let (items, mut registered) = unbounded_channel();
    let (bubbles, mut told) = unbounded_channel();
    let (bound, mut shortcuts) = unbounded_channel();
    let (closed, mut sessions_closed) = unbounded_channel();
    let app = Arc::new(Mutex::new(None));
    let refuses = Arc::new(AtomicBool::new(true));
    let path = "/org/freedesktop/portal/desktop";
    let portal = Portal {
        bound,
        closed,
        refuses: refuses.clone(),
    };
    let bus = zbus::connection::Builder::session()
        .serve_at("/StatusNotifierWatcher", Panel(items))
        .serve_at("/org/freedesktop/Notifications", Bubbles(bubbles, 0))
        .serve_at(path, Registry(app.clone()))
        .serve_at(path, portal)
        .name("org.kde.StatusNotifierWatcher")
        .name("org.freedesktop.Notifications")
        .name("org.freedesktop.portal.Desktop")
        .build()
        .await
        .unwrap();

    // The tray tells what goes on, and its menu reaches the service.
    let item = next(&mut registered, "the tray icon").await;
    until(&mut updates, "the tray to be back", |s| !s.desktop.no_tray).await;
    let tray = zbus::Proxy::new(&bus, item.clone(), "/StatusNotifierItem", ITEM)
        .await
        .unwrap();
    let title: String = tray.get_property("Title").await.unwrap();
    assert_eq!(title, "Orchard");
    let menu = zbus::Proxy::new(&bus, item.clone(), "/MenuBar", MENU)
        .await
        .unwrap();
    let layout = menu
        .call_method("GetLayout", &(0_i32, -1_i32, Vec::<String>::new()))
        .await
        .unwrap();
    let text = format!("{:?}", layout.body().deserialize::<zbus::Structure<'_>>());
    assert!(text.contains("Importing: 3 of 9 files"), "{text}");
    let private = private_item(&menu).await;
    menu.call_method("Event", &(private, "clicked", Variant::from(0_i32), 0_u32))
        .await
        .unwrap();
    until(&mut updates, "private mode", |s| {
        s.clipboard.private.is_some()
    })
    .await;

    // A wait is told, taken back once it is over, and not told again at once.
    let drive = || job(JobState::Waiting, Some(WaitFor::Drive));
    hub.set_imports(drive());
    let shown = next(&mut told, "the notification").await;
    let Bubble::Shown(1, title, _) = shown else {
        panic!("{shown:?}");
    };
    assert_eq!(title, "Import is waiting for its drive");
    hub.set_imports(job(JobState::Running, None));
    assert_eq!(next(&mut told, "its end").await, Bubble::Closed(1));
    hub.set_imports(drive());
    a_moment().await;
    hub.set_imports(job(JobState::Running, None));
    a_moment().await;
    assert!(told.try_recv().is_err());

    // A finished import is told once.
    hub.set_imports(job(JobState::Done, None));
    let shown = next(&mut told, "the notification").await;
    let (title, body) = ("Import complete", "9 files imported and verified.");
    assert_eq!(shown, Bubble::Shown(2, title.into(), body.into()));
    // A program that a file manager started has no other way to answer.
    tell_once("Ready", "<b>Mara").await.unwrap();
    let Bubble::Shown(3, title, body) = next(&mut told, "the answer").await else {
        panic!("nothing was told")
    };
    assert_eq!((title.as_str(), body.contains('<')), ("Ready", false));

    // Only the desktop itself can report a click, and only on what was shown.
    let stranger = zbus::Connection::session().await.unwrap();
    let click = async |from: &zbus::Connection, id: u32| {
        let name = "org.freedesktop.Notifications";
        let at = "/org/freedesktop/Notifications";
        from.emit_signal(None::<&str>, at, name, "ActionInvoked", &(id, "default"))
            .await
            .unwrap();
    };
    click(&stranger, 2).await;
    click(&bus, 99).await;
    a_moment().await;
    assert_eq!(window.times(), 0);
    click(&bus, 2).await;
    a_moment().await;
    assert_eq!(window.times(), 1);

    // Shortcuts are asked for only once they are wanted, and a refusal is an answer.
    assert!(shortcuts.try_recv().is_err());
    settings.desktop.shortcuts = true;
    settings.desktop.tray = false;
    hub.save_settings(&settings).unwrap();
    let (refused, names) = next(&mut shortcuts, "the shortcuts").await;
    assert_eq!(names, ["show-clipboard", "toggle-private-mode"]);
    assert_eq!(
        app.lock().unwrap().as_deref(),
        Some("local.orchard.Orchard")
    );
    assert_eq!(next(&mut sessions_closed, "its end").await, refused);
    until(&mut updates, "missing shortcuts", |s| {
        s.desktop.no_shortcuts
    })
    .await;
    refuses.store(false, Ordering::Relaxed);
    settings.desktop.shortcuts = false;
    hub.save_settings(&settings).unwrap();
    until(&mut updates, "nothing missing", |s| !s.desktop.no_shortcuts).await;
    settings.desktop.shortcuts = true;
    hub.save_settings(&settings).unwrap();
    let (session, _) = next(&mut shortcuts, "the shortcuts again").await;
    a_moment().await;

    // Only the present session counts, and one window a second is enough.
    let emitter = SignalEmitter::new(&bus, path).unwrap();
    let foreign = SignalEmitter::new(&stranger, path).unwrap();
    let press = async |from: &SignalEmitter<'_>, session: &str, name: &str| {
        let session = ObjectPath::try_from(session.to_owned()).unwrap();
        Portal::activated(from, session, name, 1, HashMap::new())
            .await
            .unwrap();
    };
    press(&emitter, &refused, "toggle-private-mode").await;
    press(&foreign, &session, "toggle-private-mode").await;
    a_moment().await;
    assert!(hub.snapshot().clipboard.private.is_some());
    tokio::time::sleep(Duration::from_secs(1)).await;
    for _ in 0..3 {
        press(&emitter, &session, "show-clipboard").await;
    }
    press(&emitter, &session, "toggle-private-mode").await;
    until(&mut updates, "the end of private mode", |s| {
        s.clipboard.private.is_none()
    })
    .await;
    a_moment().await;
    assert_eq!(window.times(), 2);

    // The desktop may end the session by itself.
    let details: HashMap<&str, Variant<'_>> = HashMap::new();
    let name = "org.freedesktop.portal.Session";
    bus.emit_signal(None::<&str>, session.as_str(), name, "Closed", &details)
        .await
        .unwrap();
    until(&mut updates, "the end of the shortcuts", |s| {
        s.desktop.no_shortcuts
    })
    .await;

    // Switched off, the desktop forgets the shortcuts.
    settings.desktop.shortcuts = false;
    hub.save_settings(&settings).unwrap();
    assert_eq!(next(&mut sessions_closed, "the end").await, session);

    // The tray left when it was not wanted any more, and comes back.
    let ask = ("org.kde.StatusNotifierItem", "Title");
    let get = "org.freedesktop.DBus.Properties";
    let gone = bus
        .call_method(
            Some(item.as_str()),
            "/StatusNotifierItem",
            Some(get),
            "Get",
            &ask,
        )
        .await;
    assert!(gone.is_err());
    until(&mut updates, "nothing missing", |s| {
        s.desktop == DesktopState::default()
    })
    .await;
    settings.desktop.tray = true;
    hub.save_settings(&settings).unwrap();
    next(&mut registered, "the tray icon again").await;
}

/// The identifier of the entry for private mode.
async fn private_item(menu: &zbus::Proxy<'_>) -> i32 {
    for id in 1..20_i32 {
        let label = menu
            .call_method("GetProperty", &(id, "label"))
            .await
            .ok()
            .and_then(|reply| reply.body().deserialize::<OwnedVariant>().ok())
            .and_then(|value| String::try_from(value).ok());
        if label.as_deref() == Some("Private mode") {
            return id;
        }
    }
    panic!("no entry for private mode");
}
