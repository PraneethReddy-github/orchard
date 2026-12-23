//! What a phone can do on this computer, against stand-ins on a private message bus.
//! Run by `tools/desktop/check`, never on the bus of a real session.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_core::device::{Battery, Facts, Reading, Trust};
use orchard_core::protocol::Snapshot;
use orchard_core::store::{Settings, Store};
use orchard_gateway::{Action, BackendError};
use orchard_service::away;
use orchard_service::controls::Controls;
use orchard_service::hub::{Hub, Timing};
use orchard_service::simulation::{Device, SimulatedBus};
use tokio::sync::watch;
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant, interface};

type Options = HashMap<String, OwnedVariant>;
type Said = Arc<Mutex<Vec<String>>>;

struct Saver {
    locked: Arc<AtomicBool>,
    /// Some desktops answer and do nothing.
    works: Arc<AtomicBool>,
}

#[interface(name = "org.freedesktop.ScreenSaver")]
impl Saver {
    fn get_active(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn lock(&self) {
        if self.works.load(Ordering::SeqCst) {
            self.locked.store(true, Ordering::SeqCst);
        }
    }
}

struct Player {
    name: &'static str,
    status: &'static str,
    said: Said,
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn pause(&self) {
        self.said
            .lock()
            .unwrap()
            .push(format!("{} pause", self.name));
    }

