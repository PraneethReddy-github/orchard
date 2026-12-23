//! Owns device sessions and publishes one consistent snapshot.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orchard_core::device::{
    BusEvent, DeviceBus, DeviceError, Facts, Link, Reading, Report, Trust, mask,
};
use orchard_core::explore::ExplorerState;
use orchard_core::product;
use orchard_core::protocol::{
    BackupsState, Bus, ClipboardState, ConnectedDevice, DesktopState, DriveSpace, ErrorCode,
    ExportState, Failure, Health, Imports, Snapshot, Upkeep, Wireless,
};
use orchard_core::protocol::{Handoff, MirrorState};
use orchard_core::rules::RulesState;
use orchard_core::store::{RememberedDevice, Settings, Store, StoreError};
use orchard_core::usage::Space;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between refreshes of a trusted device.
    pub steady: Duration,
    /// Between checks of a device that needs attention.
    pub attention: Duration,
    /// Between checks for an answer to the Trust prompt.
    pub prompt: Duration,
    /// How long an unanswered Trust prompt is followed.
    pub prompt_limit: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            steady: Duration::from_secs(60),
            attention: Duration::from_secs(5),
            prompt: Duration::from_secs(3),
            prompt_limit: Duration::from_secs(120),
        }
    }
}

type Answer<T> = oneshot::Sender<Result<T, DeviceError>>;

enum Command {
    Refresh,
    Trust(Answer<Trust>),
    Forget(Answer<()>),
}

/// What a device session does next.
enum Step {
    Probe,
    /// Without an answer channel this follows up on a prompt already shown.
    Ask(Option<Answer<Trust>>),
    Forget(Answer<()>),
}

struct Session {
    links: Vec<Link>,
    report: Report,
    commands: mpsc::Sender<Command>,
    task: JoinHandle<()>,
    /// Distinguishes this attachment from an earlier one of the same device.
    generation: u64,
}

struct State {
    bus: Bus,
    sessions: BTreeMap<String, Session>,
    imports: Imports,
    clipboard: ClipboardState,
    desktop: DesktopState,
    upkeep: Upkeep,
    wireless: Wireless,
    handoff: Handoff,
    mirror: MirrorState,
    export: ExportState,
    drives: Vec<DriveSpace>,
    explorer: ExplorerState,
    backups: BackupsState,
    rules: RulesState,
    remembered: Vec<RememberedDevice>,
    next_generation: u64,
}

pub struct Hub {
    bus: Arc<dyn DeviceBus>,
    timing: Timing,
    simulated: bool,
    started: Instant,
    /// Always locked after `state`, never before it.
    store: Arc<Mutex<Store>>,
    state: Mutex<State>,
    published: watch::Sender<Snapshot>,
    settings: watch::Sender<Settings>,
}

impl Hub {
    pub fn new(
        bus: Arc<dyn DeviceBus>,
        store: Arc<Mutex<Store>>,
        timing: Timing,
        simulated: bool,
    ) -> Result<Arc<Self>, StoreError> {
        let (remembered, settings) = {
            let store = lock(&store);
            (store.remembered()?, stored_settings(&store))
        };
        let first = Snapshot {
            revision: 0,
            simulated,
            bus: Bus::Starting,
            connected: Vec::new(),
            remembered: remembered.clone(),
            imports: Imports::default(),
            clipboard: ClipboardState::default(),
            desktop: DesktopState::default(),
            upkeep: Upkeep::default(),
            wireless: Wireless::default(),
            handoff: Handoff::default(),
            mirror: MirrorState::default(),
            export: ExportState::default(),
            drives: Vec::new(),
            explorer: ExplorerState::default(),
            backups: BackupsState::default(),
            rules: RulesState::default(),
        };
        Ok(Arc::new(Self {
            bus,
            timing,
            simulated,
            started: Instant::now(),
            store,
            state: Mutex::new(State {
                bus: Bus::Starting,
                sessions: BTreeMap::new(),
                imports: Imports::default(),
                clipboard: ClipboardState::default(),
                desktop: DesktopState::default(),
                upkeep: Upkeep::default(),
                wireless: Wireless::default(),
                handoff: Handoff::default(),
                mirror: MirrorState::default(),
                export: ExportState::default(),
                drives: Vec::new(),
                explorer: ExplorerState::default(),
                backups: BackupsState::default(),
                rules: RulesState::default(),
                remembered,
                next_generation: 0,
            }),
            published: watch::channel(first).0,
            settings: watch::channel(settings).0,
        }))
    }

