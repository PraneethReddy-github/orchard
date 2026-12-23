//! Runs the rules of the person. Each step only begins after the one before it proved its work.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, TimeZone};
use orchard_core::backup::Backup;
use orchard_core::catalog::Filter;
use orchard_core::copy::OnConflict;
use orchard_core::protocol::{
    BackupWork, ErrorCode, ExportWhat, Failure, FolderState, Snapshot, Started,
};
use orchard_core::rules::{
    Action, Cause, Condition, Rule, RulesState, Run, RunState, Trigger, is_sound, is_whole,
    only_adds,
};
use orchard_core::store::{JobState, JobSummary, Selection, Store, StoreError};

use crate::backups::Backups;
use crate::exporter::Exporter;
use crate::gallery::Gallery;
use crate::hub::{Hub, lock, now, storage};
use crate::importer::Importer;
use crate::keeper::Keeper;

const SHOWN_RUNS: usize = 40;
const MOST_RULES: usize = 50;
/// How often the clock and the networks are looked at.
const LOOK: Duration = Duration::from_secs(30);
/// Pauses before a step that could not begin is tried again.
const AGAIN: [u32; 4] = [1, 4, 24, 120];
/// How long an import may wait for its device or drive before the rule lets go of it.
const PATIENCE: u32 = 120;
/// Imports that one step follows until nothing new is left.
const MOST_IMPORTS: usize = 20;
/// A rule makes no other backup sooner, or a loose cable would push the older ones out. Less
/// than a day, so that a daily rule never skips one.
const BACKUP_AGE: i64 = 20 * 60 * 60 * 1000;

pub struct Rules {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    importer: Arc<Importer>,
    keeper: Arc<Keeper>,
    gallery: Arc<Gallery>,
    exporter: Arc<Exporter>,
    backups: Arc<Backups>,
    /// The unit of the pauses. Tests make it short.
    pause: Duration,
    /// The service ends. What runs is left to be taken up again.
    closing: AtomicBool,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// By rule. One runs once at a time.
    running: HashMap<String, Arc<AtomicBool>>,
    /// What came up while a rule was running. It begins once more after that.
    waiting: HashMap<String, Cause>,
    /// Folders and devices that a rule works on. What it does to them begins no other rule, or
    /// two rules could keep each other going for ever.
    held: HashSet<String>,
    /// The causes that ends of such work have.
    own: HashSet<String>,
    networks: Vec<String>,
}

/// Why a run does not go on.
enum End {
    Stopped,
    Failed(String),
    NeedsPerson(String),
}

type Step = Result<String, End>;

impl From<Failure> for End {
    fn from(failure: Failure) -> Self {
        match failure.code {
            ErrorCode::NeedsConfirmation => Self::NeedsPerson(failure.message),
            _ => Self::Failed(failure.message),
        }
    }
}

fn may_pass(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::Busy
            | ErrorCode::NotScanned
            | ErrorCode::ArchiveUnavailable
            | ErrorCode::DeviceTimeout
            | ErrorCode::BusUnavailable
            // Unlocking the device or plugging it in again helps.
            | ErrorCode::UnknownDevice
            | ErrorCode::DeviceGone
    )
}

impl Rules {
    #[expect(clippy::too_many_arguments, reason = "a rule can reach all of them")]
    pub fn new(
        hub: Arc<Hub>,
        store: Arc<Mutex<Store>>,
        importer: Arc<Importer>,
        keeper: Arc<Keeper>,
        gallery: Arc<Gallery>,
        exporter: Arc<Exporter>,
        backups: Arc<Backups>,
        pause: Duration,
    ) -> Result<Arc<Self>, StoreError> {
        lock(&store).end_cut_runs(now())?;
        let rules = Arc::new(Self {
            hub,
            store,
            importer,
            keeper,
            gallery,
            exporter,
            backups,
            pause,
            closing: AtomicBool::new(false),
            inner: Mutex::default(),
        });
        rules.publish();
        Ok(rules)
    }