    fn next(&self) {
        self.said
            .lock()
            .unwrap()
            .push(format!("{} next", self.name));
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.status.into()
    }
}

struct Session(Said);

#[interface(name = "org.freedesktop.portal.Session")]
impl Session {
    fn close(&self) {
        self.0.lock().unwrap().push("closed".into());
    }
}

/// What the person answers in the desktop's own dialogs.
#[derive(Clone)]
struct Person(Arc<AtomicU32>);

/// Every answer of a portal arrives as a signal on a path the caller can foresee.
async fn answer(
    bus: &zbus::Connection,
    header: &zbus::message::Header<'_>,
    options: &Options,
    response: u32,
    results: HashMap<&str, Variant<'_>>,
) -> OwnedObjectPath {
    let path = format!(
        "/org/freedesktop/portal/desktop/request/{}/{}",
        caller(header),
        token(options, "handle_token")
    );
    let interface = "org.freedesktop.portal.Request";
    bus.emit_signal(
        None::<&str>,
        &*path,
        interface,
        "Response",
        &(response, results),
    )
    .await
    .unwrap();
    ObjectPath::try_from(path).unwrap().into()
}

fn caller(header: &zbus::message::Header<'_>) -> String {
    let sender = header.sender().unwrap().to_string();
    sender.trim_start_matches(':').replace('.', "_")
}

fn token(options: &Options, name: &str) -> String {
    String::try_from(options.get(name).unwrap().try_clone().unwrap()).unwrap()
}

struct Keys(Said, Person);

#[interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl Keys {
    async fn create_session(
        &self,
        options: Options,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> OwnedObjectPath {
        let path = format!(
            "/org/freedesktop/portal/desktop/session/{}/{}",
            caller(&header),
            token(&options, "session_handle_token")
        );
        let server = bus.object_server();
        server.at(&*path, Session(self.0.clone())).await.unwrap();
        let results = HashMap::from([("session_handle", Variant::from(path))]);
        answer(bus, &header, &options, 0, results).await
    }

    async fn select_devices(
        &self,
        _session: OwnedObjectPath,
        options: Options,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> OwnedObjectPath {
        // The keyboard and nothing else.
        let types = u32::try_from(options["types"].try_clone().unwrap()).unwrap();
        assert_eq!(types, 1);
        answer(bus, &header, &options, 0, HashMap::new()).await
    }

    async fn start(
        &self,
        _session: OwnedObjectPath,
        _window: String,
        options: Options,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> OwnedObjectPath {
        self.0.lock().unwrap().push("asked".into());
        let results = HashMap::from([("devices", Variant::from(1_u32))]);
        let said = self.1.0.load(Ordering::SeqCst);
        answer(bus, &header, &options, said, results).await
    }

    fn notify_keyboard_keysym(
        &self,
        _session: OwnedObjectPath,
        _options: Options,
        key: i32,
        state: u32,
    ) {
        self.0.lock().unwrap().push(format!("{key:x} {state}"));
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

struct Camera(PathBuf, Person);

#[interface(name = "org.freedesktop.portal.Screenshot")]
impl Camera {
    async fn screenshot(
        &self,
        _window: String,
        options: Options,
        #[zbus(connection)] bus: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> OwnedObjectPath {
        std::fs::write(&self.0, "picture").unwrap();
        let uri = format!("file://{}", self.0.display()).replace(' ', "%20");
        let results = HashMap::from([("uri", Variant::from(uri))]);
        let said = self.1.0.load(Ordering::SeqCst);
        answer(bus, &header, &options, said, results).await
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

fn why<T>(done: Result<T, BackendError>) -> &'static str {
    match done {
        Err(BackendError::Refused(why)) => why,
        Err(_) => "failed",
        Ok(_) => "nothing",
    }
}

async fn until(updates: &mut watch::Receiver<Snapshot>, what: &str, is: fn(&Snapshot) -> bool) {
    tokio::time::timeout(Duration::from_secs(12), updates.wait_for(is))
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"))
        .unwrap();
}

fn phone() -> Device {
    Device {
        udid: "cable".into(),
        trust: Trust::Trusted,
        facts: Facts {
            name: "Mara’s iPhone".into(),
            product_type: "iPhone17,1".into(),
            os_version: "26.1".into(),
            serial: Reading::Unavailable,
            battery: Battery {
                percent: Reading::Unavailable,
                charging: Reading::Unavailable,
                health_percent: Reading::Unavailable,
                cycles: Reading::Unavailable,
            },
            capacity_bytes: Reading::Unavailable,
            free_bytes: Reading::Unavailable,
        },
        answers: Vec::new(),
        delay_ms: 0,
        media: None,
        backup: None,
        apps: None,
        inspect: None,
        chunk_delay_ms: 0,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a private message bus, see tools/desktop/check"]
async fn a_phone_controls_only_what_the_desktop_and_the_person_allow() {
    assert!(
        Path::new("/run/.containerenv").exists(),
        "never on a real session"
    );
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
    let simulated = Arc::new(SimulatedBus::default());
    let hub = Hub::new(simulated.clone(), store, Timing::default(), true).unwrap();
    tokio::spawn(hub.clone().run());
    let (mixer, mixed) = (dir.path().join("mixer"), dir.path().join("mixed"));
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", mixed.display());
    std::fs::write(&mixer, script).unwrap();
    std::fs::set_permissions(&mixer, PermissionsExt::from_mode(0o755)).unwrap();
    let controls = Controls::new(hub.clone(), mixer);
    let may = || true;

    // A desktop that says nothing gets nothing done.
    assert!(why(controls.check_unlocked().await).contains("does not say"));
    let none = why(controls.act(Action::NextSlide, &may).await);
    assert!(none.contains("does not let"), "{none}");
    let none = why(controls.act(Action::Pause, &may).await);
    assert!(none.contains("Nothing plays"), "{none}");

    let said = Said::default();
    let person = Person(Arc::default());
    let (locked, works) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(true)),
    );
    let saver = Saver {
        locked: locked.clone(),
        works: works.clone(),
    };
    let picture = dir.path().join("Screen shot.png");
    let path = "/org/freedesktop/portal/desktop";
    let desk = zbus::connection::Builder::session()
        .serve_at("/org/freedesktop/ScreenSaver", saver)
        .serve_at(path, Keys(said.clone(), person.clone()))
        .serve_at(path, Camera(picture.clone(), person.clone()))
        .name("org.freedesktop.ScreenSaver")
        .name("org.freedesktop.portal.Desktop");
    let _desk = desk.build().await.unwrap();
    let mut players = Vec::new();
    for (name, status) in [("a", "Paused"), ("b", "Playing"), ("c", "Stopped")] {
        let player = Player {
            name,
            status,
            said: said.clone(),
        };
        let built = zbus::connection::Builder::session()
            .serve_at("/org/mpris/MediaPlayer2", player)
            .name(format!("org.mpris.MediaPlayer2.{name}"));
        players.push(built.build().await.unwrap());
    }

    assert_eq!(
        why(controls.check_unlocked().await),
        "The computer is locked."
    );
    locked.store(false, Ordering::SeqCst);
    assert!(controls.check_unlocked().await.is_ok());

    // The one that plays.
    assert_eq!(why(controls.act(Action::Pause, &may).await), "nothing");
    assert_eq!(why(controls.act(Action::NextTrack, &may).await), "nothing");
    assert_eq!(*said.lock().unwrap(), ["b pause", "b next"]);
    said.lock().unwrap().clear();
    for action in [Action::Louder, Action::Quieter, Action::Mute] {
        assert_eq!(why(controls.act(action, &may).await), "nothing");
    }
    assert_eq!(
        std::fs::read_to_string(&mixed).unwrap(),
        "set-volume -l 1.0 @DEFAULT_AUDIO_SINK@ 5%+\n\
         set-volume @DEFAULT_AUDIO_SINK@ 5%-\n\
         set-mute @DEFAULT_AUDIO_SINK@ toggle\n"
    );

    // Keys need the desktop's own permission, once until it is given back.
    person.0.store(1, Ordering::SeqCst);
    let no = why(controls.act(Action::NextSlide, &may).await);
    assert_eq!(no, "This was refused at the computer.");
    assert_eq!(*said.lock().unwrap(), ["asked", "closed"]);
    said.lock().unwrap().clear();
    person.0.store(0, Ordering::SeqCst);
    assert_eq!(why(controls.act(Action::NextSlide, &may).await), "nothing");
    assert_eq!(
        why(controls.act(Action::PreviousSlide, &may).await),
        "nothing"
    );
    let pressed = ["asked", "ff56 1", "ff56 0", "ff55 1", "ff55 0"];
    assert_eq!(*said.lock().unwrap(), pressed);
    said.lock().unwrap().clear();
    let late = why(controls.act(Action::NextSlide, &|| false).await);
    assert_eq!(late, "This was not allowed any more.");
    assert_eq!(*said.lock().unwrap(), ["closed"]);

    // A picture needs an answer here every time.
    let mut updates = hub.subscribe();
    for (accept, desktop, expected) in [
        (false, 0, "This was refused at the computer."),
        (true, 1, "The desktop did not allow the picture."),
        (true, 0, "nothing"),
    ] {
        person.0.store(desktop, Ordering::SeqCst);
        let own = controls.clone();
        let asking = tokio::spawn(async move { own.screenshot("p").await });
        until(&mut updates, "the question", |s| {
            s.handoff.question.is_some()
        })
        .await;
        let question = hub.snapshot().handoff.question.unwrap();
        assert!(controls.answer(question.id + 1, true).is_err());
        assert!(!picture.exists());
        controls.answer(question.id, accept).unwrap();
        let done = asking.await.unwrap();
        assert_eq!(
            done.as_ref().ok(),
            (expected == "nothing").then_some(&picture)
        );
        assert_eq!(why(done), expected);
        assert!(hub.snapshot().handoff.question.is_none());
        let _ = std::fs::remove_file(&picture);
    }

    // Unplugging one chosen device locks the screen after a while.
    let mut settings = Settings::default();
    settings.desktop.lock_with = Some("cable".into());
    settings.desktop.lock_after = 5;
    hub.save_settings(&settings).unwrap();
    tokio::spawn(away::run(hub.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    // It was never here, so it did not leave.
    assert!(hub.snapshot().handoff.locking.is_none());
    simulated.attach(phone());
    until(&mut updates, "the phone", |s| !s.connected.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    simulated.detach("cable");
    until(&mut updates, "the wait", |s| s.handoff.locking.is_some()).await;
    // It is back in time.
    simulated.attach(phone());
    until(&mut updates, "its end", |s| s.handoff.locking.is_none()).await;
    simulated.detach("cable");
    until(&mut updates, "the wait", |s| s.handoff.locking.is_some()).await;
    // Somebody says no.
    hub.change_handoff(|handoff| handoff.locking = None);
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(!locked.load(Ordering::SeqCst));
    simulated.attach(phone());
    until(&mut updates, "the phone", |s| !s.connected.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    simulated.detach("cable");
    until(&mut updates, "the wait", |s| s.handoff.locking.is_some()).await;
    until(&mut updates, "its end", |s| s.handoff.locking.is_none()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(locked.load(Ordering::SeqCst));
    // A desktop that does not lock is told about. Nothing here unlocks it.
    locked.store(false, Ordering::SeqCst);
    works.store(false, Ordering::SeqCst);
    simulated.attach(phone());
    until(&mut updates, "the phone", |s| !s.connected.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    simulated.detach("cable");
    until(&mut updates, "the failure", |s| {
        s.handoff.lock_problem.is_some()
    })
    .await;
}
