//! The tray icon, notifications, global shortcuts and the start with the session.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
use ashpd::desktop::{CreateSessionOptions, ResponseError, Session};
use ashpd::zbus;
use futures::StreamExt;
use ksni::TrayMethods;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use orchard_core::product;
use orchard_core::protocol::Snapshot;
use orchard_core::store::{DesktopSettings, JobState, JobSummary, WaitFor};
use tokio::sync::{mpsc, watch};
use zbus::Variant;

use crate::hub::Hub;
use crate::pasteboard::Pasteboard;

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
/// Until a missing desktop service is tried again.
const RETRY: Duration = Duration::from_secs(60);
/// A drive with a loose plug must not cause a notification each time.
const QUIET: Duration = Duration::from_secs(600);
/// A key that is held down must not open a window for each repetition.
const BETWEEN_WINDOWS: Duration = Duration::from_secs(1);

const SHOW_CLIPBOARD: &str = "show-clipboard";
const TOGGLE_PRIVATE: &str = "toggle-private-mode";

/// What the desktop reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Open(Page),
    TogglePrivate,
    /// Whether a part of the desktop is missing although it is wanted.
    Missing(Part, bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Tray,
    Notifications,
    Shortcuts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Last,
    Clipboard,
}

pub struct Desktop {
    hub: Arc<Hub>,
    pasteboard: Arc<Pasteboard>,
    settings: watch::Receiver<DesktopSettings>,
}

impl Desktop {
    pub fn new(hub: Arc<Hub>, pasteboard: Arc<Pasteboard>) -> Self {
        let settings = hub.desktop_settings();
        Self {
            hub,
            pasteboard,
            settings,
        }
    }

    /// Runs until the service ends.
    pub async fn run(self) {
        let (tell, mut events) = mpsc::unbounded_channel();
        let tray = show_tray(self.hub.subscribe(), self.settings.clone(), tell.clone());
        let notices = tell_news(self.hub.subscribe(), self.settings.clone(), tell.clone());
        let shortcuts = follow_shortcuts(self.settings.clone(), tell);
        let answer = async {
            let mut opened: Option<Instant> = None;
            while let Some(event) = events.recv().await {
                if matches!(event, Event::Open(_)) {
                    if opened.is_some_and(|at| at.elapsed() < BETWEEN_WINDOWS) {
                        continue;
                    }
                    opened = Some(Instant::now());
                }
                self.handle(event);
            }
        };
        tokio::join!(tray, notices, shortcuts, answer);
    }

    fn handle(&self, event: Event) {
        match event {
            Event::Open(page) => open_window(page),
            Event::Missing(part, missing) => self.hub.set_desktop(|desktop| match part {
                Part::Tray => desktop.no_tray = missing,
                Part::Notifications => desktop.no_notifications = missing,
                Part::Shortcuts => desktop.no_shortcuts = missing,
            }),
            Event::TogglePrivate => {
                let (pasteboard, on) = (self.pasteboard.clone(), self.is_private());
                tokio::task::spawn_blocking(move || {
                    if let Err(error) = pasteboard.set_private(!on, None) {
                        tracing::error!(%error, "could not change private mode");
                    }
                });
            }
        }
    }

    fn is_private(&self) -> bool {
        self.hub.snapshot().clipboard.private.is_some()
    }
}