    /// Looks at everything that changes, until the service ends.
    pub async fn run(self: Arc<Self>) {
        let mut snapshots = self.hub.subscribe();
        // Devices that are there already count as new, because nobody looked before.
        let mut before = snapshots.borrow().clone();
        before.connected.clear();
        let mut look = tokio::time::interval(LOOK);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let mut networks = None;
            tokio::select! {
                changed = snapshots.changed() => if changed.is_err() { return },
                _ = look.tick() => if self.cares_for_networks() {
                    networks = networks_now().await;
                },
            }
            let after = snapshots.borrow_and_update().clone();
            let old_networks = {
                let mut inner = lock(&self.inner);
                let old = inner.networks.clone();
                if let Some(new) = networks {
                    inner.networks = new;
                }
                (old, inner.networks.clone())
            };
            let time = Local::now();
            for (rule, since) in self.rules() {
                let since = Local.timestamp_millis_opt(since).single().unwrap_or(time);
                let networks = (&old_networks.0[..], &old_networks.1[..]);
                for cause in rule.due(&before, &after, networks, time, since) {
                    if self.is_own(&rule, &cause) {
                        continue;
                    }
                    match self.begin(&rule, cause.clone()) {
                        Err(failure) if failure.code == ErrorCode::Busy => {
                            self.wait(&rule, cause);
                        }
                        Err(failure) => {
                            tracing::warn!(error = %failure, "a rule could not begin");
                        }
                        Ok(()) => {}
                    }
                }
            }
            before = after;
        }
    }

    /// Only the newest cause waits, because one more run covers all of them.
    fn wait(self: &Arc<Self>, rule: &Rule, cause: Cause) {
        let ended = {
            let mut inner = lock(&self.inner);
            inner.waiting.insert(rule.id.clone(), cause);
            !inner.running.contains_key(&rule.id)
        };
        if ended {
            self.begin_waiting(&rule.id);
        }
    }

    fn begin_waiting(self: &Arc<Self>, id: &str) {
        let Some(cause) = lock(&self.inner).waiting.remove(id) else {
            return;
        };
        // It may have been changed or removed since.
        let rule = self.rules().into_iter().find(|(r, _)| r.id == id && r.on);
        if let Some((rule, _)) = rule
            && let Err(failure) = self.begin(&rule, cause)
        {
            tracing::warn!(error = %failure, "a rule could not begin again");
        }
    }

    pub fn stop_all(&self) {
        self.closing.store(true, Ordering::Relaxed);
        for stop in lock(&self.inner).running.values() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn save(&self, rule: &Rule) -> Result<(), Failure> {
        let refused = |message| Failure {
            code: ErrorCode::BadRequest,
            message,
        };
        rule.validate().map_err(refused)?;
        if uuid::Uuid::parse_str(&rule.id).is_err() {
            return Err(refused("A rule needs an identifier.".into()));
        }
        {
            let store = lock(&self.store);
            let known = store.rules().map_err(storage)?;
            if known.len() >= MOST_RULES && known.iter().all(|(r, _)| r.id != rule.id) {
                return Err(refused(format!("There can be up to {MOST_RULES} rules.")));
            }
            // What was imported has to be what the second copy gets.
            let imports: Vec<_> = rule
                .actions
                .iter()
                .filter_map(|action| match action {
                    Action::Import { archive } => Some(archive),
                    _ => None,
                })
                .collect();
            let replicas = store.replicas().map_err(storage)?;
            let is_other = |action: &Action| {
                matches!(action, Action::Replicate { replica } if replicas
                    .iter()
                    .any(|r| r.id == *replica && !imports.contains(&&r.archive)))
            };
            if !imports.is_empty() && rule.actions.iter().any(is_other) {
                return Err(refused(
                    "This second copy belongs to another archive than the import.".into(),
                ));
            }
            store.save_rule(rule, now()).map_err(storage)?;
        }
        self.publish();
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<(), Failure> {
        self.stop(id);
        lock(&self.store).remove_rule(id).map_err(storage)?;
        self.publish();
        Ok(())
    }

    pub fn stop(&self, id: &str) {
        let mut inner = lock(&self.inner);
        inner.waiting.remove(id);
        if let Some(stop) = inner.running.get(id) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Begins a rule because a person wants it now.
    pub fn run_now(self: &Arc<Self>, id: &str, device: Option<String>) -> Result<(), Failure> {
        let rule = self.rules().into_iter().find(|(rule, _)| rule.id == id);
        let (rule, _) = rule.ok_or_else(|| Failure {
            code: ErrorCode::BadRequest,
            message: "This rule is gone.".into(),
        })?;
        let device = self.device_for(&rule, device)?;
        let key = format!("asked {}", uuid::Uuid::new_v4());
        self.begin(&rule, Cause { device, key })
    }

    /// What would happen now, step by step. Not for the threads that run tasks.
    pub fn preview(&self, rule: &Rule, device: Option<String>) -> Result<Vec<String>, Failure> {
        rule.validate().map_err(|message| Failure {
            code: ErrorCode::BadRequest,
            message,
        })?;
        let device = self.device_for(rule, device)?;
        let snapshot = self.hub.snapshot();
        let networks = if rule.uses_networks() {
            let asked = tokio::runtime::Handle::current().block_on(networks_now());
            asked.unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut lines = Vec::new();
        if let Some(unmet) = rule.unmet(&snapshot, device.as_deref(), &networks) {
            lines.push(format!("It would not begin now: {unmet}"));
        }
        for action in &rule.actions {
            lines.push(match action {
                Action::Import { archive } => {
                    let library = device
                        .as_ref()
                        .and_then(|udid| snapshot.imports.media.get(udid)?.library.clone());
                    let used = snapshot.imports.archives.first().map(|a| &a.id);
                    match library {
                        Some(l) if used == Some(archive) => {
                            format!("Imports {} new files.", l.new_files)
                        }
                        _ => "Imports everything that is not in the archive.".into(),
                    }
                }
                Action::Check { .. } => "Reads every file and compares it.".into(),
                Action::Organize { folder, template } => {
                    format!("Copies saved originals to {folder}, named like {template}.")
                }
                Action::Replicate { replica } => {
                    let state = snapshot.upkeep.folders.get(replica);
                    if state.is_some_and(|s| s.synced.is_some()) {
                        "Adds new files to the second copy. Stops if anything else differs.".into()
                    } else {
                        "Stops here: compare this second copy and apply it once yourself.".into()
                    }
                }
                Action::BackUp => {
                    let made = &snapshot.backups.made;
                    if is_backed_up(made, device.as_deref().unwrap_or_default()) {
                        BACKED_UP.into()
                    } else {
                        "Backs up the device, which may ask for its passcode.".into()
                    }
                }
                Action::Notify => "Tells you when it is done.".into(),
            });
        }
        Ok(lines)
    }

    /// The device that a rule by hand is about.
    fn device_for(&self, rule: &Rule, asked: Option<String>) -> Result<Option<String>, Failure> {
        let wanted = match &rule.trigger {
            Trigger::Connected { device }
            | Trigger::NewMedia { device }
            | Trigger::BackedUp { device } => device.clone(),
            _ => return Ok(None),
        };
        let connected = self.hub.snapshot().connected;
        let mut fitting = connected.iter().filter(|d| {
            [&wanted, &asked]
                .iter()
                .all(|w| w.as_ref().is_none_or(|w| *w == d.udid))
        });
        match (fitting.next(), fitting.next()) {
            (Some(one), None) => Ok(Some(one.udid.clone())),
            (None, _) => Err(Failure {
                code: ErrorCode::UnknownDevice,
                message: "Connect the device first.".into(),
            }),
            _ => Err(Failure {
                code: ErrorCode::BadRequest,
                message: "Several devices are connected. Choose one.".into(),
            }),
        }
    }

    fn rules(&self) -> Vec<(Rule, i64)> {
        lock(&self.store).rules().unwrap_or_else(|error| {
            tracing::error!(%error, "rules could not be read");
            Vec::new()
        })
    }

    fn is_own(&self, rule: &Rule, cause: &Cause) -> bool {
        let inner = lock(&self.inner);
        let target = match &rule.trigger {
            Trigger::Checked { folder } => Some(folder),
            Trigger::BackedUp { .. } => cause.device.as_ref(),
            // Only for the rule that asked for this list. Others may care about it.
            Trigger::NewMedia { .. } => Some(&rule.id),
            _ => None,
        };
        target.is_some_and(|target| inner.held.contains(target)) || inner.own.contains(&cause.key)
    }

    fn begin(self: &Arc<Self>, rule: &Rule, cause: Cause) -> Result<(), Failure> {
        let snapshot = self.hub.snapshot();
        let name = cause.device.as_ref().and_then(|udid| {
            let device = snapshot.connected.iter().find(|d| d.udid == *udid)?;
            Some(device.facts.as_ref()?.name.clone())
        });
        let mut run = Run {
            id: 0,
            rule: rule.id.clone(),
            name: rule.name.clone(),
            device: name,
            began: now(),
            ended: None,
            state: RunState::Running,
            steps: Vec::new(),
            problem: None,
            tell: rule.actions.contains(&Action::Notify),
        };
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut inner = lock(&self.inner);
            if inner.running.contains_key(&rule.id) {
                return Err(Failure {
                    code: ErrorCode::Busy,
                    message: "This rule is running already.".into(),
                });
            }
            let began = lock(&self.store)
                .begin_run(&run, &cause.key)
                .map_err(storage)?;
            let Some(id) = began else { return Ok(()) };
            run.id = id;
            inner.running.insert(rule.id.clone(), stop.clone());
        }
        self.publish();
        let (rules, rule) = (self.clone(), rule.clone());
        tokio::spawn(async move {
            // Its own task, so that a bug in a step cannot leave the rule running for ever.
            let steps = {
                let (rules, rule, stop) = (rules.clone(), rule.clone(), stop.clone());
                let mut run = run.clone();
                tokio::spawn(async move {
                    rules
                        .steps(&rule, cause.device.as_deref(), &mut run, &stop)
                        .await;
                    run
                })
            };
            let mut run = steps.await.unwrap_or_else(|error| {
                tracing::error!(%error, "a rule ended early");
                Run {
                    state: RunState::Failed,
                    problem: Some("Something went wrong inside the service.".into()),
                    ..run
                }
            });
            // The next start of the service finds it as cut off.
            if rules.closing.load(Ordering::Relaxed) && run.state == RunState::Stopped {
                return;
            }
            run.ended = Some(now());
            rules.save_run(&run);
            lock(&rules.inner).running.remove(&rule.id);
            rules.publish();
            rules.begin_waiting(&rule.id);
        });
        Ok(())
    }

    async fn steps(&self, rule: &Rule, device: Option<&str>, run: &mut Run, stop: &AtomicBool) {
        let networks = if rule
            .conditions
            .iter()
            .any(|c| matches!(c, Condition::Network { .. }))
        {
            networks_now().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        if let Some(unmet) = rule.unmet(&self.hub.snapshot(), device, &networks) {
            run.state = RunState::NotNow;
            run.problem = Some(unmet);
            return;
        }
        for action in &rule.actions {
            let done = match action {
                Action::Import { archive } => self.import(rule, device, archive, stop).await,
                Action::Check { folder } => self.check(folder, stop).await,
                Action::Organize { folder, template } => {
                    self.organize(folder, template, stop).await
                }
                Action::Replicate { replica } => self.replicate(replica, stop).await,
                Action::BackUp => self.back_up(device, stop).await,
                Action::Notify => continue,
            };
            let (state, problem) = match done {
                Ok(proven) => {
                    run.steps.push(proven);
                    self.save_run(run);
                    self.publish();
                    continue;
                }
                Err(End::Stopped) => (RunState::Stopped, None),
                Err(End::Failed(why)) => (RunState::Failed, Some(why)),
                Err(End::NeedsPerson(why)) => (RunState::NeedsPerson, Some(why)),
            };
            (run.state, run.problem) = (state, problem);
            return;
        }
        run.state = RunState::Done;
    }

    async fn import(
        &self,
        rule: &Rule,
        device: Option<&str>,
        archive: &str,
        stop: &AtomicBool,
    ) -> Step {
        let udid = device.ok_or_else(|| End::Failed("There is no device.".into()))?;
        // The list this asks for must not begin the same rule once more.
        let _held = self.hold(&rule.id);
        let began = now();
        self.started(stop, || self.importer.rescan(udid)).await?;
        // The old list would miss what was taken since.
        let listed = self.until(stop, |s| {
            let media = s.imports.media.get(udid);
            let library = media.and_then(|m| m.library.as_ref());
            if library.is_some_and(|l| l.scanned >= began) {
                return Some(Ok(()));
            }
            let is_gone = s.connected.iter().all(|d| d.udid != udid);
            let gone = is_gone.then(|| "The device is no longer connected.".to_owned());
            let problem = media.and_then(|m| m.problem.clone()).or(gone);
            problem.map(|problem| Err(End::Failed(problem)))
        });
        listed.await.ok_or(End::Stopped)??;
        let mut imported = 0;
        // An import leaves out what others still have to bring, so this goes on until nothing
        // is new.
        for _ in 0..MOST_IMPORTS {
            let started = self
                .started(stop, || {
                    self.importer
                        .start(udid, archive, &Selection::New, OnConflict::KeepBoth)
                })
                .await?;
            let (job, is_ours) = match started {
                Started::NothingNew if imported == 0 => {
                    return Ok("Nothing new to import.".into());
                }
                Started::NothingNew => {
                    return Ok(format!("{imported} files imported and verified."));
                }
                Started::ScanIncomplete => {
                    return Err(End::Failed(
                        "The device could not be read completely.".into(),
                    ));
                }
                Started::Queued { job } => (job, true),
                // For example the import of a run that was cut off.
                Started::AlreadyQueued => {
                    let snapshot = self.hub.snapshot();
                    let open = snapshot.imports.jobs.iter().find(|job| {
                        job.device == udid && job.archive == archive && job.finished.is_none()
                    });
                    match open {
                        Some(open) => (open.id, false),
                        // It ended just now.
                        None => continue,
                    }
                }
            };
            let ended = self.import_ended(job, stop).await;
            if matches!(ended, Err(End::Stopped))
                && is_ours
                && !self.closing.load(Ordering::Relaxed)
            {
                let _ = self.importer.cancel(job);
            }
            let ended = ended?;
            is_whole(&ended).map_err(End::Failed)?;
            imported += ended.imported;
        }
        Err(End::Failed("There was always something new left.".into()))
    }

    async fn import_ended(&self, job: i64, stop: &AtomicBool) -> Result<JobSummary, End> {
        let of = |s: &Snapshot| s.imports.jobs.iter().find(|j| j.id == job).cloned();
        let is_idle = |job: &JobSummary| matches!(job.state, JobState::Waiting | JobState::Paused);
        let is_over = |job: &JobSummary| {
            matches!(
                job.state,
                JobState::Done | JobState::Incomplete | JobState::Cancelled
            )
        };
        loop {
            let seen = self.until(stop, |s| of(s).filter(|j| is_over(j) || is_idle(j)));
            let seen = seen.await.ok_or(End::Stopped)?;
            if is_over(&seen) {
                return Ok(seen);
            }
            let goes_on = self.until(stop, |s| of(s).filter(|j| !is_idle(j)));
            match tokio::time::timeout(self.pause * PATIENCE, goes_on).await {
                Ok(Some(_)) => {}
                Ok(None) => return Err(End::Stopped),
                Err(_) => {
                    return Err(End::NeedsPerson(
                        "The import is paused, or waits for the device or the drive. It can still go on, and this rule begins again when it is due the next time."
                            .into(),
                    ));
                }
            }
        }
    }

    async fn check(&self, folder: &str, stop: &AtomicBool) -> Step {
        let _held = self.hold(folder);
        let began = now();
        self.started(stop, || {
            self.reach(folder)?;
            self.keeper.check(folder, true)
        })
        .await?;
        let state = self.idle_folder(folder, stop).await?;
        let checked = state.checked.filter(|checked| checked.at >= began);
        let checked = checked.ok_or_else(|| End::Failed("The check gave no result.".into()))?;
        lock(&self.inner)
            .own
            .insert(format!("checked {folder} {}", checked.at));
        is_sound(&checked).map_err(End::Failed)?;
        Ok(format!("{} files read and sound.", checked.files))
    }

    async fn replicate(&self, replica: &str, stop: &AtomicBool) -> Step {
        let known = self.hub.snapshot().upkeep.folders.get(replica).cloned();
        if known.is_none_or(|state| state.synced.is_none()) {
            return Err(End::NeedsPerson(
                "Compare this second copy and apply it once yourself. After that the rule can go on."
                    .into(),
            ));
        }
        self.started(stop, || {
            self.reach(replica)?;
            self.keeper.preview(replica, false)
        })
        .await?;
        let state = self.idle_folder(replica, stop).await?;
        let plan = state
            .plan
            .ok_or_else(|| End::Failed("The comparison gave no result.".into()))?;
        only_adds(&plan.totals).map_err(End::NeedsPerson)?;
        if plan.totals.new == 0 {
            return Ok("The second copy has everything.".into());
        }
        let began = now();
        self.keeper.apply(replica, plan.number, false)?;
        let state = self.idle_folder(replica, stop).await?;
        let synced = state.synced.filter(|synced| synced.at >= began);
        let synced = synced.ok_or_else(|| End::Failed("The copy gave no result.".into()))?;
        // Files that only have another date hold the right contents, and are left as they are.
        let left = synced
            .left
            .saturating_sub(plan.totals.timestamp_only as u64);
        let missing = left + synced.failed + synced.not_reached;
        if missing > 0 || synced.ended.is_some() {
            return Err(End::Failed(format!("{missing} files were not copied.")));
        }
        Ok(format!(
            "{} files added to the second copy.",
            synced.written
        ))
    }

    async fn organize(&self, folder: &str, template: &str, stop: &AtomicBool) -> Step {
        let began = |number: Option<u32>| async move {
            self.started(stop, || {
                let state = self.hub.snapshot().export;
                if let Some(number) = number {
                    return self.exporter.apply(number);
                }
                // Somebody may be looking at this plan.
                if state.task.is_some() || state.plan.is_some() {
                    return Err(Failure {
                        code: ErrorCode::Busy,
                        message: "Another export waits for you.".into(),
                    });
                }
                is_there(folder)?;
                let assets = self.gallery.saved(&Filter::default())?;
                let what = ExportWhat::Originals {
                    template: template.into(),
                    utc: false,
                };
                self.exporter.start(assets, folder, what)
            })
            .await?;
            let ended = self
                .until(stop, |s| s.export.task.is_none().then(|| s.export.clone()))
                .await;
            if ended.is_none() {
                self.exporter.stop();
            }
            let ended = ended.ok_or(End::Stopped)?;
            match &ended.problem {
                Some(problem) => Err(End::Failed(problem.clone())),
                None => Ok(ended),
            }
        };
        let planned = began(None).await?;
        let plan = planned
            .plan
            .ok_or_else(|| End::Failed("There is no plan for the names.".into()))?;
        let done = began(Some(plan.number)).await?;
        let result = done
            .result
            .ok_or_else(|| End::Failed("Organizing gave no result.".into()))?;
        if result.stopped {
            return Err(End::Stopped);
        }
        if result.failed + result.not_reached > 0 {
            return Err(End::Failed(format!(
                "{} files could not be organized.",
                result.failed + result.not_reached
            )));
        }
        self.exporter.dismiss();
        Ok(format!(
            "{} files organized, {} were there.",
            result.made, result.present
        ))
    }

    async fn back_up(&self, device: Option<&str>, stop: &AtomicBool) -> Step {
        let udid = device.ok_or_else(|| End::Failed("There is no device.".into()))?;
        if is_backed_up(&self.hub.snapshot().backups.made, udid) {
            return Ok(BACKED_UP.into());
        }
        let _held = self.hold(udid);
        let began = now();
        self.started(stop, || self.backups.start(udid, false))
            .await?;
        let ended = self
            .until(stop, |s| {
                let is_ours = |t: &orchard_core::protocol::BackupTask| t.udid == udid;
                (!s.backups.task.as_ref().is_some_and(is_ours))
                    .then(|| s.backups.ended.get(udid).cloned())
            })
            .await;
        if ended.is_none() {
            self.backups.stop();
        }
        let ended = ended.ok_or(End::Stopped)?;
        // Somebody stopped it if it left no end.
        let ended = ended
            .filter(|end| end.at >= began && end.work == BackupWork::Make)
            .ok_or(End::Stopped)?;
        lock(&self.inner)
            .own
            .insert(format!("backup {udid} {}", ended.at));
        match ended.problem {
            None => Ok("The device is backed up.".into()),
            Some(problem) => Err(End::Failed(problem)),
        }
    }

    /// Begins something, and tries again a few times if it only cannot begin now.
    async fn started<T>(
        &self,
        stop: &AtomicBool,
        begin: impl Fn() -> Result<T, Failure>,
    ) -> Result<T, End> {
        for pause in AGAIN {
            if stop.load(Ordering::Relaxed) {
                return Err(End::Stopped);
            }
            // These read folders, and a drive may not answer at once.
            match tokio::task::block_in_place(&begin) {
                Err(failure) if may_pass(failure.code) => {
                    let wait = self.pause * pause;
                    let _ = tokio::time::timeout(wait, stopped(stop)).await;
                }
                other => return other.map_err(End::from),
            }
        }
        tokio::task::block_in_place(&begin).map_err(End::from)
    }

    async fn idle_folder(&self, id: &str, stop: &AtomicBool) -> Result<FolderState, End> {
        let idle = self
            .until(stop, |s| {
                let state = s.upkeep.folders.get(id)?;
                state.task.is_none().then(|| state.clone())
            })
            .await;
        if idle.is_none() {
            self.keeper.stop(id);
        }
        let idle = idle.ok_or(End::Stopped)?;
        match &idle.problem {
            Some(problem) => Err(End::Failed(problem.clone())),
            None => Ok(idle),
        }
    }

    /// `None` if the run is stopped before.
    async fn until<T>(
        &self,
        stop: &AtomicBool,
        wanted: impl Fn(&Snapshot) -> Option<T>,
    ) -> Option<T> {
        let mut snapshots = self.hub.subscribe();
        loop {
            if let Some(found) = wanted(&snapshots.borrow_and_update()) {
                return Some(found);
            }
            tokio::select! {
                changed = snapshots.changed() => changed.ok()?,
                () = stopped(stop) => return None,
            }
        }
    }

    fn hold(&self, target: &str) -> Held<'_> {
        lock(&self.inner).held.insert(target.to_owned());
        Held(self, target.to_owned())
    }

    /// Whether the drive of an archive or a second copy is there.
    fn reach(&self, id: &str) -> Result<(), Failure> {
        let snapshot = self.hub.snapshot();
        let archives = snapshot.imports.archives.iter().map(|a| (&a.id, &a.path));
        let replicas = snapshot.upkeep.replicas.iter().map(|r| (&r.id, &r.path));
        let path = archives.chain(replicas).find(|(known, _)| *known == id);
        path.map_or(Ok(()), |(_, path)| is_there(path))
    }

    fn cares_for_networks(&self) -> bool {
        self.rules().iter().any(|(rule, _)| rule.uses_networks())
    }

    fn save_run(&self, run: &Run) {
        if let Err(error) = lock(&self.store).save_run(run) {
            tracing::error!(%error, "the history of a rule could not be saved");
        }
    }

    fn publish(&self) {
        // Held, so that an older state never replaces a newer one.
        let _inner = lock(&self.inner);
        let rules = self.rules().into_iter().map(|(rule, _)| rule).collect();
        let runs = lock(&self.store).runs(SHOWN_RUNS).unwrap_or_else(|error| {
            tracing::error!(%error, "the history of rules could not be read");
            Vec::new()
        });
        self.hub.set_rules(RulesState { rules, runs });
    }
}

struct Held<'a>(&'a Rules, String);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        lock(&self.0.inner).held.remove(&self.1);
    }
}

