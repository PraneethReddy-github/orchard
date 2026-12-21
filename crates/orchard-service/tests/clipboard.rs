//! The clipboard history over an in-memory clipboard.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use orchard_clipboard::{Clipboard, ClipboardError, Content, Fake, Reason};
use orchard_core::protocol::{
    ClipboardAccess, ClipboardState, ClipboardStorage, ErrorCode, Snapshot,
};
use orchard_core::store::{ClipboardSettings, Settings, Store};
use orchard_service::hub::{Hub, Timing};
use orchard_service::pasteboard::Pasteboard;
use orchard_service::simulation::SimulatedBus;
use tokio::sync::watch;
use tokio::task::JoinSet;

struct Desk {
    fake: Fake,
    /// Whether the display answers.
    display: Arc<AtomicBool>,
    store: Arc<Mutex<Store>>,
    pasteboard: Arc<Pasteboard>,
    updates: watch::Receiver<Snapshot>,
    dir: tempfile::TempDir,
    _tasks: JoinSet<()>,
}

impl Desk {
    fn start(settings: ClipboardSettings) -> Self {
        Self::over(settings, tempfile::tempdir().unwrap(), true)
    }

    fn over(clipboard: ClipboardSettings, dir: tempfile::TempDir, display: bool) -> Self {
        let store = Store::open(&dir.path().join("orchard.db")).unwrap();
        let settings = Settings {
            clipboard,
            ..Settings::default()
        };
        store.save_settings(&settings).unwrap();
        let store = Arc::new(Mutex::new(store));
        let bus = Arc::new(SimulatedBus::default());
        let hub = Hub::new(bus, store.clone(), Timing::default(), true).unwrap();
        let fake = Fake::new();
        let display = Arc::new(AtomicBool::new(display));
        let (screen, on) = (fake.clone(), display.clone());
        let open = move || {
            if on.load(Ordering::Relaxed) {
                Ok(Arc::new(screen.clone()) as Arc<dyn Clipboard>)
            } else {
                Err(ClipboardError::Unavailable(Reason::NoDataControl))
            }
        };
        let file = dir.path().join("clips.db");
        let updates = hub.subscribe();
        let pasteboard = Pasteboard::new(hub, store.clone(), file, Box::new(open)).unwrap();
        let mut tasks = JoinSet::new();
        tasks.spawn(pasteboard.clone().run());
        Self {
            fake,
            display,
            store,
            pasteboard,
            updates,
            dir,
            _tasks: tasks,
        }
    }

    async fn until(&mut self, wanted: impl Fn(&ClipboardState) -> bool) {
        let found = self.updates.wait_for(|s| wanted(&s.clipboard));
        tokio::time::timeout(Duration::from_secs(10), found)
            .await
            .expect("the expected state never arrived")
            .unwrap();
    }

    /// The watcher starts a moment after the state says that access works.
    async fn copy_until_kept(&mut self, text: &str) {
        self.keep(&Content::Text(text.into())).await;
    }

    async fn keep(&mut self, content: &Content) {
        let before = self.updates.borrow().clipboard.revision;
        for _ in 0..200 {
            self.fake.copy_external(content, false).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            if self.updates.borrow().clipboard.revision != before {
                return;
            }
        }
        panic!("nothing was kept");
    }

    fn copy(&self, text: &str) {
        let content = Content::Text(text.into());
        self.fake.copy_external(&content, false).unwrap();
    }

    fn list(&self) -> Vec<String> {
        let page = self.pasteboard.page("", 0, 100).unwrap();
        page.into_iter().map(|c| c.preview).collect()
    }

    fn change(&self, change: impl FnOnce(&mut ClipboardSettings)) {
        {
            let store = self.store.lock().unwrap();
            let mut settings = store.settings().unwrap();
            change(&mut settings.clipboard);
            store.save_settings(&settings).unwrap();
        }
        self.pasteboard.configure().unwrap();
    }

    fn file(&self) -> PathBuf {
        self.dir.path().join("clips.db")
    }
}

