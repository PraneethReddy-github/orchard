//! Care for archives: checking them, and keeping second copies up to date.
//!
//! Every task runs on its own thread, one at a time for each folder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orchard_core::protocol::{
    CheckResult, ErrorCode, Failure, FolderState, PlanSummary, ReplicaRecord, SyncResult, Task,
    TaskKind, Upkeep, UpkeepItem, What,
};
use orchard_core::replica::{
    self, Action, Choices, Class, Displaced, Options, Outcome, Plan, ReplicaError, Report,
};
use orchard_core::store::{Store, StoreError};
use orchard_core::verify::{self, Checked, Depth, Problem};

use crate::hub::{Hub, lock, now, storage};
use crate::importer::usable_folder;

const PROGRESS: Duration = Duration::from_millis(250);
/// FAT keeps times in steps of two seconds.
pub const CLOCK_SLACK_NS: i64 = 2_000_000_000;
const PAGE: usize = 500;
/// A reply stops after about this much text, however few entries that is.
const PAGE_TEXT: usize = 512 * 1024;

pub struct Keeper {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    /// By the id of an archive or a second copy.
    folders: Mutex<HashMap<String, Folder>>,
}

#[derive(Default)]
struct Folder {
    task: Option<(Task, Arc<AtomicBool>)>,
    plan: Option<(PlanSummary, Plan)>,
    items: Vec<UpkeepItem>,
    /// Never used twice, so that an old window cannot apply a plan it does not show.
    plans: u32,
    problem: Option<String>,
    checked: Option<CheckResult>,
    synced: Option<SyncResult>,
}

/// What a finished task leaves behind.
#[derive(Default)]
struct Outcomes {
    items: Vec<UpkeepItem>,
    checked: Option<CheckResult>,
    synced: Option<SyncResult>,
    plan: Option<Plan>,
}

/// Why a task gave no result. Stopping it is no problem.
type Trouble = Option<String>;

impl Keeper {
    pub fn new(hub: Arc<Hub>, store: Arc<Mutex<Store>>) -> Result<Arc<Self>, StoreError> {
        let mut folders = HashMap::new();
        {
            let store = lock(&store);
            let archives = store.archives()?.into_iter().map(|a| a.id);
            for id in archives.chain(store.replicas()?.into_iter().map(|r| r.id)) {
                let (checked, synced) = store.upkeep(&id)?;
                let folder = Folder {
                    checked,
                    synced,
                    ..Folder::default()
                };
                folders.insert(id, folder);
            }
        }
        let keeper = Arc::new(Self {
            hub,
            store,
            folders: Mutex::new(folders),
        });
        keeper.publish();
        Ok(keeper)
    }