async fn stopped(stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Names of the connections of this computer, if they can be read.
async fn networks_now() -> Option<Vec<String>> {
    let asked = tokio::process::Command::new("nmcli")
        .args([
            "-t",
            "-e",
            "no",
            "-f",
            "NAME",
            "connection",
            "show",
            "--active",
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let answer = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&answer.stdout);
    answer
        .status
        .success()
        .then(|| text.lines().map(str::to_owned).collect())
}

const BACKED_UP: &str = "The device was backed up less than a day ago.";

fn is_backed_up(made: &[Backup], udid: &str) -> bool {
    let since = now() - BACKUP_AGE;
    let is_recent = |b: &Backup| b.udid == udid && (since..=now()).contains(&b.finished);
    made.iter().any(is_recent)
}

fn is_there(folder: &str) -> Result<(), Failure> {
    if Path::new(folder).is_dir() {
        return Ok(());
    }
    Err(Failure {
        code: ErrorCode::ArchiveUnavailable,
        message: format!("The folder {folder} is not there. Is its drive connected?"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_recent_backup_of_the_same_device_counts() {
        let made = |udid: &str, age: i64| Backup {
            id: "b".into(),
            udid: udid.into(),
            device: "Phone".into(),
            os_version: "26.1".into(),
            started: 0,
            finished: now() - age,
            encrypted: false,
            files: 1,
            bytes: 1,
            new_bytes: 1,
            absent: Some(0),
            checked: None,
            computer: None,
        };
        assert!(is_backed_up(&[made("d", 60_000)], "d"));
        assert!(!is_backed_up(&[made("other", 60_000)], "d"));
        assert!(!is_backed_up(&[made("d", BACKUP_AGE + 60_000)], "d"));
        // A clock that was wrong must not keep a rule from its backups.
        assert!(!is_backed_up(&[made("d", -3_600_000)], "d"));
    }
}