    /// Follows the device bus until the task is dropped.
    pub async fn run(self: Arc<Self>) {
        let (sender, mut events) = mpsc::channel(64);
        let bus = self.bus.clone();
        let watcher = tokio::spawn(async move { bus.watch(sender).await });
        while let Some(event) = events.recv().await {
            self.apply(event);
        }
        watcher.abort();
    }

    pub fn set_imports(&self, imports: Imports) {
        let mut state = self.lock();
        state.imports = imports;
        self.publish(&state);
    }

    pub fn set_wireless(&self, wireless: Wireless) {
        let mut state = self.lock();
        state.wireless = wireless;
        self.publish(&state);
    }

    pub fn change_mirror<T>(&self, change: impl FnOnce(&mut MirrorState) -> T) -> T {
        let mut state = self.lock();
        let answer = change(&mut state.mirror);
        self.publish(&state);
        answer
    }

    pub fn change_handoff<T>(&self, change: impl FnOnce(&mut Handoff) -> T) -> T {
        let mut state = self.lock();
        let answer = change(&mut state.handoff);
        self.publish(&state);
        answer
    }

    pub fn set_drives(&self, drives: Vec<DriveSpace>) {
        let mut state = self.lock();
        state.drives = drives;
        self.publish(&state);
    }

    pub fn set_export(&self, export: ExportState) {
        let mut state = self.lock();
        state.export = export;
        self.publish(&state);
    }

    pub fn set_explorer(&self, explorer: ExplorerState) {
        let mut state = self.lock();
        state.explorer = explorer;
        self.publish(&state);
    }

    pub fn set_backups(&self, backups: BackupsState) {
        let mut state = self.lock();
        state.backups = backups;
        self.publish(&state);
    }

    pub fn set_rules(&self, rules: RulesState) {
        let mut state = self.lock();
        state.rules = rules;
        self.publish(&state);
    }

    pub fn set_upkeep(&self, upkeep: Upkeep) {
        let mut state = self.lock();
        state.upkeep = upkeep;
        self.publish(&state);
    }

    pub fn set_desktop(&self, change: impl FnOnce(&mut DesktopState)) {
        let mut state = self.lock();
        change(&mut state.desktop);
        self.publish(&state);
    }

    pub fn set_clipboard(&self, clipboard: ClipboardState) {
        let mut state = self.lock();
        state.clipboard = clipboard;
        self.publish(&state);
    }

    /// For changes to remembered devices that were made directly in the store.
    pub fn reload_remembered(&self) {
        let mut state = self.lock();
        self.reload(&mut state);
        self.publish(&state);
    }