fn open_window(page: Page) {
    let program = std::env::current_exe().map(|own| own.with_file_name("orchard-desktop"));
    let started = program.and_then(|program| {
        let mut command = tokio::process::Command::new(program);
        if page == Page::Clipboard {
            command.args(["--page", "clipboard"]);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
    });
    match started {
        // Waited for, so that it leaves no zombie behind.
        Ok(mut child) => drop(tokio::spawn(async move { child.wait().await })),
        Err(error) => tracing::error!(%error, "could not open the window"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Tray {
    status: String,
    private: bool,
    tell: Teller,
}

#[derive(Debug, Clone)]
struct Teller(mpsc::UnboundedSender<Event>);

impl PartialEq for Teller {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Teller {}

impl Tray {
    fn new(snapshot: &Snapshot, tell: mpsc::UnboundedSender<Event>) -> Self {
        Self {
            status: status(snapshot),
            private: snapshot.clipboard.private.is_some(),
            tell: Teller(tell),
        }
    }

    fn report(&self, event: Event) {
        let _ = self.tell.0.send(event);
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        product::APP_ID.into()
    }

    fn title(&self) -> String {
        product::NAME.into()
    }

    fn icon_name(&self) -> String {
        product::APP_ID.into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: product::NAME.into(),
            description: self.status.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _: i32, _: i32) {
        self.report(Event::Open(Page::Last));
    }

    fn watcher_online(&self) {
        self.report(Event::Missing(Part::Tray, false));
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.report(Event::Missing(Part::Tray, true));
        // It may come back, or start later than this service.
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, event: Event| {
            MenuItem::from(StandardItem {
                label: label.into(),
                activate: Box::new(move |tray: &mut Self| tray.report(event)),
                ..Default::default()
            })
        };
        vec![
            StandardItem {
                label: self.status.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item("Open Orchard", Event::Open(Page::Last)),
            item("Clipboard history", Event::Open(Page::Clipboard)),
            CheckmarkItem {
                label: "Private mode".into(),
                checked: self.private,
                activate: Box::new(|tray: &mut Self| tray.report(Event::TogglePrivate)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// One line about what goes on.
fn status(snapshot: &Snapshot) -> String {
    let running = snapshot
        .imports
        .jobs
        .iter()
        .find(|j| j.state == JobState::Running);
    if let Some(job) = running {
        return format!(
            "Importing: {} of {} files",
            job.settled_files.min(job.files),
            job.files
        );
    }
    let mut names = snapshot
        .connected
        .iter()
        .filter_map(|d| d.facts.as_ref().map(|f| f.name.as_str()));
    match (names.next(), snapshot.connected.len()) {
        (_, 0) => "No device connected".into(),
        (Some(name), 1) => format!("{name} is connected"),
        (_, 1) => "One device is connected".into(),
        (_, count) => format!("{count} devices are connected"),
    }
}

async fn show_tray(
    mut snapshots: watch::Receiver<Snapshot>,
    mut settings: watch::Receiver<DesktopSettings>,
    tell: mpsc::UnboundedSender<Event>,
) {
    let mut shown: Option<(ksni::Handle<Tray>, Tray)> = None;
    let mut has_failed = false;
    loop {
        let wanted = settings.borrow_and_update().tray;
        let next = Tray::new(&snapshots.borrow_and_update(), tell.clone());
        let mut lost = false;
        match &mut shown {
            Some((handle, _)) if !wanted => {
                handle.shutdown().await;
                shown = None;
                let _ = tell.send(Event::Missing(Part::Tray, false));
            }
            // Progress arrives several times a second, and most of it looks the same here.
            Some((_, before)) if *before == next => {}
            Some((handle, before)) => {
                let now = next.clone();
                lost = handle.update(|tray| *tray = now).await.is_none();
                *before = next;
            }
            None if wanted => {
                // The panel may start after this service, or be restarted. If it is
                // missing, the tray itself says so while it starts.
                let _ = tell.send(Event::Missing(Part::Tray, false));
                match next.clone().assume_sni_available(true).spawn().await {
                    Ok(handle) => shown = Some((handle, next)),
                    Err(error) => {
                        tracing::info!(%error, "there is no tray");
                        let _ = tell.send(Event::Missing(Part::Tray, true));
                        has_failed = true;
                        lost = true;
                    }
                }
            }
            None if has_failed => {
                has_failed = false;
                let _ = tell.send(Event::Missing(Part::Tray, false));
            }
            None => {}
        }
        if lost {
            shown = None;
            tokio::select! {
                () = tokio::time::sleep(RETRY) => {}
                Ok(()) = settings.changed() => {}
            }
            continue;
        }
        tokio::select! {
            Ok(()) = snapshots.changed() => {}
            Ok(()) = settings.changed() => {}
            else => return,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Notice {
    title: &'static str,
    body: String,
    /// Stays until it is dismissed.
    important: bool,
    /// About a wait, so it is taken back once that is over.
    waits: bool,
}

/// What a job in this state is worth telling.
fn notice_for(job: &JobSummary) -> Option<Notice> {
    let wait = |title, body: &str| Notice {
        title,
        body: body.into(),
        important: true,
        waits: true,
    };
    match (job.state, job.waiting_for) {
        (JobState::Done, _) => Some(Notice {
            title: "Import complete",
            body: format!("{} files imported and verified.", job.imported),
            important: false,
            waits: false,
        }),
        (JobState::Incomplete, _) => Some(Notice {
            title: "Import finished, some files are missing",
            body: format!(
                "{} files imported, {} could not be read.",
                job.imported, job.failed
            ),
            important: true,
            waits: false,
        }),
        (JobState::Waiting, Some(WaitFor::Drive | WaitFor::RightDrive)) => Some(wait(
            "Import is waiting for its drive",
            "It continues by itself once the drive is connected.",
        )),
        (JobState::Waiting, Some(WaitFor::Space)) => Some(wait(
            "Import is waiting for free space",
            "The drive is full. It continues by itself once there is room.",
        )),
        (JobState::Waiting, Some(WaitFor::Unlock)) => Some(wait(
            "Unlock the device to continue the import",
            "It continues by itself after that.",
        )),
        _ => None,
    }
}

/// What is worth an interruption between two states of the same imports, by job.
fn news(before: &[JobSummary], after: &[JobSummary]) -> Vec<(i64, Notice)> {
    let changed = after.iter().filter(|job| {
        let old = before.iter().find(|old| old.id == job.id);
        old.is_some_and(|old| old.state != job.state || old.waiting_for != job.waiting_for)
    });
    changed
        .filter_map(|job| Some((job.id, notice_for(job)?)))
        .collect()
}

/// When each job last told about each wait.
#[derive(Default)]
struct Told(HashMap<(i64, &'static str), Instant>);

impl Told {
    /// The same wait of the same job is told again only after a while. Until when to hold
    /// it back, if it is too early.
    fn too_early(&self, job: i64, notice: &Notice, now: Instant) -> Option<Instant> {
        let last = self.0.get(&(job, notice.title))?;
        Some(*last + QUIET).filter(|due| notice.waits && *due > now)
    }

    fn note(&mut self, job: i64, notice: &Notice, now: Instant) {
        self.0.insert((job, notice.title), now);
    }
}

async fn tell_news(
    mut snapshots: watch::Receiver<Snapshot>,
    mut settings: watch::Receiver<DesktopSettings>,
    tell: mpsc::UnboundedSender<Event>,
) {
    let mut before = snapshots.borrow_and_update().imports.jobs.clone();
    let mut told = Told::default();
    // Waits that were held back, by job, with the time to tell them if they still last.
    let mut late: HashMap<i64, Instant> = HashMap::new();
    let mut bubbles: Option<Bubbles> = None;
    loop {
        let clicked = async {
            match &mut bubbles {
                Some(bubbles) => bubbles.clicked().await,
                None => std::future::pending().await,
            }
        };
        let next_late = late.values().min().copied();
        let is_late = async {
            match next_late {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = is_late => {}
            () = clicked => {
                let _ = tell.send(Event::Open(Page::Last));
                continue;
            }
            changed = settings.changed() => {
                if changed.is_err() {
                    return;
                }
                if !settings.borrow_and_update().notifications {
                    let _ = tell.send(Event::Missing(Part::Notifications, false));
                }
                continue;
            }
            changed = snapshots.changed() => if changed.is_err() {
                return;
            },
        }
        let after = snapshots.borrow_and_update().imports.jobs.clone();
        let mut notices = news(&before, &after);
        before = after;
        let now = Instant::now();
        late.retain(|id, at| {
            let job = before.iter().find(|job| job.id == *id);
            let Some(notice) = job.and_then(notice_for).filter(|n| n.waits) else {
                return false;
            };
            let is_due = *at <= now;
            if is_due && notices.iter().all(|(job, _)| job != id) {
                notices.push((*id, notice));
            }
            !is_due
        });
        if let Some(bubbles) = &mut bubbles {
            bubbles.take_back(&before).await;
        }
        if !settings.borrow().notifications {
            continue;
        }
        for (job, notice) in notices {
            if bubbles.as_ref().is_some_and(|b| b.still_says(job, &notice)) {
                continue;
            }
            if let Some(due) = told.too_early(job, &notice, now) {
                late.insert(job, due);
                continue;
            }
            let shown = async {
                if bubbles.is_none() {
                    bubbles = Some(Bubbles::connect().await?);
                }
                match &mut bubbles {
                    Some(bubbles) => bubbles.show(job, &notice).await,
                    None => Ok(()),
                }
            }
            .await;
            match &shown {
                Ok(()) => told.note(job, &notice, now),
                Err(error) => {
                    tracing::info!(%error, "a notification could not be shown");
                    bubbles = None;
                }
            }
            let _ = tell.send(Event::Missing(Part::Notifications, shown.is_err()));
        }
    }
}

/// The desktop's notifications, over one connection.
struct Bubbles {
    bus: zbus::Connection,
    /// Only what the present owner of the name sends arrives here.
    clicks: zbus::proxy::SignalStream<'static>,
    /// The program that shows them. Another one, after a restart, counts from the start.
    owner: Option<String>,
    /// The desktop tells every program about every click.
    shown: HashSet<u32>,
    /// By job.
    waits: HashMap<i64, (u32, &'static str)>,
}

impl Bubbles {
    async fn connect() -> zbus::Result<Self> {
        let bus = zbus::Connection::session().await?;
        let proxy =
            zbus::Proxy::new(&bus, NOTIFICATIONS, NOTIFICATIONS_PATH, NOTIFICATIONS).await?;
        let clicks = proxy.receive_signal("ActionInvoked").await?;
        Ok(Self {
            bus,
            clicks,
            owner: None,
            shown: HashSet::new(),
            waits: HashMap::new(),
        })
    }

    /// Resolves with the next click on a notification of this service.
    async fn clicked(&mut self) {
        while let Some(click) = self.clicks.next().await {
            if sender_of(&click) != self.owner {
                continue;
            }
            let action = click.body().deserialize::<(u32, String)>();
            if action.is_ok_and(|(id, _)| self.shown.remove(&id)) {
                return;
            }
        }
        // The connection is gone. The next notification notices that.
        std::future::pending().await
    }

    async fn show(&mut self, job: i64, notice: &Notice) -> zbus::Result<()> {
        let hints = HashMap::from([
            ("desktop-entry", Variant::from(product::APP_ID)),
            ("urgency", Variant::from(1_u8)),
        ]);
        let reply = self
            .call(
                NOTIFICATIONS,
                "Notify",
                &(
                    product::NAME,
                    0_u32,
                    product::APP_ID,
                    notice.title,
                    notice.body.as_str(),
                    // The first one belongs to a click on the notification itself.
                    ["default", "Open", product::APP_ID, "Open Orchard"].as_slice(),
                    hints,
                    if notice.important { 0 } else { -1_i32 },
                ),
            )
            .await?;
        let id = reply.body().deserialize()?;
        let owner = sender_of(&reply);
        if owner != self.owner {
            self.shown.clear();
            self.waits.clear();
            self.owner = owner;
        }
        self.shown.insert(id);
        if notice.waits {
            self.waits.insert(job, (id, notice.title));
        }
        Ok(())
    }

    fn still_says(&self, job: i64, notice: &Notice) -> bool {
        self.waits
            .get(&job)
            .is_some_and(|(_, title)| *title == notice.title)
    }

    /// Closes what was said about waits that are over.
    async fn take_back(&mut self, jobs: &[JobSummary]) {
        let title_now = |id: &i64| {
            let job = jobs.iter().find(|job| job.id == *id)?;
            notice_for(job).map(|notice| notice.title)
        };
        let over: Vec<u32> = self
            .waits
            .extract_if(|job, (_, title)| title_now(job) != Some(*title))
            .map(|(_, (id, _))| id)
            .collect();
        for id in over {
            self.shown.remove(&id);
            if let Some(owner) = &self.owner {
                // The person may have closed it already.
                let _ = self.call(owner, "CloseNotification", &id).await;
            }
        }
    }

    async fn call(
        &self,
        to: &str,
        method: &str,
        body: &(impl serde::Serialize + zbus::wire::DynamicType),
    ) -> zbus::Result<zbus::Message> {
        let interface = Some(NOTIFICATIONS);
        self.bus
            .call_method(Some(to), NOTIFICATIONS_PATH, interface, method, body)
            .await
    }
}

fn sender_of(message: &zbus::Message) -> Option<String> {
    message.header().sender().map(ToString::to_string)
}

/// Shortcuts belong to the desktop. The person confirms and changes them there.
async fn follow_shortcuts(
    mut settings: watch::Receiver<DesktopSettings>,
    tell: mpsc::UnboundedSender<Event>,
) {
    let mut is_registered = false;
    loop {
        if settings.wait_for(|s| s.shortcuts).await.is_err() {
            return;
        }
        let mut session = None;
        let ended = tokio::select! {
            ended = listen_for_shortcuts(&tell, &mut is_registered, &mut session) => Some(ended),
            _ = settings.wait_for(|s| !s.shortcuts) => None,
        };
        if let Some(session) = session {
            // Otherwise the desktop keeps the shortcuts of every attempt.
            let _ = session.close().await;
        }
        if let Some(ended) = ended {
            let _ = tell.send(Event::Missing(Part::Shortcuts, true));
            let is_refused = matches!(ended, Err(ashpd::Error::Response(ResponseError::Cancelled)));
            if let Err(error) = ended {
                tracing::info!(%error, "global shortcuts are not available");
            }
            let retry = async {
                if is_refused {
                    // The person said no, and is asked again only after changing the setting.
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(RETRY).await;
            };
            tokio::select! {
                () = retry => continue,
                off = settings.wait_for(|s| !s.shortcuts) => if off.is_err() {
                    return;
                },
            }
        }
        let _ = tell.send(Event::Missing(Part::Shortcuts, false));
    }
}

async fn listen_for_shortcuts(
    tell: &mpsc::UnboundedSender<Event>,
    is_registered: &mut bool,
    kept: &mut Option<Session<GlobalShortcuts>>,
) -> ashpd::Result<()> {
    // Without this the desktop cannot tell whose shortcuts these are. It refuses to hear
    // it twice, but has to hear it again after its own restart.
    match ashpd::register_host_app(product::APP_ID.parse()?).await {
        Err(error) if !*is_registered => return Err(error),
        _ => *is_registered = true,
    }
    let portal = GlobalShortcuts::new().await?;
    let session = kept.insert(
        portal
            .create_session(CreateSessionOptions::default())
            .await?,
    );
    // The library tells the session's name only this way.
    let own = serde_json::to_value(&*session).ok();
    let own = own
        .as_ref()
        .and_then(|name| name.as_str())
        .map(str::to_owned);
    let mut pressed = portal.receive_activated().await?;
    let shortcuts = [
        NewShortcut::new(SHOW_CLIPBOARD, "Show the clipboard history")
            .preferred_trigger("CTRL+LOGO+v"),
        NewShortcut::new(TOGGLE_PRIVATE, "Turn private mode on or off")
            .preferred_trigger("CTRL+LOGO+p"),
    ];
    portal
        .bind_shortcuts(session, &shortcuts, None, BindShortcutsOptions::default())
        .await?
        .response()?;
    let _ = tell.send(Event::Missing(Part::Shortcuts, false));
    // The desktop ends the session, or is restarted and knows nothing of it.
    let mut restarted = portal.receive_owner_changed().await?;
    let mut closed = std::pin::pin!(session.receive_closed().await?);
    loop {
        let shortcut = tokio::select! {
            Some(shortcut) = pressed.next() => shortcut,
            _ = restarted.next() => return Ok(()),
            _ = closed.next() => return Ok(()),
            else => return Ok(()),
        };
        // Late signals of an earlier session of this program are possible.
        if own.as_ref() != Some(&shortcut.session_handle().to_string()) {
            continue;
        }
        let event = match shortcut.shortcut_id() {
            SHOW_CLIPBOARD => Event::Open(Page::Clipboard),
            TOGGLE_PRIVATE => Event::TogglePrivate,
            _ => continue,
        };
        let _ = tell.send(event);
    }
}

/// Marks an entry as made by this program, so that nobody else's is ever changed.
const MANAGED: &str = "X-Orchard-Managed=true";

/// Adds or removes the entry that starts the service with the session.
pub fn start_with_session(folder: &Path, on: bool) -> io::Result<()> {
    let entry = entry_in(folder);
    let own = own_entry(&entry)?;
    if !on {
        return match own {
            Some(_) => std::fs::remove_file(entry),
            None => Ok(()),
        };
    }
    if own.is_none() && entry.symlink_metadata().is_ok() {
        return Err(io::Error::other(format!(
            "{} was not made by {}",
            entry.display(),
            product::NAME
        )));
    }
    std::fs::create_dir_all(folder)?;
    let text = format!(
        "[Desktop Entry]\nType=Application\nName={}\n{}\nIcon={}\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n{MANAGED}\n",
        product::NAME,
        exec_line()?,
        product::APP_ID,
    );
    replace(&entry, &text)
}

/// The program may have moved since the entry was made. Whatever else the person or the
/// desktop changed in it stays.
pub fn refresh_session_entry(folder: &Path) -> io::Result<()> {
    let entry = entry_in(folder);
    let Some(old) = own_entry(&entry)? else {
        return Ok(());
    };
    let exec = exec_line()?;
    let lines = old.lines().map(|line| {
        if line.starts_with("Exec=") {
            exec.as_str()
        } else {
            line
        }
    });
    let new = lines.collect::<Vec<_>>().join("\n") + "\n";
    if new == old {
        return Ok(());
    }
    replace(&entry, &new)
}

fn entry_in(folder: &Path) -> PathBuf {
    folder.join(format!("{}.service.desktop", product::APP_ID))
}

/// The text of an entry that this program made. Links are never its own.
fn own_entry(entry: &Path) -> io::Result<Option<String>> {
    match entry.symlink_metadata() {
        Ok(found) if found.is_file() => {
            let text = String::from_utf8_lossy(&std::fs::read(entry)?).into_owned();
            Ok(text.lines().any(|line| line == MANAGED).then_some(text))
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(None),
    }
}

/// Readers see the old text or the new one, never a part.
fn replace(entry: &Path, text: &str) -> io::Result<()> {
    let new = entry.with_extension("new");
    match std::fs::remove_file(&new) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = std::fs::File::create_new(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(new, entry)
}

fn exec_line() -> io::Result<String> {
    let own = std::env::current_exe()?;
    let [image, mounted] =
        ["APPIMAGE", "APPDIR"].map(|name| std::env::var_os(name).map(PathBuf::from));
    exec_of(&lasting(own, image, mounted.as_deref()))
}

/// An AppImage runs from a folder that is gone after it ends. Programs started by another
/// AppImage inherit its variables, so they count only if this program is inside.
fn lasting(own: PathBuf, image: Option<PathBuf>, mounted: Option<&Path>) -> PathBuf {
    match (image, mounted) {
        // shortcut: this also opens the window, until the package takes an argument that
        // starts the service alone.
        (Some(image), Some(mounted)) if own.starts_with(mounted) => image,
        _ => own,
    }
}

fn exec_of(program: &Path) -> io::Result<String> {
    let path = program
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .ok_or_else(|| io::Error::other("the program's folder has no readable name"))?;
    // The system adds this once an update has replaced the running program.
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    Ok(format!("Exec={}", quoted(path)))
}

/// As the desktop entry specification wants it for the `Exec` line.
fn quoted(path: &str) -> String {
    let mut text = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '`' | '$' => text.extend(['\\', '\\', c]),
            '\\' => text.push_str("\\\\\\\\"),
            '%' => text.push_str("%%"),
            c => text.push(c),
        }
    }
    text.push('"');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: i64, state: JobState, waiting_for: Option<WaitFor>) -> JobSummary {
        JobSummary {
            id,
            device: "d".into(),
            archive: "a".into(),
            state,
            waiting_for,
            created: 0,
            finished: None,
            files: 5,
            bytes: 5,
            settled_files: 5,
            settled_bytes: 5,
            imported: 4,
            already_present: 0,
            skipped: 0,
            failed: 1,
        }
    }

    #[test]
    fn only_changes_that_matter_are_told_once() {
        let running = [job(1, JobState::Running, None)];
        let done = [job(1, JobState::Done, None)];
        let titles = |before: &[JobSummary], after: &[JobSummary]| -> Vec<String> {
            let found = news(before, after).into_iter();
            found.map(|(_, notice)| notice.title.into()).collect()
        };
        assert_eq!(titles(&running, &done), ["Import complete"]);
        assert!(titles(&done, &done).is_empty());
        // Finished before this service started.
        assert!(titles(&[], &done).is_empty());
        let drive = [job(1, JobState::Waiting, Some(WaitFor::Drive))];
        assert_eq!(
            titles(&running, &drive),
            ["Import is waiting for its drive"]
        );
        let device = [job(1, JobState::Waiting, Some(WaitFor::Device))];
        assert!(titles(&running, &device).is_empty());
        assert_eq!(
            titles(&device, &[job(1, JobState::Incomplete, None)]).len(),
            1
        );
    }

    #[test]
    fn a_drive_that_comes_and_goes_is_told_once_in_a_while() {
        let wait = |id, what| notice_for(&job(id, JobState::Waiting, Some(what))).unwrap();
        let mut told = Told::default();
        let start = Instant::now();
        let drive = wait(1, WaitFor::Drive);
        assert_eq!(told.too_early(1, &drive, start), None);
        told.note(1, &drive, start);
        let soon = start + QUIET / 2;
        assert_eq!(told.too_early(1, &drive, soon), Some(start + QUIET));
        assert_eq!(told.too_early(1, &drive, start + QUIET), None);
        assert_eq!(told.too_early(2, &wait(2, WaitFor::Drive), soon), None);
        assert_eq!(told.too_early(1, &wait(1, WaitFor::Space), soon), None);
        let done = notice_for(&job(1, JobState::Done, None)).unwrap();
        told.note(1, &done, start);
        assert_eq!(told.too_early(1, &done, soon), None);
    }

    #[test]
    fn only_the_own_appimage_counts() {
        let lasting = |own: &str, mounted: Option<&str>| {
            let image = Some("/home/me/Some.AppImage".into());
            lasting(own.into(), image, mounted.map(Path::new))
        };
        let own = "/tmp/.mount_a/usr/bin/orchardd";
        let image = Path::new("/home/me/Some.AppImage");
        assert_eq!(lasting(own, Some("/tmp/.mount_a")), image);
        // Started from a terminal that is an AppImage itself.
        assert_eq!(
            lasting("/usr/bin/orchardd", Some("/tmp/.mount_b")),
            Path::new("/usr/bin/orchardd")
        );
        assert_eq!(lasting(own, None), Path::new(own));
    }

    #[test]
    fn the_session_entry_comes_and_goes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("autostart");
        start_with_session(&folder, false).unwrap();
        for _ in 0..2 {
            start_with_session(&folder, true).unwrap();
        }
        let entry = std::fs::read_to_string(entry_in(&folder)).unwrap();
        assert!(entry.contains("\nExec=\"/"), "{entry}");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        start_with_session(&folder, false).unwrap();
        assert!(!entry_in(&folder).exists());
    }

    #[test]
    fn an_entry_of_somebody_else_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let entry = entry_in(dir.path());
        std::fs::write(&entry, "[Desktop Entry]\nExec=other\n").unwrap();
        assert!(start_with_session(dir.path(), true).is_err());
        start_with_session(dir.path(), false).unwrap();
        refresh_session_entry(dir.path()).unwrap();
        let text = std::fs::read_to_string(&entry).unwrap();
        assert_eq!(text, "[Desktop Entry]\nExec=other\n");
        // A link is not followed, even to a file that looks like an own entry.
        std::fs::remove_file(&entry).unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, MANAGED).unwrap();
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        assert!(start_with_session(dir.path(), true).is_err());
        start_with_session(dir.path(), false).unwrap();
        assert!(entry.is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), MANAGED);
    }

    #[test]
    fn an_old_entry_gets_the_new_place_of_the_program_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        refresh_session_entry(dir.path()).unwrap();
        assert!(!entry_in(dir.path()).exists());
        let old = format!("[Desktop Entry]\nExec=\"/old\"\nHidden=true\n{MANAGED}\n");
        std::fs::write(entry_in(dir.path()), old).unwrap();
        refresh_session_entry(dir.path()).unwrap();
        let text = std::fs::read_to_string(entry_in(dir.path())).unwrap();
        assert!(
            !text.contains("/old") && text.contains("\nHidden=true\n"),
            "{text}"
        );
    }

    #[test]
    fn the_program_is_written_so_that_the_desktop_reads_it_back() {
        let exec = |path: &str| exec_of(Path::new(path));
        assert_eq!(exec(r#"/a b/100%$"#).unwrap(), r#"Exec="/a b/100%%\\$""#);
        assert_eq!(
            exec("/opt/orchardd (deleted)").unwrap(),
            "Exec=\"/opt/orchardd\""
        );
        assert!(exec("/a\nExec=evil").is_err());
    }
}