    /// Ends every task at its next safe point.
    pub fn stop_all(&self) {
        for folder in lock(&self.folders).values() {
            if let Some((_, stop)) = &folder.task {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn stop(&self, id: &str) {
        if let Some((_, stop)) = lock(&self.folders).get(id).and_then(|f| f.task.as_ref()) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn check(self: &Arc<Self>, id: &str, contents: bool) -> Result<(), Failure> {
        let path = self.path_of(id)?;
        self.start(id, TaskKind::Check, None, move |stop, tell, _| {
            let depth = if contents { Depth::Hash } else { Depth::Size };
            let checked = verify::verify(&path, depth, stop, &mut |done, total| {
                tell(done, Some(total), 0);
            })
            .map_err(|error| match error {
                verify::VerifyError::Stopped => None,
                other => Some(sentence(&other.to_string())),
            })?;
            Ok(Outcomes {
                checked: Some(result_of(&checked, contents)),
                items: problems(checked),
                ..Outcomes::default()
            })
        })
    }

    pub fn add_replica(
        &self,
        archive: &str,
        path: &str,
        confirmed: bool,
    ) -> Result<ReplicaRecord, Failure> {
        let unusable = |reason: String| Failure {
            code: ErrorCode::ArchiveUnavailable,
            message: format!("This folder cannot be used: {reason}."),
        };
        let folder = usable_folder(path).map_err(unusable)?;
        let primary = self.path_of(archive)?;
        let id = uuid::Uuid::new_v4().to_string();
        let id = match replica::create_replica(&primary, &folder, &id, confirmed) {
            Ok(()) => id,
            // Known from before, for example after it was removed from the list.
            Err(ReplicaError::AlreadyReplica) => {
                let (id, owner) = replica::identify(&folder).map_err(|e| unusable(words(&e)))?;
                if owner != archive {
                    return Err(unusable(words(&ReplicaError::WrongReplica)));
                }
                id
            }
            Err(error @ (ReplicaError::NotEmpty | ReplicaError::SameDrive)) => {
                return Err(Failure {
                    code: ErrorCode::NeedsConfirmation,
                    message: sentence(&words(&error)),
                });
            }
            Err(error) => return Err(unusable(words(&error))),
        };
        let record = ReplicaRecord {
            id,
            archive: archive.into(),
            path: folder.to_string_lossy().into_owned(),
        };
        lock(&self.store)
            .add_replica(&record, now())
            .map_err(storage)?;
        self.publish();
        Ok(record)
    }

    pub fn remove_replica(&self, id: &str) -> Result<(), Failure> {
        self.replica(id)?;
        let mut folders = lock(&self.folders);
        if folders.get(id).is_some_and(|f| f.task.is_some()) {
            return Err(busy());
        }
        lock(&self.store).remove_replica(id).map_err(storage)?;
        folders.remove(id);
        drop(folders);
        self.publish();
        Ok(())
    }

    pub fn preview(self: &Arc<Self>, id: &str, contents: bool) -> Result<(), Failure> {
        let record = self.replica(id)?;
        let primary = self.path_of(&record.archive)?;
        self.start(id, TaskKind::Preview, None, move |stop, tell, _| {
            let options = Options {
                hash: contents,
                clock_slack_ns: CLOCK_SLACK_NS,
            };
            let folder = Path::new(&record.path);
            let plan = replica::preview(&primary, folder, &options, stop, &mut |p| {
                tell(p.items, None, p.bytes);
            })
            .map_err(trouble)?;
            Ok(Outcomes {
                items: planned(&plan),
                plan: Some(plan),
                ..Outcomes::default()
            })
        })
    }

    pub fn apply(self: &Arc<Self>, id: &str, number: u32, displace: bool) -> Result<(), Failure> {
        let record = self.replica(id)?;
        let primary = self.path_of(&record.archive)?;
        self.start(
            id,
            TaskKind::Apply,
            Some(number),
            move |stop, tell, plan| {
                let plan =
                    plan.ok_or_else(|| Some("There was no comparison to apply.".to_owned()))?;
                let choices = Choices {
                    displace_replica_only: displace,
                };
                let total = Some(plan.entries.len());
                let folder = Path::new(&record.path);
                let run = run_name();
                let report =
                    replica::apply(&primary, folder, &plan, &choices, &run, stop, &mut |p| {
                        tell(p.items, total, p.bytes);
                    })
                    .map_err(trouble)?;
                Ok(Outcomes {
                    synced: Some(summary(&report)),
                    items: left_over(report),
                    ..Outcomes::default()
                })
            },
        )
    }

    /// The page, and whether more follow it.
    pub fn items(&self, id: &str, offset: usize, limit: usize) -> (Vec<UpkeepItem>, bool) {
        let folders = lock(&self.folders);
        let items = folders.get(id).map_or(&[][..], |f| &f.items);
        page(items.iter().skip(offset).cloned(), limit)
    }

    pub fn displaced(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<Displaced>, bool), Failure> {
        let record = self.replica(id)?;
        let found = replica::displaced(Path::new(&record.path)).map_err(|e| unavailable(&e))?;
        // The names of the runs are times.
        Ok(page(found.into_iter().rev().skip(offset), limit))
    }

    pub fn restore(&self, id: &str, run: &str, path: &str) -> Result<(), Failure> {
        let record = self.replica(id)?;
        let never = AtomicBool::new(false);
        let folder = Path::new(&record.path);
        replica::restore(folder, &record.archive, run, path, &never).map_err(|e| unavailable(&e))
    }

    /// Runs a task on its own thread unless the folder is busy. With `plan` the task
    /// gets the plan with this number, taken in the same step that takes the folder.
    fn start(
        self: &Arc<Self>,
        id: &str,
        kind: TaskKind,
        plan: Option<u32>,
        work: impl FnOnce(
            &AtomicBool,
            &mut dyn FnMut(usize, Option<usize>, u64),
            Option<Plan>,
        ) -> Result<Outcomes, Trouble>
        + Send
        + 'static,
    ) -> Result<(), Failure> {
        let stop = Arc::new(AtomicBool::new(false));
        let taken = {
            let mut folders = lock(&self.folders);
            let folder = folders.entry(id.into()).or_default();
            if folder.task.is_some() {
                return Err(busy());
            }
            let taken = match plan {
                None => None,
                Some(number) => match folder.plan.take() {
                    Some((shown, plan)) if shown.number == number => Some(plan),
                    other => {
                        folder.plan = other;
                        return Err(Failure {
                            code: ErrorCode::BadRequest,
                            message: "This comparison is out of date. Compare again.".into(),
                        });
                    }
                },
            };
            let task = Task {
                kind,
                files: 0,
                total: None,
                bytes: 0,
            };
            folder.task = Some((task, stop.clone()));
            folder.problem = None;
            folder.items = Vec::new();
            // Whatever starts ends the comparison on show: a list that belongs to
            // another task must not stand beside a button that applies it.
            folder.plan = None;
            taken
        };
        self.publish();
        let (keeper, id) = (self.clone(), id.to_owned());
        std::thread::spawn(move || {
            let mut told = Instant::now();
            let mut tell = |files: usize, total: Option<usize>, bytes: u64| {
                if told.elapsed() < PROGRESS {
                    return;
                }
                told = Instant::now();
                if let Some((task, _)) = lock(&keeper.folders)
                    .get_mut(&id)
                    .and_then(|f| f.task.as_mut())
                {
                    task.files = files as u64;
                    task.total = total.map(|t| t as u64);
                    task.bytes = bytes;
                }
                keeper.publish();
            };
            // A bug in one task must not leave its folder busy for good.
            let worked = std::panic::AssertUnwindSafe(|| work(&stop, &mut tell, taken));
            let result = std::panic::catch_unwind(worked)
                .unwrap_or_else(|_| Err(Some("Something went wrong inside the service.".into())));
            keeper.finish(&id, result);
        });
        Ok(())
    }

    fn finish(&self, id: &str, result: Result<Outcomes, Trouble>) {
        {
            let mut folders = lock(&self.folders);
            let folder = folders.entry(id.into()).or_default();
            folder.task = None;
            match result {
                Ok(outcomes) => {
                    folder.items = outcomes.items;
                    if let Some(plan) = outcomes.plan {
                        folder.plans += 1;
                        let summary = PlanSummary {
                            number: folder.plans,
                            contents: plan.options.hash,
                            totals: plan.totals,
                        };
                        folder.plan = Some((summary, plan));
                    }
                    let store = lock(&self.store);
                    let mut saved = Ok(());
                    if let Some(checked) = outcomes.checked {
                        folder.checked = Some(checked);
                        saved = store.save_check(id, &checked);
                    }
                    if let Some(synced) = outcomes.synced {
                        folder.synced = Some(synced);
                        saved = store.save_sync(id, &synced);
                    }
                    if let Err(error) = saved {
                        tracing::error!(%error, "a result could not be saved");
                    }
                }
                Err(trouble) => folder.problem = trouble,
            }
        }
        self.publish();
    }

    fn publish(&self) {
        let folders = lock(&self.folders);
        let replicas = lock(&self.store).replicas().unwrap_or_else(|error| {
            tracing::error!(%error, "second copies could not be read");
            Vec::new()
        });
        let upkeep = Upkeep {
            replicas,
            folders: folders
                .iter()
                .map(|(id, f)| (id.clone(), f.state()))
                .collect(),
        };
        // Still locked, so that an older state never replaces a newer one.
        self.hub.set_upkeep(upkeep);
    }

    fn replica(&self, id: &str) -> Result<ReplicaRecord, Failure> {
        let replicas = lock(&self.store).replicas().map_err(storage)?;
        replicas
            .into_iter()
            .find(|r| r.id == id)
            .ok_or_else(unknown)
    }

    fn path_of(&self, id: &str) -> Result<PathBuf, Failure> {
        let archives = lock(&self.store).archives().map_err(storage)?;
        match archives.into_iter().find(|a| a.id == id) {
            Some(archive) => Ok(archive.path.into()),
            None => Ok(self.replica(id)?.path.into()),
        }
    }
}

impl Folder {
    fn state(&self) -> FolderState {
        FolderState {
            task: self.task.as_ref().map(|(task, _)| *task),
            checked: self.checked,
            synced: self.synced,
            plan: self.plan.as_ref().map(|(summary, _)| *summary),
            problem: self.problem.clone(),
        }
    }
}

/// At most `limit` entries (never more than `PAGE`), and fewer once their text passes
/// `PAGE_TEXT`. Says whether any are left.
pub(crate) fn page<T: serde::Serialize>(
    mut rest: impl Iterator<Item = T>,
    limit: usize,
) -> (Vec<T>, bool) {
    let (mut found, mut text) = (Vec::new(), 0);
    while found.len() < limit.min(PAGE) && text < PAGE_TEXT {
        let Some(next) = rest.next() else {
            return (found, false);
        };
        text += serde_json::to_string(&next).map_or(0, |line| line.len());
        found.push(next);
    }
    (found, rest.next().is_some())
}

/// Sorts by time, and is safe as a folder name.
pub fn run_name() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ").to_string()
}

fn busy() -> Failure {
    Failure {
        code: ErrorCode::Busy,
        message: "This folder is being worked on already.".into(),
    }
}

fn unknown() -> Failure {
    Failure {
        code: ErrorCode::UnknownArchive,
        message: "This folder is not in the list any more.".into(),
    }
}

fn unavailable(error: &ReplicaError) -> Failure {
    Failure {
        code: ErrorCode::ArchiveUnavailable,
        message: sentence(&words(error)),
    }
}

fn trouble(error: ReplicaError) -> Trouble {
    match error {
        ReplicaError::Stopped => None,
        other => Some(sentence(&words(&other))),
    }
}

/// The engine's errors in the words of the window.
fn words(error: &ReplicaError) -> String {
    match error {
        ReplicaError::Alias => "it is the archive itself".into(),
        ReplicaError::Nested => "one of the two folders is inside the other".into(),
        ReplicaError::PrimaryUnavailable(_) => {
            "the archive cannot be opened, its drive may not be connected".into()
        }
        ReplicaError::ReplicaUnavailable(_) | ReplicaError::NotAReplica => {
            "the second copy cannot be found, its drive may not be connected".into()
        }
        ReplicaError::WrongReplica => "it is the second copy of another archive".into(),
        ReplicaError::ReplicaIsArchive => "it is an archive of its own".into(),
        ReplicaError::NotEmpty => "there are other files in this folder. They would stay, and be listed as files that only the copy has".into(),
        ReplicaError::SameDrive => {
            "this folder is on the same drive as the archive, so both are lost if that drive fails"
                .into()
        }
        ReplicaError::PrimaryEmpty { replica_files } => format!(
            "the archive is empty although its copy holds {replica_files} files, so nothing was done"
        ),
        ReplicaError::PrimaryChanged | ReplicaError::ReplicaChanged => {
            "another folder is at this place than before, so compare again".into()
        }
        ReplicaError::AlreadyRunning => "another program is updating this copy".into(),
        other => other.to_string(),
    }
}

pub(crate) fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    format!("{}{}.", first.unwrap_or_default(), chars.as_str())
}

fn result_of(checked: &Checked, contents: bool) -> CheckResult {
    CheckResult {
        at: now(),
        contents,
        files: checked.verified + checked.size_matches,
        bytes: checked.bytes,
        problems: checked.problems.len() as u64,
        lost_records: checked.lost_records,
    }
}

fn problems(checked: Checked) -> Vec<UpkeepItem> {
    let items = checked.problems.into_iter().map(|finding| UpkeepItem {
        path: finding.path,
        what: match finding.problem {
            Problem::Missing => What::Missing,
            Problem::Changed => What::Damaged,
            Problem::Unreadable => What::Unreadable,
        },
        detail: finding.detail,
    });
    items.collect()
}

fn planned(plan: &Plan) -> Vec<UpkeepItem> {
    let items = plan.entries.iter().map(|entry| UpkeepItem {
        path: entry.path.clone(),
        what: match entry.class {
            Class::New => What::New,
            Class::Changed => What::Changed,
            Class::ReplicaOnly => What::ReplicaOnly,
            Class::TimestampOnly => What::TimestampOnly,
            Class::Unrecorded => What::Unrecorded,
            Class::Uncertain => What::Uncertain,
        },
        detail: entry.reason.clone(),
    });
    items.collect()
}

fn summary(report: &Report) -> SyncResult {
    let count = |wanted: &dyn Fn(Action, Outcome) -> bool| {
        let found = report.items.iter().filter(|i| wanted(i.action, i.outcome));
        found.count() as u64
    };
    SyncResult {
        at: now(),
        written: count(&|action, outcome| {
            outcome == Outcome::Verified && matches!(action, Action::Copy | Action::Replace)
        }),
        moved_aside: count(&|action, outcome| {
            outcome == Outcome::Verified && matches!(action, Action::Replace | Action::Displace)
        }),
        left: count(&|_, outcome| {
            matches!(
                outcome,
                Outcome::Stale | Outcome::Skipped | Outcome::Uncertain
            )
        }),
        failed: count(&|_, outcome| outcome == Outcome::Failed),
        not_reached: count(&|_, outcome| outcome == Outcome::NotRun),
        ended: report.ended,
    }
}

fn left_over(report: Report) -> Vec<UpkeepItem> {
    let items = report.items.into_iter().filter_map(|item| {
        let what = match item.outcome {
            Outcome::Verified => return None,
            Outcome::Stale => What::Stale,
            Outcome::Skipped => What::Kept,
            Outcome::Uncertain => What::Uncertain,
            Outcome::Failed => What::Failed,
            Outcome::NotRun => What::NotReached,
        };
        Some(UpkeepItem {
            path: item.path,
            what,
            detail: item.reason,
        })
    });
    items.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_stops_at_its_limit_or_its_text_and_says_whether_more_follow() {
        let short = || (0..30).map(|n| n.to_string());
        assert_eq!(page(short(), 10).0.len(), 10);
        assert!(page(short(), 10).1);
        let (last, more) = page(short().skip(25), 10);
        assert_eq!((last.len(), more), (5, false));
        // Long entries end the page early, and the rest comes by offset.
        let long = || (0..10).map(|_| "x".repeat(100 * 1024));
        let (first, more) = page(long(), 500);
        assert_eq!((first.len(), more), (6, true));
        let (rest, more) = page(long().skip(first.len()), 500);
        assert_eq!((rest.len(), more), (4, false));
        assert_eq!(page(short(), 0), (Vec::new(), true));
        assert!(!page(std::iter::empty::<String>(), 5).1);
        // However much is asked for.
        assert_eq!(
            page((0..PAGE + 10).map(|n| n.to_string()), usize::MAX)
                .0
                .len(),
            PAGE
        );
    }
}