    fn reload(&self, state: &mut State) {
        match lock(&self.store).remembered() {
            Ok(devices) => state.remembered = devices,
            Err(error) => tracing::error!(%error, "could not read remembered devices"),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.published.subscribe()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.published.borrow().clone()
    }

    pub fn health(&self) -> Health {
        let state = self.lock();
        Health {
            version: product::VERSION.into(),
            uptime_seconds: self.started.elapsed().as_secs(),
            simulated: self.simulated,
            bus: state.bus.clone(),
            connected: state.sessions.len(),
        }
    }

    pub fn settings(&self) -> Result<Settings, Failure> {
        Ok(stored_settings(&lock(&self.store)))
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<(), Failure> {
        settings.validate().map_err(|message| Failure {
            code: ErrorCode::BadRequest,
            message: message.into(),
        })?;
        let store = lock(&self.store);
        store.save_settings(settings).map_err(storage)?;
        // Still locked, so that two saves are followed in the order they were stored.
        self.settings.send_replace(settings.clone());
        drop(store);
        Ok(())
    }

    pub fn settings_changes(&self) -> watch::Receiver<Settings> {
        self.settings.subscribe()
    }

    pub fn refresh(&self) {
        for session in self.lock().sessions.values() {
            // A full queue already guarantees another refresh.
            let _ = session.commands.try_send(Command::Refresh);
        }
    }

    pub async fn request_trust(&self, udid: &str) -> Result<Trust, Failure> {
        self.command(udid, Command::Trust).await
    }

    /// Removes this computer's pairing and the record of the device.
    pub async fn forget(self: &Arc<Self>, udid: &str) -> Result<(), Failure> {
        let attached = self.lock().sessions.contains_key(udid);
        let unpaired = if attached {
            self.command(udid, Command::Forget).await
        } else {
            self.bus.forget(udid).await.map_err(|error| Failure {
                message: format!(
                    "The device was removed from the list, but its pairing could not be: {error}. Connect it and remove trust there."
                ),
                ..failure(&error)
            })
        };
        if attached && unpaired.is_err() {
            return unpaired;
        }
        let (hub, udid) = (self.clone(), udid.to_owned());
        let remove = move || {
            // First and alone, because a long list takes a moment to delete.
            lock(&hub.store).forget(&udid).map_err(storage)?;
            let mut state = hub.lock();
            hub.reload(&mut state);
            hub.publish(&state);
            Ok(())
        };
        tokio::task::spawn_blocking(remove)
            .await
            .unwrap_or_else(|error| {
                tracing::error!(%error, "forgetting a device failed");
                Err(failure(&DeviceError::Gone))
            })?;
        unpaired
    }

    async fn command<T>(
        &self,
        udid: &str,
        build: impl FnOnce(Answer<T>) -> Command,
    ) -> Result<T, Failure> {
        let commands = self
            .lock()
            .sessions
            .get(udid)
            .map(|s| s.commands.clone())
            .ok_or_else(|| Failure {
                code: ErrorCode::UnknownDevice,
                message: "That device is not connected.".into(),
            })?;
        let (reply, answer) = oneshot::channel();
        let gone = || failure(&DeviceError::Gone);
        commands.send(build(reply)).await.map_err(|_| gone())?;
        answer
            .await
            .map_err(|_| gone())?
            .map_err(|error| failure(&error))
    }

    fn apply(self: &Arc<Self>, event: BusEvent) {
        let mut state = self.lock();
        match event {
            BusEvent::Online => {
                state.bus = Bus::Online;
            }
            BusEvent::Offline(reason) => {
                tracing::warn!(%reason, "device bus offline");
                state.bus = Bus::Offline { reason };
                for (_, session) in std::mem::take(&mut state.sessions) {
                    session.task.abort();
                }
            }
            BusEvent::Attached { udid, link } => {
                if let Some(session) = state.sessions.get_mut(&udid) {
                    session.links.push(link);
                } else {
                    let generation = state.next_generation;
                    state.next_generation += 1;
                    let (commands, inbox) = mpsc::channel(4);
                    let task = tokio::spawn(self.clone().serve(udid.clone(), generation, inbox));
                    state.sessions.insert(
                        udid,
                        Session {
                            links: vec![link],
                            report: Report {
                                trust: Trust::Checking,
                                facts: None,
                            },
                            commands,
                            task,
                            generation,
                        },
                    );
                }
            }
            BusEvent::Detached { udid, link } => {
                if let Some(session) = state.sessions.get_mut(&udid) {
                    if let Some(at) = session.links.iter().position(|l| *l == link) {
                        session.links.remove(at);
                    }
                    if session.links.is_empty()
                        && let Some(session) = state.sessions.remove(&udid)
                    {
                        session.task.abort();
                    }
                }
            }
        }
        self.publish(&state);
    }

    /// The only task that talks to one attached device, so requests never overlap.
    async fn serve(
        self: Arc<Self>,
        udid: String,
        generation: u64,
        mut inbox: mpsc::Receiver<Command>,
    ) {
        let mut prompted: Option<Instant> = None;
        // A device only reveals a refusal while being asked, so it is remembered here.
        let mut declined = false;
        let mut trusted = false;
        let mut step = Step::Probe;
        loop {
            let trust = match step {
                Step::Probe => {
                    let mut report = self.probe(&udid).await;
                    match report.trust {
                        Trust::Untrusted if declined => report.trust = Trust::Denied,
                        // A failed check says nothing about the refusal.
                        Trust::Untrusted | Trust::Unreachable => {}
                        _ => declined = false,
                    }
                    let trust = report.trust;
                    self.record(&udid, generation, report).await;
                    trust
                }
                // Asking again would replace a pairing that other programs share, so it
                // only happens once the device confirms that the pairing is gone.
                Step::Ask(Some(reply)) if trusted => {
                    let report = self.probe(&udid).await;
                    let trust = report.trust;
                    if trust == Trust::Untrusted {
                        trusted = false;
                        step = Step::Ask(Some(reply));
                        continue;
                    }
                    self.record(&udid, generation, report).await;
                    let _ = reply.send(Ok(trust));
                    trust
                }
                Step::Ask(reply) => {
                    let answer = self.bus.request_trust(&udid).await;
                    let trust = *answer.as_ref().unwrap_or(&Trust::Unreachable);
                    declined = trust == Trust::Denied;
                    // Trusted is published together with the facts that are read next.
                    if trust != Trust::Trusted {
                        self.record(&udid, generation, Report { trust, facts: None })
                            .await;
                    }
                    if let Some(reply) = reply {
                        prompted = Some(Instant::now());
                        let _ = reply.send(answer);
                    }
                    if trust == Trust::Trusted {
                        step = Step::Probe;
                        continue;
                    }
                    trust
                }
                Step::Forget(reply) => {
                    let _ = reply.send(self.bus.forget(&udid).await);
                    declined = false;
                    step = Step::Probe;
                    continue;
                }
            };
            trusted = trust == Trust::Trusted;
            // A locked device shows the prompt only after its passcode was entered.
            let waiting = matches!(trust, Trust::Pending | Trust::Locked)
                && prompted.is_some_and(|since| since.elapsed() < self.timing.prompt_limit);
            if !waiting {
                prompted = None;
            }
            let pause = match trust {
                _ if waiting => self.timing.prompt,
                Trust::Trusted => self.timing.steady,
                _ => self.timing.attention,
            };
            step = tokio::select! {
                command = inbox.recv() => match command {
                    None => return,
                    Some(Command::Refresh) if waiting => Step::Ask(None),
                    Some(Command::Refresh) => Step::Probe,
                    Some(Command::Trust(reply)) => Step::Ask(Some(reply)),
                    Some(Command::Forget(reply)) => Step::Forget(reply),
                },
                () = sleep(pause) => if waiting { Step::Ask(None) } else { Step::Probe },
            };
        }
    }

    async fn probe(&self, udid: &str) -> Report {
        self.bus.probe(udid).await.unwrap_or_else(|error| {
            // Repeated checks would otherwise fill the log with the same line.
            let known = self
                .lock()
                .sessions
                .get(udid)
                .is_some_and(|s| s.report.trust == Trust::Unreachable);
            if !known {
                tracing::warn!(device = %mask(udid), %error, "device check failed");
            }
            Report {
                trust: Trust::Unreachable,
                facts: None,
            }
        })
    }

    /// Off the async threads, because the store can be busy with a large import.
    async fn record(self: &Arc<Self>, udid: &str, generation: u64, report: Report) {
        let (hub, udid) = (self.clone(), udid.to_owned());
        let work = move || hub.record_now(&udid, generation, report);
        if let Err(error) = tokio::task::spawn_blocking(work).await {
            tracing::error!(%error, "could not record a device");
        }
    }

    /// Ignores results that belong to an attachment that has ended.
    fn record_now(&self, udid: &str, generation: u64, report: Report) {
        let mut state = self.lock();
        let Some(session) = state
            .sessions
            .get_mut(udid)
            .filter(|s| s.generation == generation)
        else {
            return;
        };
        let facts = report.facts.clone();
        session.report = report;
        if let Some(facts) = facts {
            let store = lock(&self.store);
            let mut kept = store.remember(udid, &facts, now());
            if let Some(space) = space_of(&facts) {
                kept = kept.and_then(|()| store.record_space(udid, &space));
            }
            if let Err(error) = kept {
                tracing::error!(%error, "could not remember a device");
            }
            drop(store);
            self.reload(&mut state);
        }
        self.publish(&state);
    }

    fn publish(&self, state: &State) {
        // Connection order keeps a device in place while others come and go.
        let mut sessions: Vec<_> = state.sessions.iter().collect();
        sessions.sort_by_key(|(_, session)| session.generation);
        let connected = sessions
            .into_iter()
            .map(|(udid, session)| ConnectedDevice {
                udid: udid.clone(),
                masked_id: mask(udid),
                link: if session.links.contains(&Link::Usb) {
                    Link::Usb
                } else {
                    session.links.first().copied().unwrap_or(Link::Unknown)
                },
                trust: session.report.trust,
                facts: session.report.facts.clone(),
            })
            .collect();
        self.published.send_if_modified(|current| {
            let mut next = Snapshot {
                revision: current.revision,
                simulated: self.simulated,
                bus: state.bus.clone(),
                connected,
                remembered: state.remembered.clone(),
                imports: state.imports.clone(),
                clipboard: state.clipboard.clone(),
                desktop: state.desktop,
                upkeep: state.upkeep.clone(),
                wireless: state.wireless.clone(),
                handoff: state.handoff.clone(),
                mirror: state.mirror.clone(),
                explorer: state.explorer.clone(),
                backups: state.backups.clone(),
                rules: state.rules.clone(),
                export: state.export.clone(),
                drives: state.drives.clone(),
            };
            if *current == next {
                return false;
            }
            next.revision += 1;
            *current = next;
            true
        });
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
}

/// Absent when the device did not tell.
pub(crate) fn space_of(facts: &Facts) -> Option<Space> {
    let (Reading::Known(total), Reading::Known(free)) = (&facts.capacity_bytes, &facts.free_bytes)
    else {
        return None;
    };
    Some(Space {
        at: now(),
        total: *total,
        free: *free,
    })
}

/// A panic elsewhere never leaves these values half changed, so they stay usable.
pub(crate) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A row that cannot be read does not stop the service. It is left as it is until the
/// person saves their settings.
pub(crate) fn stored_settings(store: &Store) -> Settings {
    store.settings().unwrap_or_else(|error| {
        tracing::error!(%error, "the settings cannot be read, the defaults are used");
        Settings::default()
    })
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn storage(error: StoreError) -> Failure {
    tracing::error!(%error, "storage failed");
    Failure {
        code: ErrorCode::Internal,
        message: "Orchard could not use its database. Check free space and permissions in the data folder.".into(),
    }
}

fn failure(error: &DeviceError) -> Failure {
    let (code, message) = match error {
        DeviceError::Gone => (
            ErrorCode::DeviceGone,
            "The device was disconnected before it finished answering. Connect it again to see whether it trusts this computer.".to_owned(),
        ),
        DeviceError::Timeout => (
            ErrorCode::DeviceTimeout,
            "The device did not answer. Unlock it, reconnect the cable and try again.".to_owned(),
        ),
        DeviceError::Bus(reason) => (
            ErrorCode::BusUnavailable,
            format!("The USB device service (usbmuxd) cannot be reached: {reason}."),
        ),
        DeviceError::Protocol(reason) => (
            ErrorCode::Internal,
            format!("The device answered unexpectedly: {reason}."),
        ),
    };
    Failure { code, message }
}

#[cfg(all(test, feature = "simulation"))]
mod tests {
    use super::*;
    use crate::simulation::SimulatedBus;

    fn hub(store: &Arc<Mutex<Store>>) -> Arc<Hub> {
        Hub::new(
            Arc::new(SimulatedBus::default()),
            store.clone(),
            Timing::default(),
            true,
        )
        .unwrap()
    }

    #[test]
    fn an_unreadable_row_gives_the_defaults_and_stays_until_the_person_saves() {
        let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
        lock(&store).set_value("app", &"nonsense").unwrap();
        let hub = hub(&store);
        assert_eq!(hub.settings().unwrap(), Settings::default());
        assert_eq!(*hub.settings_changes().borrow(), Settings::default());
        assert!(lock(&store).settings().is_err());
        let wanted = Settings {
            accent_hue: 10,
            ..Settings::default()
        };
        hub.save_settings(&wanted).unwrap();
        assert_eq!(lock(&store).settings().unwrap(), wanted);
    }

    #[test]
    fn saves_that_race_end_with_the_same_settings_in_the_store_and_on_the_desktop() {
        let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
        let hub = hub(&store);
        for _ in 0..30 {
            let saves: Vec<_> = (0..8_u8)
                .map(|n| {
                    let hub = hub.clone();
                    std::thread::spawn(move || {
                        let mut settings = Settings::default();
                        settings.desktop.tray = n & 1 != 0;
                        settings.desktop.notifications = n & 2 != 0;
                        settings.desktop.shortcuts = n & 4 != 0;
                        hub.save_settings(&settings).unwrap();
                    })
                })
                .collect();
            for save in saves {
                save.join().unwrap();
            }
            let stored = lock(&store).settings().unwrap().desktop;
            assert_eq!(stored, hub.settings_changes().borrow().desktop);
        }
    }
}
