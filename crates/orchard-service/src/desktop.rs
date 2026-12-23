//! The tray icon, notifications, global shortcuts and the start with the session.

use std::collections::HashMap;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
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
use orchard_core::protocol::{BackupWork, ExchangeState, MirrorStage, Snapshot};
use orchard_core::rules::RunState;
use orchard_core::store::{JobState, JobSummary, Settings, WaitFor};
use orchard_core::usage::Space;
use tokio::sync::{mpsc, watch};
use zbus::Variant;

use crate::hub::{Hub, space_of};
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
const STAY: &str = "stay-unlocked";

/// What the desktop reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Open(Page),
    TogglePrivate,
    /// Leaves the screen unlocked this time.
    StayUnlocked,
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
    Phones,
    Storage,
}

pub struct Desktop {
    hub: Arc<Hub>,
    pasteboard: Arc<Pasteboard>,
    settings: watch::Receiver<Settings>,
}

impl Desktop {
    pub fn new(hub: Arc<Hub>, pasteboard: Arc<Pasteboard>) -> Self {
        let settings = hub.settings_changes();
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
            Event::StayUnlocked => self.hub.change_handoff(|handoff| handoff.locking = None),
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
        match page {
            Page::Last => {}
            Page::Clipboard => drop(command.args(["--page", "clipboard"])),
            Page::Phones => drop(command.args(["--page", "phones"])),
            Page::Storage => drop(command.args(["--page", "storage"])),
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
    mut settings: watch::Receiver<Settings>,
    tell: mpsc::UnboundedSender<Event>,
) {
    let mut shown: Option<(ksni::Handle<Tray>, Tray)> = None;
    let mut has_failed = false;
    loop {
        let wanted = settings.borrow_and_update().desktop.tray;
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
    page: Page,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Subject {
    Job(i64),
    /// A phone that asks for access.
    Request(u32),
    Exchange(String),
    Note(String),
    /// A phone that wants a picture of the screen.
    Screen(u32),
    /// A phone, and until when it may control this computer.
    Control(String, i64),
    /// When the screen is locked.
    Locking(i64),
    NotLocked,
    /// A phone waits for the code of the mirror.
    Mirror,
    /// A device or the drive of an archive.
    Space(String),
    /// One time that a rule began.
    Rule(i64),
    /// When a task for the backups of a device ended.
    Backup(String, i64),
}

/// What a job in this state is worth telling.
fn notice_for(job: &JobSummary) -> Option<Notice> {
    let wait = |title, body: &str| Notice {
        title,
        body: body.into(),
        important: true,
        waits: true,
        page: Page::Last,
    };
    match (job.state, job.waiting_for) {
        (JobState::Done, _) => Some(Notice {
            title: "Import complete",
            body: format!("{} files imported and verified.", job.imported),
            important: false,
            waits: false,
            page: Page::Last,
        }),
        (JobState::Incomplete, _) => Some(Notice {
            title: "Import finished, some files are missing",
            body: format!(
                "{} files imported, {} could not be read.",
                job.imported, job.failed
            ),
            important: true,
            waits: false,
            page: Page::Last,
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

/// Everything in this state that is worth telling.
fn matters(now: &Snapshot) -> Vec<(Subject, Notice)> {
    let jobs = now.imports.jobs.iter();
    let mut found: Vec<_> = jobs
        .filter_map(|job| Some((Subject::Job(job.id), notice_for(job)?)))
        .collect();
    let wireless = &now.wireless;
    found.extend(wireless.request.iter().map(|asking| {
        let notice = Notice {
            title: "A phone asks for access",
            body: format!(
                "“{}” wants to connect. Answer in Orchard.",
                plain(&asking.name)
            ),
            important: true,
            waits: true,
            page: Page::Phones,
        };
        (Subject::Request(asking.request), notice)
    }));
    found.extend(handed_over(now));
    for exchange in wireless.exchanges.iter().filter(|e| e.incoming) {
        let phone = wireless.phones.iter().find(|p| p.id == exchange.phone);
        let phone = phone.map_or("A phone".into(), |p| plain(&p.name));
        let files = match exchange.files {
            1 => "1 file".into(),
            count => format!("{count} files"),
        };
        let (title, body) = match exchange.state {
            ExchangeState::Waiting => (
                "A phone wants to send files",
                format!("{phone} has {files} for this computer. Answer in Orchard."),
            ),
            ExchangeState::Done => ("Files received", format!("{files} from {phone}.")),
            _ => continue,
        };
        let waits = exchange.state == ExchangeState::Waiting;
        let notice = Notice {
            title,
            body,
            important: waits,
            waits,
            page: Page::Phones,
        };
        found.push((Subject::Exchange(exchange.id.clone()), notice));
    }
    found.extend(now.backups.ended.iter().filter_map(|(udid, end)| {
        let device = plain(&end.device);
        let (title, body) = match (end.work, &end.problem) {
            (BackupWork::Make, None) => ("Backup complete", format!("{device} is backed up.")),
            (BackupWork::Make, Some(problem)) => (
                "A backup did not finish",
                format!(
                    "{device}: {} Earlier backups are unchanged.",
                    plain(problem)
                ),
            ),
            (BackupWork::Restore, None) => (
                "Restore sent",
                format!("{device} starts again and finishes by itself."),
            ),
            (BackupWork::Restore, Some(problem)) => (
                "A restore did not finish",
                format!("{device}: {}", plain(problem)),
            ),
            (BackupWork::Check, Some(problem)) => (
                "A backup check found a problem",
                format!("{device}: {}", plain(problem)),
            ),
            _ => return None,
        };
        let notice = Notice {
            title,
            body,
            important: end.problem.is_some(),
            waits: false,
            page: Page::Storage,
        };
        Some((Subject::Backup(udid.clone(), end.at), notice))
    }));
    found.extend(now.rules.runs.iter().filter_map(|run| {
        let (title, body) = match (run.state, &run.problem) {
            (RunState::Done, _) if run.tell => ("A rule is done", run.steps.join(" ")),
            (RunState::Failed, Some(problem)) => ("A rule did not finish", problem.clone()),
            (RunState::NeedsPerson, Some(problem)) => ("A rule needs you", problem.clone()),
            _ => return None,
        };
        let notice = Notice {
            title,
            body: format!("{}: {}", plain(&run.name), plain(&body)),
            important: run.state != RunState::Done,
            waits: false,
            page: Page::Last,
        };
        Some((Subject::Rule(run.id), notice))
    }));
    let low = |id: &str, title, space: Space, name: String| {
        let free = space.free as f64 / 1e9;
        let notice = Notice {
            title,
            body: format!("{name} has {free:.1} GB left."),
            important: true,
            waits: true,
            page: Page::Last,
        };
        space
            .is_low()
            .then(|| (Subject::Space(id.to_owned()), notice))
    };
    found.extend(now.connected.iter().filter_map(|device| {
        let facts = device.facts.as_ref()?;
        let name = plain(&facts.name);
        low(
            &device.udid,
            "A device is almost full",
            space_of(facts)?,
            name,
        )
    }));
    found.extend(now.drives.iter().filter_map(|drive| {
        let name = drive.path.rsplit('/').next().unwrap_or(&drive.path);
        let name = format!("The drive with “{}”", plain(name));
        low(
            &drive.archive,
            "The drive of an archive is almost full",
            drive.space,
            name,
        )
    }));
    found
}

/// What phones sent or do here, and what happens when one leaves.
fn handed_over(now: &Snapshot) -> Vec<(Subject, Notice)> {
    let name = |id: &str| {
        let phone = now.wireless.phones.iter().find(|phone| phone.id == id);
        phone.map_or("A phone".into(), |phone| plain(&phone.name))
    };
    let notice = |title, body, waits| Notice {
        title,
        body,
        important: waits,
        waits,
        page: Page::Phones,
    };
    let handoff = &now.handoff;
    let mut found = Vec::new();
    // What it says is only shown in the window, because others can see a notification.
    for note in handoff.notes.iter().filter(|note| note.incoming) {
        let body = format!("{} sent something. Nothing was opened.", name(&note.phone));
        found.push((
            Subject::Note(note.id.clone()),
            notice("From a phone", body, false),
        ));
    }
    if let Some(question) = &handoff.question {
        let body = format!(
            "{} wants a picture of this screen. Answer in Orchard.",
            name(&question.phone)
        );
        found.push((
            Subject::Screen(question.id),
            notice("Show the screen to a phone?", body, true),
        ));
    }
    for phone in &now.wireless.phones {
        if let Some(until) = phone.control
            && handoff.actions.iter().any(|done| done.phone == phone.id)
        {
            let body = format!("{} controls this computer now.", plain(&phone.name));
            found.push((
                Subject::Control(phone.id.clone(), until),
                notice("A phone is in control", body, false),
            ));
        }
    }
    if let Some(locking) = &handoff.locking {
        let body = format!("{} was unplugged.", plain(&locking.device));
        found.push((
            Subject::Locking(locking.at),
            notice("The screen is about to be locked", body, true),
        ));
    }
    if let MirrorStage::Code { .. } = &now.mirror.stage {
        // The code itself is only shown in the window.
        let body = "Its code is in Orchard, in Send & receive.".into();
        found.push((
            Subject::Mirror,
            notice("A phone wants to show its screen here", body, true),
        ));
    }
    if let Some(problem) = &handoff.lock_problem {
        found.push((
            Subject::NotLocked,
            Notice {
                waits: false,
                ..notice("The screen is not locked", problem.clone(), true)
            },
        ));
    }
    found
}

/// Names come from outside, and some desktops read markup in notifications.
fn plain(name: &str) -> String {
    name.replace(['<', '>', '&'], " ")
}

/// What is worth an interruption between two states.
fn news(before: &Snapshot, after: &Snapshot) -> Vec<(Subject, Notice)> {
    let old = matters(before);
    let is_known = |subject: &Subject, notice: &Notice| match subject {
        // Whatever ended before this service started is no news.
        Subject::Job(id) => before.imports.jobs.iter().any(|job| job.id == *id),
        Subject::Exchange(id) => {
            notice.waits || before.wireless.exchanges.iter().any(|e| e.id == *id)
        }
        Subject::Note(id) => before.handoff.notes.iter().any(|note| note.id == *id),
        Subject::Rule(id) => before.rules.runs.iter().any(|run| run.id == *id),
        // These are only known since the service started.
        Subject::Request(_)
        | Subject::Space(_)
        | Subject::Backup(..)
        | Subject::Screen(_)
        | Subject::Control(..)
        | Subject::Locking(_)
        | Subject::NotLocked
        | Subject::Mirror => true,
    };
    let is_told = |subject: &Subject, notice: &Notice| {
        old.iter()
            .any(|(s, n)| s == subject && n.title == notice.title)
    };
    let mut found = matters(after);
    found.retain(|(subject, notice)| is_known(subject, notice) && !is_told(subject, notice));
    found
}

/// When each wait was told last.
#[derive(Default)]
struct Told(HashMap<(Subject, &'static str), Instant>);

impl Told {
    /// The same wait for the same thing is told again only after a while. Until when to hold
    /// it back, if it is too early.
    fn too_early(&self, about: &Subject, notice: &Notice, now: Instant) -> Option<Instant> {
        let last = self.0.get(&(about.clone(), notice.title))?;
        Some(*last + QUIET).filter(|due| notice.waits && *due > now)
    }

    fn note(&mut self, about: Subject, notice: &Notice, now: Instant) {
        // Jobs and phones come and go, and only recent waits matter.
        self.0.retain(|_, at| now.duration_since(*at) < QUIET);
        if notice.waits {
            self.0.insert((about, notice.title), now);
        }
    }
}

/// Tells the person something from a program that runs without a window or terminal.
pub async fn tell_once(title: &str, body: &str) -> zbus::Result<()> {
    const BUBBLES: &str = "org.freedesktop.Notifications";
    let hints: HashMap<&str, Variant> = HashMap::new();
    let nothing: &[&str] = &[];
    let text = plain(body);
    let content = (
        product::NAME,
        0_u32,
        product::APP_ID,
        title,
        text,
        nothing,
        hints,
        -1_i32,
    );
    let bus = zbus::Connection::session().await?;
    let path = "/org/freedesktop/Notifications";
    bus.call_method(Some(BUBBLES), path, Some(BUBBLES), "Notify", &content)
        .await
        .map(drop)
}

async fn tell_news(
    mut snapshots: watch::Receiver<Snapshot>,
    mut settings: watch::Receiver<Settings>,
    tell: mpsc::UnboundedSender<Event>,
) {
    let mut before = snapshots.borrow_and_update().clone();
    let mut told = Told::default();
    // Waits that were held back, with the time to tell them if they still last.
    let mut late: HashMap<Subject, Instant> = HashMap::new();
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
            event = clicked => {
                let _ = tell.send(event);
                continue;
            }
            changed = settings.changed() => {
                if changed.is_err() {
                    return;
                }
                if !settings.borrow_and_update().desktop.notifications {
                    let _ = tell.send(Event::Missing(Part::Notifications, false));
                }
                continue;
            }
            changed = snapshots.changed() => if changed.is_err() {
                return;
            },
        }
        let after = snapshots.borrow_and_update().clone();
        let mut notices = news(&before, &after);
        before = after;
        let present = matters(&before);
        let now = Instant::now();
        late.retain(|subject, at| {
            let lasting = present.iter().find(|(s, n)| s == subject && n.waits);
            let Some(lasting) = lasting else {
                return false;
            };
            let is_due = *at <= now;
            if is_due && notices.iter().all(|(s, _)| s != subject) {
                notices.push(lasting.clone());
            }
            !is_due
        });
        if let Some(bubbles) = &mut bubbles {
            bubbles.take_back(&present).await;
        }
        if !settings.borrow().desktop.notifications {
            continue;
        }
        for (about, notice) in notices {
            if bubbles
                .as_ref()
                .is_some_and(|b| b.still_says(&about, &notice))
            {
                continue;
            }
            if let Some(due) = told.too_early(&about, &notice, now) {
                late.insert(about, due);
                continue;
            }
            let shown = async {
                if bubbles.is_none() {
                    bubbles = Some(Bubbles::connect().await?);
                }
                match &mut bubbles {
                    Some(bubbles) => bubbles.show(&about, &notice).await,
                    None => Ok(()),
                }
            }
            .await;
            match &shown {
                Ok(()) => told.note(about, &notice, now),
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
    /// What a click opens. The desktop tells every program about every click.
    shown: HashMap<u32, Page>,
    waits: HashMap<Subject, (u32, &'static str)>,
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
            shown: HashMap::new(),
            waits: HashMap::new(),
        })
    }

    /// Resolves with the next click on a notification of this service.
    async fn clicked(&mut self) -> Event {
        while let Some(click) = self.clicks.next().await {
            if sender_of(&click) != self.owner {
                continue;
            }
            let action = click.body().deserialize::<(u32, String)>();
            if let Ok((id, action)) = action
                && let Some(page) = self.shown.remove(&id)
            {
                return match action.as_str() {
                    STAY => Event::StayUnlocked,
                    _ => Event::Open(page),
                };
            }
        }
        // The connection is gone. The next notification notices that.
        std::future::pending().await
    }

    async fn show(&mut self, about: &Subject, notice: &Notice) -> zbus::Result<()> {
        // The first one belongs to a click on the notification itself.
        let mut actions = vec!["default", "Open", product::APP_ID, "Open Orchard"];
        if matches!(about, Subject::Locking(_)) {
            actions = vec!["default", "Open", STAY, "Do not lock"];
        }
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
                    actions,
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
        self.shown.insert(id, notice.page);
        if notice.waits {
            self.waits.insert(about.clone(), (id, notice.title));
        }
        Ok(())
    }

    fn still_says(&self, about: &Subject, notice: &Notice) -> bool {
        self.waits
            .get(about)
            .is_some_and(|(_, title)| *title == notice.title)
    }

    /// Closes what was said about waits that are over.
    async fn take_back(&mut self, present: &[(Subject, Notice)]) {
        let lasts = |about: &Subject, title: &str| {
            present.iter().any(|(s, n)| s == about && n.title == title)
        };
        let over: Vec<u32> = self
            .waits
            .extract_if(|about, (_, title)| !lasts(about, title))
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
    mut settings: watch::Receiver<Settings>,
    tell: mpsc::UnboundedSender<Event>,
) {
    let mut is_registered = false;
    loop {
        if settings.wait_for(|s| s.desktop.shortcuts).await.is_err() {
            return;
        }
        let mut session = None;
        let ended = tokio::select! {
            ended = listen_for_shortcuts(&tell, &mut is_registered, &mut session) => Some(ended),
            _ = settings.wait_for(|s| !s.desktop.shortcuts) => None,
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
                off = settings.wait_for(|s| !s.desktop.shortcuts) => if off.is_err() {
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
pub(crate) const MANAGED: &str = "X-Orchard-Managed=true";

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
    replace(&entry, &text, 0o644)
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
    replace(&entry, &new, 0o644)
}

fn entry_in(folder: &Path) -> PathBuf {
    folder.join(format!("{}.service.desktop", product::APP_ID))
}

/// The text of an entry that this program made. Links are never its own.
pub(crate) fn own_entry(entry: &Path) -> io::Result<Option<String>> {
    match entry.symlink_metadata() {
        Ok(found) if found.is_file() => {
            let text = String::from_utf8_lossy(&std::fs::read(entry)?).into_owned();
            Ok(text
                .lines()
                .any(|line| line.trim_start_matches("# ") == MANAGED)
                .then_some(text))
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(None),
    }
}

/// Readers see the old text or the new one, never a part.
pub(crate) fn replace(entry: &Path, text: &str, mode: u32) -> io::Result<()> {
    // Nobody else uses this name.
    let new = entry.with_file_name(format!(".{}.new", product::APP_ID));
    match std::fs::remove_file(&new) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = std::fs::File::create_new(&new)?;
    file.write_all(text.as_bytes())?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    std::fs::rename(new, entry)
}

fn exec_line() -> io::Result<String> {
    let (program, part) = lasting_program("orchardd", " --service")?;
    Ok(exec_of(&program)? + part)
}

/// Where a program of Orchard will be found again, and what follows it. An AppImage is one
/// file for all of them, and `part` tells which one is meant.
pub fn lasting_program(name: &str, part: &'static str) -> io::Result<(PathBuf, &'static str)> {
    if Path::new("/.flatpak-info").exists() {
        return Err(io::Error::other(
            "a Flatpak may not do this; the settings of the desktop can start it with the session",
        ));
    }
    let own = std::env::current_exe()?;
    let found = own_program(own.clone());
    if found != own {
        return Ok((found, part));
    }
    // The system adds this once an update has replaced the running program.
    let own = own
        .to_string_lossy()
        .trim_end_matches(" (deleted)")
        .to_owned();
    Ok((Path::new(&own).with_file_name(name), ""))
}

fn own_program(own: PathBuf) -> PathBuf {
    let [image, mounted] =
        ["APPIMAGE", "APPDIR"].map(|name| std::env::var_os(name).map(PathBuf::from));
    lasting(own, image, mounted.as_deref())
}

/// An AppImage runs from a folder that is gone after it ends. Programs started by another
/// AppImage inherit its variables, so they count only if this program is inside.
fn lasting(own: PathBuf, image: Option<PathBuf>, mounted: Option<&Path>) -> PathBuf {
    match (image, mounted) {
        (Some(image), Some(mounted)) if own.starts_with(mounted) => image,
        _ => own,
    }
}

pub(crate) fn exec_of(program: &Path) -> io::Result<String> {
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
    use orchard_core::explore::ExplorerState;
    use orchard_core::protocol::{
        BackupEnd, BackupsState, Bus, ClipboardState, DesktopState, DriveSpace, Exchanged,
        ExportState, Imports, PhoneRequest, Upkeep, Wireless,
    };
    use orchard_core::rules::RulesState;

    use super::*;

    fn empty() -> Snapshot {
        Snapshot {
            revision: 0,
            simulated: false,
            bus: Bus::Online,
            connected: Vec::new(),
            remembered: Vec::new(),
            imports: Imports::default(),
            clipboard: ClipboardState::default(),
            desktop: DesktopState::default(),
            upkeep: Upkeep::default(),
            wireless: Wireless::default(),
            handoff: Default::default(),
            mirror: Default::default(),
            export: ExportState::default(),
            drives: Vec::new(),
            explorer: ExplorerState::default(),
            backups: BackupsState::default(),
            rules: RulesState::default(),
        }
    }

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
            let state = |jobs: &[JobSummary]| {
                let mut state = empty();
                state.imports.jobs = jobs.to_vec();
                state
            };
            let found = news(&state(before), &state(after)).into_iter();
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
    fn the_end_of_a_backup_is_told() {
        let state = |work, at, problem: Option<&str>| {
            let mut state = empty();
            let end = BackupEnd {
                work,
                at,
                device: "Mara’s <b>iPhone".into(),
                problem: problem.map(str::to_owned),
                folder: None,
            };
            state.backups.ended.insert("d".into(), end);
            state
        };
        let told = |before: &Snapshot, after: &Snapshot| -> Vec<Notice> {
            news(before, after).into_iter().map(|(_, n)| n).collect()
        };
        let done = state(BackupWork::Make, 1, None);
        let [notice] = told(&empty(), &done).try_into().unwrap();
        assert_eq!((notice.title, notice.important), ("Backup complete", false));
        assert!(!notice.body.contains('<'));
        assert!(told(&done, &done).is_empty());
        // The next one, on another day.
        assert_eq!(told(&done, &state(BackupWork::Make, 2, None)).len(), 1);
        let failed = state(BackupWork::Make, 3, Some("It went away."));
        assert!(told(&done, &failed)[0].important);
        let damaged = state(BackupWork::Check, 4, Some("One file is damaged."));
        assert_eq!(told(&done, &damaged).len(), 1);
        let restored = state(BackupWork::Restore, 6, None);
        assert_eq!(told(&done, &restored)[0].title, "Restore sent");
        for quiet in [BackupWork::Check, BackupWork::Remove, BackupWork::Protect] {
            assert!(told(&done, &state(quiet, 5, None)).is_empty());
        }
    }

    #[test]
    fn a_drive_that_comes_and_goes_is_told_once_in_a_while() {
        let wait = |id, what| notice_for(&job(id, JobState::Waiting, Some(what))).unwrap();
        let mut told = Told::default();
        let start = Instant::now();
        let drive = wait(1, WaitFor::Drive);
        assert_eq!(told.too_early(&Subject::Job(1), &drive, start), None);
        told.note(Subject::Job(1), &drive, start);
        let soon = start + QUIET / 2;
        assert_eq!(
            told.too_early(&Subject::Job(1), &drive, soon),
            Some(start + QUIET)
        );
        assert_eq!(
            told.too_early(&Subject::Job(1), &drive, start + QUIET),
            None
        );
        assert_eq!(
            told.too_early(&Subject::Job(2), &wait(2, WaitFor::Drive), soon),
            None
        );
        assert_eq!(
            told.too_early(&Subject::Job(1), &wait(1, WaitFor::Space), soon),
            None
        );
        let done = notice_for(&job(1, JobState::Done, None)).unwrap();
        told.note(Subject::Job(1), &done, start);
        assert_eq!(told.too_early(&Subject::Job(1), &done, soon), None);
    }

    #[test]
    fn a_full_drive_is_told_once_and_taken_back() {
        let with = |free| {
            let mut snapshot = empty();
            snapshot.drives = vec![DriveSpace {
                archive: "a".into(),
                path: "/media/disk/Pictures".into(),
                space: Space {
                    at: 0,
                    total: 100_000_000_000,
                    free,
                },
            }];
            snapshot
        };
        let (roomy, full) = (with(50_000_000_000), with(3_000_000_000));
        let told = news(&roomy, &full);
        assert_eq!(told[0].1.body, "The drive with “Pictures” has 3.0 GB left.");
        assert!(news(&full, &with(2_000_000_000)).is_empty());
        assert!(matters(&roomy).is_empty());
    }

    #[test]
    fn phones_are_told_once_and_their_names_are_only_text() {
        let exchange = |state| Exchanged {
            id: "x".into(),
            phone: "p".into(),
            incoming: true,
            state,
            added: 0,
            until: 0,
            names: vec!["private.pdf".into()],
            files: 2,
            bytes: 1,
            done_files: 0,
            done_bytes: 0,
        };
        let (nothing, mut asked) = (empty(), empty());
        asked.wireless.request = Some(PhoneRequest {
            request: 1,
            name: "<b>Mara</b>".into(),
            from: "::1".into(),
        });
        let found = news(&nothing, &asked);
        assert_eq!(found[0].1.title, "A phone asks for access");
        assert!(!found[0].1.body.contains('<'));
        assert!(news(&asked, &asked).is_empty());
        let with = |state| {
            let mut snapshot = empty();
            snapshot.wireless.exchanges = vec![exchange(state)];
            snapshot
        };
        let (waiting, done) = (with(ExchangeState::Waiting), with(ExchangeState::Done));
        assert_eq!(news(&nothing, &waiting).len(), 1);
        assert!(!news(&nothing, &waiting)[0].1.body.contains("private"));
        assert_eq!(news(&waiting, &done)[0].1.title, "Files received");
        // Received before this service started.
        assert!(news(&nothing, &done).is_empty());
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