fn on() -> ClipboardSettings {
    ClipboardSettings {
        history: true,
        ..ClipboardSettings::default()
    }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_read_until_the_history_is_wanted() {
    let mut desk = Desk::start(ClipboardSettings::default());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy("before");
    settle().await;
    assert!(desk.list().is_empty());
    desk.change(|c| c.history = true);
    desk.copy_until_kept("after").await;
    assert_eq!(desk.list(), ["after"]);
    // Turning it off removes what was kept.
    desk.change(|c| c.history = false);
    assert!(desk.list().is_empty());
    desk.copy("off again");
    settle().await;
    assert!(desk.list().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_and_everything_in_private_mode_are_left_out() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy_until_kept("first").await;
    let secret = Content::Text("hunter2".into());
    desk.fake.copy_external(&secret, true).unwrap();
    settle().await;
    desk.pasteboard.set_private(true, None).unwrap();
    desk.until(|c| c.private.is_some()).await;
    desk.copy("private");
    settle().await;
    assert_eq!(desk.list(), ["first"]);
    desk.pasteboard.set_private(false, None).unwrap();
    desk.copy_until_kept("last").await;
    assert_eq!(desk.list(), ["last", "first"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn private_mode_survives_a_restart_and_ends_by_itself() {
    let desk = Desk::start(on());
    desk.pasteboard.set_private(true, Some(60)).unwrap();
    let Desk { dir, .. } = desk;
    let mut desk = Desk::over(on(), dir, true);
    desk.until(|c| c.private.is_some_and(|p| p.until.is_some()))
        .await;
    desk.pasteboard.set_private(true, Some(0)).unwrap();
    desk.until(|c| c.private.is_none()).await;
    let stored = desk.store.lock().unwrap().value("clipboard_private");
    assert_eq!(
        stored.unwrap(),
        Some(None::<orchard_core::protocol::Private>)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_can_be_copied_again_without_a_loop() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy_until_kept("one").await;
    desk.copy_until_kept("two").await;
    let one = desk.pasteboard.page("one", 0, 1).unwrap()[0].id;
    desk.pasteboard.copy(one).unwrap();
    settle().await;
    let now = desk.fake.read(1000).unwrap().unwrap();
    assert!(now.content == Content::Text("one".into()));
    assert_eq!(desk.list(), ["one", "two"]);
    assert_eq!(
        desk.pasteboard.copy(999).unwrap_err().code,
        ErrorCode::UnknownClip
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_display_is_found_again() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy_until_kept("one").await;
    desk.fake.disconnect();
    desk.copy_until_kept("two").await;
    assert_eq!(desk.list(), ["two", "one"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_access_text_can_still_be_pasted_by_hand() {
    let mut desk = Desk::over(on(), tempfile::tempdir().unwrap(), false);
    desk.until(|c| matches!(c.access, ClipboardAccess::Unavailable { .. }))
        .await;
    desk.pasteboard.add_text("by hand".into()).unwrap();
    let id = desk.pasteboard.page("", 0, 1).unwrap()[0].id;
    assert_eq!(desk.pasteboard.text(id).unwrap(), "by hand");
    assert_eq!(
        desk.pasteboard.copy(id).unwrap_err().code,
        ErrorCode::ClipboardUnavailable
    );
    desk.display.store(true, Ordering::Relaxed);
    desk.change(|c| c.days = 8);
    desk.until(|c| c.access == ClipboardAccess::Full).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_history_is_on_disk_only_while_that_is_wanted() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy_until_kept("kept").await;
    assert!(!desk.file().exists());
    desk.change(|c| c.persist = true);
    assert!(desk.file().exists());
    let settings = ClipboardSettings {
        persist: true,
        ..on()
    };
    let Desk { dir, .. } = desk;
    let desk = Desk::over(settings, dir, true);
    assert_eq!(desk.list(), ["kept"]);
    desk.change(|c| c.persist = false);
    assert!(!desk.file().exists());
    assert_eq!(desk.list(), ["kept"]);
}

/// Makes every write of a setting fail, as a full disk would.
fn break_store(desk: &Desk, broken: bool) {
    let db = rusqlite::Connection::open(desk.dir.path().join("orchard.db")).unwrap();
    let statements = if broken {
        "CREATE TRIGGER broken_new BEFORE INSERT ON setting BEGIN SELECT RAISE(ABORT, 'disk full'); END;
         CREATE TRIGGER broken_old BEFORE UPDATE ON setting BEGIN SELECT RAISE(ABORT, 'disk full'); END;"
    } else {
        "DROP TRIGGER broken_new; DROP TRIGGER broken_old;"
    };
    db.execute_batch(statements).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn private_mode_starts_before_it_is_stored_and_ends_only_once_it_is() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    break_store(&desk, true);
    let error = desk.pasteboard.set_private(true, None).unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    // It stays on, and nothing is read meanwhile.
    desk.until(|c| c.private.is_some()).await;
    desk.copy("while private");
    settle().await;
    assert!(desk.list().is_empty());
    assert!(desk.pasteboard.set_private(false, None).is_err());
    assert!(desk.updates.borrow().clipboard.private.is_some());
    break_store(&desk, false);
    desk.pasteboard.set_private(false, None).unwrap();
    desk.until(|c| c.private.is_none()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_the_history_off_removes_everything_pinned_entries_too() {
    let settings = ClipboardSettings {
        persist: true,
        ..on()
    };
    let mut desk = Desk::start(settings);
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy_until_kept("remarkable-needle").await;
    let id = desk.pasteboard.page("", 0, 1).unwrap()[0].id;
    desk.pasteboard.pin(id, true).unwrap();
    desk.change(|c| c.history = false);
    assert!(desk.list().is_empty());
    let state = desk.updates.borrow().clipboard.clone();
    assert_eq!((state.entries, state.pinned), (0, 0));
    let raw = std::fs::read(desk.file()).unwrap();
    assert!(!raw.windows(17).any(|w| w == b"remarkable-needle"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_file_goes_with_its_journal_files_when_it_is_not_wanted() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    desk.copy_until_kept("kept").await;
    desk.change(|c| c.persist = true);
    assert!(desk.file().exists());
    desk.change(|c| c.persist = false);
    assert!(!desk.file().exists());
    // What an earlier run left behind does not survive a start without the file.
    let beside = |suffix: &str| desk.dir.path().join(format!("clips.db{suffix}"));
    let leftovers = ["", "-journal", "-wal", "-shm"].map(beside);
    for file in &leftovers {
        std::fs::write(file, b"left over").unwrap();
    }
    let Desk { dir, .. } = desk;
    let _desk = Desk::over(on(), dir, true);
    assert!(leftovers.iter().all(|file| !file.exists()), "{leftovers:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_file_that_cannot_be_used_is_reported_and_never_claimed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("clips.db"),
        b"not a database, however long it is".repeat(40),
    )
    .unwrap();
    let settings = ClipboardSettings {
        persist: true,
        ..on()
    };
    let mut desk = Desk::over(settings, dir, true);
    desk.until(|c| c.storage == ClipboardStorage::Failed).await;
    desk.pasteboard.add_text("only in memory".into()).unwrap();
    assert_eq!(desk.list(), ["only in memory"]);

    // Moving to a file that cannot be made undoes the setting.
    let desk = Desk::start(on());
    std::fs::create_dir(desk.file()).unwrap();
    {
        let store = desk.store.lock().unwrap();
        let mut settings = store.settings().unwrap();
        settings.clipboard.persist = true;
        store.save_settings(&settings).unwrap();
    }
    assert!(desk.pasteboard.configure().is_err());
    assert!(
        !desk
            .store
            .lock()
            .unwrap()
            .settings()
            .unwrap()
            .clipboard
            .persist
    );
    assert_eq!(
        desk.updates.borrow().clipboard.storage,
        ClipboardStorage::Memory
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_beyond_the_limits_is_added_or_shown() {
    let desk = Desk::start(on());
    for number in 0..5 {
        desk.pasteboard.add_text(number.to_string()).unwrap();
    }
    desk.change(|c| c.items = 3);
    assert_eq!(desk.list(), ["4", "3", "2"]);
    desk.pasteboard.add_text("5".into()).unwrap();
    assert_eq!(desk.list(), ["5", "4", "3"]);
    let oldest = desk.pasteboard.page("3", 0, 1).unwrap()[0].id;
    desk.change(|c| c.items = 2);
    assert_eq!(
        desk.pasteboard.copy(oldest).unwrap_err().code,
        ErrorCode::UnknownClip
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copied_picture_is_shrunk_once_and_served_from_the_entry() {
    let mut desk = Desk::start(on());
    desk.until(|c| c.access == ClipboardAccess::Full).await;
    let mut jpeg = Vec::new();
    image::DynamicImage::new_rgb8(1000, 600)
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    // What is no picture is not kept.
    let nonsense = Content::Image {
        mime: "image/jpeg".into(),
        bytes: b"no picture".to_vec(),
    };
    desk.fake.copy_external(&nonsense, false).unwrap();
    settle().await;
    assert!(desk.list().is_empty());
    let picture = Content::Image {
        mime: "image/jpeg".into(),
        bytes: jpeg,
    };
    desk.keep(&picture).await;
    let id = desk.pasteboard.page("", 0, 1).unwrap()[0].id;
    let small = desk.pasteboard.picture(id).unwrap();
    let small = base64::prelude::BASE64_STANDARD.decode(small).unwrap();
    assert_eq!(image::load_from_memory(&small).unwrap().width(), 320);
}
