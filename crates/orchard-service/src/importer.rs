//! Runs scans and imports. Each device has one worker, because a device answers
//! one request at a time and competing readers only slow each other down.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use orchard_core::archive::{Archive, ArchiveError, Evidence};
use orchard_core::copy::{
    Copied, CopyError, Job, OnConflict, copy_unsettled, discard_partial, missing_bytes,
};
use orchard_core::device::{DeviceBus, Trust};
use orchard_core::photos::{Fetched, PhotosError, compare, fetch, inspect};
use orchard_core::protocol::{Active, DeviceMedia, ErrorCode, Failure, Imports, Snapshot, Started};
use orchard_core::scan::scan;
use orchard_core::source::{Meta, Source, SourceError};
use orchard_core::store::{
    ArchiveRecord, Failed, ImportTotals, Item, JobState, JobSummary, Library, ReportItem,
    Selection, Store, StoreError, WaitFor,
};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use crate::diagnose::{MOUNT, device_mounts, look_at, unescape};
use crate::hub::{Hub, lock, now, storage};

/// How often a waiting import looks whether it can continue.
const RECHECK: Duration = Duration::from_secs(3);
const PROGRESS: Duration = Duration::from_millis(250);
const ATTEMPTS: u32 = 3;
/// Older requests are dropped, because the person scrolled on.
const MAX_WANTED: usize = 64;
/// How long a picture waits for its turn. A large file being copied can take longer.
const PICTURE: Duration = Duration::from_secs(15);
/// So that scrolling never holds up an import for long.
const PICTURES_BETWEEN_FILES: u32 = 4;
/// How long an idle session stays open for more pictures.
const LINGER: Duration = Duration::from_millis(400);
/// Left free so that an import never fills a drive to the last byte.
const RESERVE: u64 = 64 * 1024 * 1024;

/// Runs for as long as the service, so a device that returns continues where it was.
#[derive(Clone)]
struct Worker {
    wake: Arc<Notify>,
    /// Not connected, or no longer allowed to read.
    gone: Arc<AtomicBool>,
    /// The device was forgotten, so the worker stops for good.
    ended: Arc<AtomicBool>,
}

#[derive(Default)]
struct Live {
    /// Devices whose media list must be read before anything else.
    scan_due: HashSet<String>,
    /// Devices that connected since their last scan.
    arrived: HashSet<String>,
    /// Devices whose own Photos library was not read since the last scan.
    hints_due: HashSet<String>,
    /// Ends reading a Photos library, because an import matters more.
    reading: HashMap<String, Arc<AtomicBool>>,
    scanning: BTreeMap<String, u64>,
    active: BTreeMap<String, Active>,
    /// Ends the copy of a job that was paused or cancelled.
    stops: HashMap<i64, Arc<AtomicBool>>,
    /// Counting a large library takes a moment, so it is not repeated for every progress step.
    libraries: BTreeMap<String, Option<Library>>,
    problems: HashMap<String, String>,
    /// Files somebody waits to see, the latest request last.
    wanted: HashMap<String, Vec<Wanted>>,
    /// Whether the latest archive was there, and when somebody looked.
    reachable: Option<(String, Instant, bool)>,
    /// Devices whose library must be counted again.
    stale: HashSet<String>,
}

struct Wanted {
    path: String,
    limit: u64,
    answer: mpsc::Sender<Result<Vec<u8>, SourceError>>,
}

impl Live {
    fn arrive(&mut self, udid: &str) {
        self.scan_due.insert(udid.into());
        self.stale.insert(udid.into());
        self.arrived.insert(udid.into());
    }
}

pub struct Importer {
    hub: Arc<Hub>,
    bus: Arc<dyn DeviceBus>,
    store: Arc<Mutex<Store>>,
    /// Private folder for copies that are deleted right after use.
    scratch: PathBuf,
    workers: Mutex<HashMap<String, Worker>>,
    live: Mutex<Live>,
    /// Whether somebody still waits for the archive's drive to answer.
    looking: Arc<AtomicBool>,
}

struct Run<'a> {
    job: &'a JobSummary,
    on_conflict: OnConflict,
    stop: &'a AtomicBool,
}

impl Run<'_> {
    fn request<'a>(&'a self, item: &'a Item) -> Job<'a> {
        request(self.job, item, self.on_conflict)
    }
}

fn request<'a>(job: &'a JobSummary, item: &'a Item, on_conflict: OnConflict) -> Job<'a> {
    Job {
        device: &job.device,
        path: &item.source_path,
        meta: Meta {
            size: item.size,
            modified_ns: item.modified_ns,
            is_dir: false,
        },
        target: &item.target,
        on_conflict,
    }
}

/// So large that flushing it alone costs little.
const LONG: u64 = 32 * 1024 * 1024;

/// Files that are in place, but do not count as saved before all of them were flushed.
struct Batch {
    done: Vec<(Item, Copied)>,
    evidence: Vec<Evidence>,
    since: Instant,
}

impl Batch {
    fn is_due(&self) -> bool {
        let bytes: u64 = self.done.iter().map(|(item, _)| item.size).sum();
        !self.done.is_empty()
            && (self.done.len() >= 64
                || bytes >= LONG
                || self.since.elapsed() >= Duration::from_millis(500))
    }

    fn add(&mut self, item: &Item, copied: Copied, evidence: Option<Evidence>) {
        if self.done.is_empty() {
            self.since = Instant::now();
        }
        self.done.push((item.clone(), copied));
        self.evidence.extend(evidence);
    }

    fn ids(&self) -> Vec<i64> {
        self.done.iter().map(|(item, _)| item.id).collect()
    }
}

/// How the import goes on after one file.
enum Step {
    /// In its place, but not settled.
    Placed(Copied, Option<Evidence>),
    Next,
    /// The drive came back in the meantime, so the same file is tried again there.
    Reopened(Archive),
    End(Turn),
}

/// Average over one uninterrupted run, checks and small files included, because
/// that is what decides how long the rest will take.
struct Speed {
    since: Instant,
    moved: u64,
    told: Option<Instant>,
    /// For the limit: since when, and how much since then.
    paced: (Instant, u64),
}

impl Speed {
    /// Limits updates across files, because thousands of small ones pass per minute.
    /// Waits as long as it takes to stay below the limit.
    fn pace(&mut self, bytes: u64, limit: u64, stop: &AtomicBool) {
        if limit == 0 {
            return;
        }
        self.paced.1 += bytes;
        let due = Duration::from_secs_f64(self.paced.1 as f64 / limit as f64);
        // A pause is no reason to be faster afterwards.
        if self.paced.0.elapsed() > due + Duration::from_secs(1) {
            self.paced = (Instant::now(), bytes);
            return;
        }
        while self.paced.0.elapsed() < due && !stop.load(Ordering::Relaxed) {
            let left = due.saturating_sub(self.paced.0.elapsed());
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    fn is_news(&mut self) -> bool {
        let due = self.told.is_none_or(|at| at.elapsed() >= PROGRESS);
        if due {
            self.told = Some(Instant::now());
        }
        due
    }

    fn per_second(&self) -> Option<u64> {
        let millis = self.since.elapsed().as_millis() as u64;
        // The first moments say nothing useful.
        (millis >= 1000).then(|| self.moved * 1000 / millis)
    }
}

/// What a worker does after a turn.
enum Turn {
    Next,
    Wait,
}

impl Importer {
    pub fn new(
        hub: Arc<Hub>,
        bus: Arc<dyn DeviceBus>,
        store: Arc<Mutex<Store>>,
        scratch: PathBuf,
    ) -> Result<Arc<Self>, StoreError> {
        // Left behind only by a crash.
        let _ = std::fs::remove_dir_all(&scratch);
        lock(&store).requeue_interrupted(None)?;
        let importer = Arc::new(Self {
            hub,
            bus,
            store,
            scratch,
            workers: Mutex::default(),
            live: Mutex::default(),
            looking: Arc::default(),
        });
        importer.recount_all();
        Ok(importer)
    }

    /// Keeps one worker for every device that was trusted since the start.
    pub async fn run(self: Arc<Self>) {
        let mut updates = self.hub.subscribe();
        loop {
            let snapshot = updates.borrow_and_update().clone();
            self.follow(&snapshot);
            if updates.changed().await.is_err() {
                return;
            }
        }
    }

    fn follow(self: &Arc<Self>, snapshot: &Snapshot) {
        let mut workers = lock(&self.workers);
        for (udid, worker) in workers.iter() {
            if worker.ended.load(Ordering::Relaxed) {
                continue;
            }
            // A locked device often still answers, so an import simply tries.
            let gone = !snapshot.connected.iter().any(|d| {
                d.udid == *udid
                    && !matches!(d.trust, Trust::Untrusted | Trust::Pending | Trust::Denied)
            });
            if worker.gone.swap(gone, Ordering::Relaxed) != gone {
                if !gone {
                    lock(&self.live).arrive(udid);
                }
                worker.wake.notify_one();
            }
        }
        for device in &snapshot.connected {
            if device.trust != Trust::Trusted || workers.contains_key(&device.udid) {
                continue;
            }
            let udid = device.udid.clone();
            lock(&self.live).arrive(&udid);
            let wake = Arc::new(Notify::new());
            let gone = Arc::new(AtomicBool::new(false));
            let ended = Arc::new(AtomicBool::new(false));
            let worker = Worker { wake, gone, ended };
            tokio::spawn(self.clone().work(udid.clone(), worker.clone()));
            workers.insert(udid, worker);
        }
    }

    async fn work(self: Arc<Self>, udid: String, worker: Worker) {
        let Worker { wake, gone, ended } = worker;
        while !ended.load(Ordering::Relaxed) {
            let (this, device, flag) = (self.clone(), udid.clone(), gone.clone());
            let work = tokio::task::spawn_blocking(move || {
                let turn = this.turn(&device, &flag);
                this.recount();
                turn
            });
            let failure = match work.await {
                Ok(Ok(turn)) => Ok(turn),
                Ok(Err(error)) => Err(error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let turn = failure.unwrap_or_else(|error| {
                tracing::error!(%error, "import work failed");
                // Nothing runs it any more, so it must not look as if.
                let _ = lock(&self.store).requeue_interrupted(Some(&udid));
                Turn::Wait
            });
            if matches!(turn, Turn::Wait) {
                tokio::select! {
                    () = wake.notified() => {}
                    () = tokio::time::sleep(RECHECK) => {}
                }
            }
        }
        lock(&self.workers).remove(&udid);
        // The device may have been trusted again in the meantime.
        self.follow(&self.hub.snapshot());
    }

    /// Blocks while it reads the device and writes the drive.
    fn turn(&self, udid: &str, gone: &AtomicBool) -> Result<Turn, StoreError> {
        if lock(&self.live).stale.contains(udid) {
            self.recount();
        }
        let scan_due = lock(&self.live).scan_due.contains(udid);
        let hints_due = lock(&self.live).hints_due.contains(udid);
        let jobs = lock(&self.store).due_jobs(udid)?;
        if gone.load(Ordering::Relaxed) {
            lock(&self.live).wanted.remove(udid);
            for job in &jobs {
                lock(&self.store).wait(job.id, WaitFor::Device)?;
            }
            return Ok(Turn::Wait);
        }
        // Looks at the drive first, so a missing one never keeps the device busy.
        let ready = if scan_due {
            None
        } else {
            self.first_ready(&jobs)?
        };
        let looking = lock(&self.live).wanted.contains_key(udid);
        if ready.is_none() && !scan_due && !hints_due && !looking {
            return Ok(Turn::Wait);
        }
        let mut source = match Handle::current().block_on(self.bus.open_media(udid)) {
            Ok(source) => source,
            Err(error) => {
                lock(&self.live).wanted.remove(udid);
                if scan_due {
                    self.report_scan(udid, &error);
                }
                let held_up = ready
                    .as_ref()
                    .map_or(jobs.as_slice(), |(job, _)| std::slice::from_ref(*job));
                for job in held_up {
                    lock(&self.store).wait(job.id, waits_for(&error))?;
                }
                return Ok(Turn::Wait);
            }
        };
        // Pictures are small and somebody waits for them.
        let linger = if ready.is_none() && !scan_due {
            LINGER
        } else {
            Duration::ZERO
        };
        if !self.show(udid, source.as_mut(), linger, gone) {
            return Ok(Turn::Wait);
        }
        match ready {
            None if scan_due => self.scan(udid, source.as_mut(), gone),
            None if !hints_due => Ok(Turn::Next),
            None => self.read_library(udid, source.as_mut()),
            Some((job, archive)) => self.import(job, archive, source.as_mut(), gone),
        }
    }

    /// Reads the files that somebody wants to see. Returns whether the session still works.
    fn show(
        &self,
        udid: &str,
        source: &mut dyn Source,
        linger: Duration,
        gone: &AtomicBool,
    ) -> bool {
        let mut last = Instant::now();
        let mut shown = 0;
        loop {
            if linger.is_zero() && shown == PICTURES_BETWEEN_FILES {
                return true;
            }
            shown += 1;
            let next = {
                let mut live = lock(&self.live);
                let next = live.wanted.get_mut(udid).and_then(Vec::pop);
                if next.is_none() {
                    live.wanted.remove(udid);
                }
                next
            };
            let Some(wanted) = next else {
                if last.elapsed() >= linger || gone.load(Ordering::Relaxed) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            let result = read_small(source, &wanted.path, wanted.limit);
            let ended = matches!(&result, Err(error) if error.ends_session());
            // Nobody listens any more if it took too long.
            let _ = wanted.answer.send(result);
            if ended {
                return false;
            }
            last = Instant::now();
        }
    }

    /// Reads a file from a connected device between other work. Blocks until it is there.
    pub fn look_at(&self, udid: &str, path: &str, limit: u64) -> Result<Vec<u8>, SourceError> {
        let (answer, result) = mpsc::channel();
        {
            let workers = lock(&self.workers);
            let worker = workers
                .get(udid)
                .filter(|w| !w.gone.load(Ordering::Relaxed))
                .ok_or(SourceError::Gone)?;
            let mut live = lock(&self.live);
            let wanted = live.wanted.entry(udid.into()).or_default();
            if wanted.len() >= MAX_WANTED {
                wanted.remove(0);
            }
            wanted.push(Wanted {
                path: path.into(),
                limit,
                answer,
            });
            worker.wake.notify_one();
        }
        result
            .recv_timeout(PICTURE)
            .unwrap_or(Err(SourceError::Gone))
    }

    /// The first import whose drive is there and has room. The others note what they need.
    fn first_ready<'a>(
        &self,
        jobs: &'a [JobSummary],
    ) -> Result<Option<(&'a JobSummary, Archive)>, StoreError> {
        for job in jobs {
            let archive = match self.open_archive(&job.archive)? {
                Ok(archive) => archive,
                Err(reason) => {
                    lock(&self.store).wait(job.id, reason)?;
                    continue;
                }
            };
            let next = lock(&self.store).next_item(job.id)?;
            let full = next.is_some_and(|item| {
                !has_room(&archive, &request(job, &item, OnConflict::KeepBoth))
            });
            if full {
                lock(&self.store).wait(job.id, WaitFor::Space)?;
                continue;
            }
            return Ok(Some((job, archive)));
        }
        Ok(None)
    }

    fn scan(
        &self,
        udid: &str,
        source: &mut dyn Source,
        gone: &AtomicBool,
    ) -> Result<Turn, StoreError> {
        // Asked for again during this scan means one more scan afterwards.
        lock(&self.live).scan_due.remove(udid);
        let mut told: Option<Instant> = None;
        let found = scan(source, gone, &mut |count| {
            lock(&self.live).scanning.insert(udid.into(), count as u64);
            if told.is_none_or(|at| at.elapsed() >= PROGRESS) {
                told = Some(Instant::now());
                self.publish();
            }
        });
        let mut live = lock(&self.live);
        live.scanning.remove(udid);
        match found {
            Ok(found) => {
                live.hints_due.insert(udid.into());
                live.stale.insert(udid.into());
                live.problems.remove(udid);
                let arrived = live.arrived.remove(udid);
                drop(live);
                {
                    let mut store = lock(&self.store);
                    // Forgotten while it was read, so its list must not come back.
                    if !store.remembered()?.iter().any(|d| d.udid == udid) {
                        drop(store);
                        // Or not remembered yet, and then the next attempt counts.
                        lock(&self.live).scan_due.insert(udid.into());
                        return Ok(Turn::Wait);
                    }
                    store.save_scan(udid, &found, now())?;
                }
                if arrived {
                    self.import_arrived(udid)?;
                }
                Ok(Turn::Next)
            }
            // The previous list stays, because an interrupted scan proves nothing.
            Err(error) => {
                live.scan_due.insert(udid.into());
                drop(live);
                self.report_scan(udid, &error);
                Ok(Turn::Wait)
            }
        }
    }

    fn report_scan(&self, udid: &str, error: &SourceError) {
        // A device that left is shown as gone already.
        if !matches!(error, SourceError::Gone) {
            lock(&self.live)
                .problems
                .insert(udid.into(), error.to_string());
        }
    }

    fn import_arrived(&self, udid: &str) -> Result<(), StoreError> {
        let archive = {
            let store = lock(&self.store);
            let wanted = store
                .remembered()?
                .iter()
                .any(|d| d.udid == udid && d.import_on_connect);
            if wanted {
                store.archives()?.into_iter().next()
            } else {
                None
            }
        };
        if let Some(archive) = archive
            && let Err(error) = self.start(udid, &archive.id, &Selection::New, OnConflict::KeepBoth)
        {
            tracing::warn!(%error, "could not start the import for a connected device");
        }
        Ok(())
    }

    /// Compares the scan with what the device's Photos library claims.
    fn read_library(&self, udid: &str, source: &mut dyn Source) -> Result<Turn, StoreError> {
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut live = lock(&self.live);
            live.hints_due.remove(udid);
            live.reading.insert(udid.into(), stop.clone());
        }
        let folder = self.scratch.join(uuid::Uuid::new_v4().to_string());
        let read = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)
            .map_err(PhotosError::from)
            .and_then(|()| fetch(source, &folder, &stop))
            .and_then(|fetched| match fetched {
                Fetched::Database(copy) => inspect(&copy).map(Some),
                Fetched::Absent => Ok(None),
            });
        let _ = std::fs::remove_dir_all(&folder);
        lock(&self.live).reading.remove(udid);
        match read {
            Ok(Some(library)) => {
                let files = lock(&self.store).files(udid)?;
                let hints = compare(&library, files).into();
                lock(&self.store).save_hints(udid, &hints)?;
                lock(&self.live).stale.insert(udid.into());
            }
            Ok(None) => {}
            Err(PhotosError::Stopped) => {
                lock(&self.live).hints_due.insert(udid.into());
            }
            Err(PhotosError::Source(error)) if error.ends_session() => {
                lock(&self.live).hints_due.insert(udid.into());
                return Ok(Turn::Wait);
            }
            // The scan stands on its own, so this only means fewer hints.
            Err(error) => tracing::info!(%error, "the device's Photos library was not used"),
        }
        Ok(Turn::Next)
    }

    fn import(
        &self,
        job: &JobSummary,
        archive: Archive,
        source: &mut dyn Source,
        gone: &AtomicBool,
    ) -> Result<Turn, StoreError> {
        archive.sweep();
        let stop = Arc::new(AtomicBool::new(false));
        lock(&self.live).stops.insert(job.id, stop.clone());
        // Registered first, so a pause that arrives before this point is still seen here.
        let due = {
            let store = lock(&self.store);
            let state = store.job(job.id)?.map(|j| j.state);
            let due = matches!(state, Some(JobState::Queued | JobState::Waiting));
            if due {
                store.set_job_state(job.id, JobState::Running, now())?;
            }
            due
        };
        let result = if due {
            self.publish();
            self.copy_all(job, source, archive, &stop, gone)
        } else {
            Ok(Turn::Next)
        };
        {
            let mut live = lock(&self.live);
            live.stale.insert(job.device.clone());
            live.stops.remove(&job.id);
        }
        // Read after the stop was removed, so that a cancel at any moment is cleaned
        // up either here or where it was asked for.
        let state = lock(&self.store).job(job.id)?.map(|j| j.state);
        let open = matches!(
            state,
            Some(JobState::Queued | JobState::Paused | JobState::Waiting)
        );
        let mut live = lock(&self.live);
        // What a stopped file already has still counts, but it no longer moves.
        match live.active.get_mut(&job.device) {
            Some(active) if open => active.bytes_per_second = None,
            _ => _ = live.active.remove(&job.device),
        }
        drop(live);
        if state == Some(JobState::Cancelled) {
            self.clean_up(job.id)?;
        }
        result
    }

    fn copy_all(
        &self,
        job: &JobSummary,
        source: &mut dyn Source,
        mut archive: Archive,
        stop: &AtomicBool,
        gone: &AtomicBool,
    ) -> Result<Turn, StoreError> {
        let mut batch = Batch {
            done: Vec::new(),
            evidence: Vec::new(),
            since: Instant::now(),
        };
        let turn = self.copy_each(job, source, &mut archive, stop, gone, &mut batch);
        let turn = turn?;
        Ok(self.settle(job, &archive, &mut batch)?.unwrap_or(turn))
    }

    /// Whatever cannot be settled stays in the queue and is looked at again. Returns how the
    /// import goes on if it cannot.
    fn settle(
        &self,
        job: &JobSummary,
        archive: &Archive,
        batch: &mut Batch,
    ) -> Result<Option<Turn>, StoreError> {
        let done = std::mem::take(&mut batch.done);
        let evidence = std::mem::take(&mut batch.evidence);
        if done.is_empty() {
            return Ok(None);
        }
        let error = match archive.settle(&evidence) {
            Ok(()) => {
                let items = done.iter().map(|(item, copied)| (item, copied));
                let mut store = lock(&self.store);
                store.finish_items(&job.device, &job.archive, items, now())?;
                return Ok(None);
            }
            Err(error) => CopyError::from(error),
        };
        // The files are not to blame for a full or a missing drive.
        let wait = match error {
            CopyError::Full => Some(WaitFor::Space),
            _ => self.open_archive(&job.archive)?.err(),
        };
        let store = lock(&self.store);
        if let Some(reason) = wait {
            store.wait(job.id, reason)?;
            return Ok(Some(Turn::Wait));
        }
        for (item, _) in &done {
            store.fail_item(item.id, &error.to_string(), item.attempts + 1 < ATTEMPTS)?;
        }
        Ok(None)
    }

    fn copy_each(
        &self,
        job: &JobSummary,
        source: &mut dyn Source,
        archive: &mut Archive,
        stop: &AtomicBool,
        gone: &AtomicBool,
        batch: &mut Batch,
    ) -> Result<Turn, StoreError> {
        let run = Run {
            job,
            on_conflict: lock(&self.store).on_conflict(job.id)?,
            stop,
        };
        let mut speed = Speed {
            since: Instant::now(),
            moved: 0,
            told: None,
            paced: (Instant::now(), 0),
        };
        let mut reopened_for = None;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(Turn::Next);
            }
            if gone.load(Ordering::Relaxed) {
                lock(&self.store).wait(job.id, WaitFor::Device)?;
                return Ok(Turn::Wait);
            }
            // shortcut: a picture waits until the current file is complete,
            // interrupt long files if that turns out to be annoying.
            if !self.show(&job.device, source, Duration::ZERO, gone) {
                lock(&self.store).wait(job.id, WaitFor::Device)?;
                return Ok(Turn::Wait);
            }
            if batch.is_due()
                && let Some(turn) = self.settle(job, archive, batch)?
            {
                return Ok(turn);
            }
            let Some(item) = lock(&self.store).next_item_except(job.id, &batch.ids())? else {
                if !batch.done.is_empty() {
                    if let Some(turn) = self.settle(job, archive, batch)? {
                        return Ok(turn);
                    }
                    continue;
                }
                let store = lock(&self.store);
                let state = if store.failures(job.id)?.is_empty() {
                    JobState::Done
                } else {
                    JobState::Incomplete
                };
                store.set_job_state(job.id, state, now())?;
                return Ok(Turn::Next);
            };
            // Nothing small waits for a long file or a pause.
            if (item.attempts > 0 || item.size >= LONG)
                && let Some(turn) = self.settle(job, archive, batch)?
            {
                return Ok(turn);
            }
            if item.attempts > 0 {
                let until = Instant::now() + Duration::from_millis(500 << item.attempts.min(4));
                while Instant::now() < until
                    && !stop.load(Ordering::Relaxed)
                    && !gone.load(Ordering::Relaxed)
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            if !has_room(archive, &run.request(&item)) {
                lock(&self.store).wait(job.id, WaitFor::Space)?;
                return Ok(Turn::Wait);
            }
            let first = reopened_for != Some(item.id);
            match self.copy_one(&run, archive, &item, source, &mut speed, first)? {
                Step::Next => {}
                Step::Placed(copied, evidence) => batch.add(&item, copied, evidence),
                Step::Reopened(again) => {
                    // What was placed before and never flushed may be gone. It is looked at again.
                    batch.done.clear();
                    batch.evidence.clear();
                    *archive = again;
                    reopened_for = Some(item.id);
                }
                Step::End(turn) => return Ok(turn),
            }
        }
    }

    fn copy_one(
        &self,
        run: &Run,
        archive: &Archive,
        item: &Item,
        source: &mut dyn Source,
        speed: &mut Speed,
        may_reopen: bool,
    ) -> Result<Step, StoreError> {
        let job = run.job;
        let request = run.request(item);
        let mut before: Option<u64> = None;
        let limit = lock(&self.store).settings()?.imports.max_speed;
        let limit = u64::from(limit) * 1_000_000;
        let copied = copy_unsettled(source, archive, &request, run.stop, &mut |copied| {
            let more = copied - before.unwrap_or(copied);
            speed.moved += more;
            speed.pace(more, limit, run.stop);
            before = Some(copied);
            if !speed.is_news() {
                return;
            }
            lock(&self.live).active.insert(
                job.device.clone(),
                Active {
                    job: job.id,
                    path: item.source_path.clone(),
                    size: item.size,
                    copied,
                    bytes_per_second: speed.per_second(),
                },
            );
            self.publish();
        });

        let error = match copied {
            Ok((copied, evidence)) => {
                return Ok(Step::Placed(copied, evidence));
            }
            Err(error) => error,
        };
        let wait = match &error {
            CopyError::Stopped => {
                return Ok(Step::End(Turn::Next));
            }
            CopyError::Source(source) if source.ends_session() => Some(waits_for(source)),
            CopyError::Full => Some(WaitFor::Space),
            // A drive that left reports all kinds of errors, so look at it instead.
            CopyError::Destination(_) => match self.open_archive(&job.archive)? {
                Ok(again) if may_reopen => return Ok(Step::Reopened(again)),
                Ok(_) => None,
                Err(reason) => Some(reason),
            },
            _ => None,
        };
        if let Some(reason) = wait {
            lock(&self.store).wait(job.id, reason)?;
            return Ok(Step::End(Turn::Wait));
        }
        let hopeless = matches!(
            error,
            CopyError::Source(SourceError::NotFound | SourceError::Denied)
                | CopyError::SourceChanged
                | CopyError::TooLarge
                | CopyError::UnsafeName
        );
        let again = !hopeless && item.attempts + 1 < ATTEMPTS;
        lock(&self.store).fail_item(item.id, &error.to_string(), again)?;
        if matches!(error, CopyError::SourceChanged) {
            // The new version is offered once the device was read again.
            lock(&self.live).scan_due.insert(job.device.clone());
        }
        Ok(Step::Next)
    }

    fn open_archive(&self, id: &str) -> Result<Result<Archive, WaitFor>, StoreError> {
        let record = lock(&self.store)
            .archives()?
            .into_iter()
            .find(|a| a.id == id);
        Ok(match record {
            None => Err(WaitFor::Drive),
            Some(record) => Archive::open(Path::new(&record.path), id).map_err(|e| match e {
                ArchiveError::Different => WaitFor::RightDrive,
                ArchiveError::Io(_) => WaitFor::Writable,
                ArchiveError::NotAnArchive
                | ArchiveError::SecondCopy
                | ArchiveError::Unavailable(_) => WaitFor::Drive,
            }),
        })
    }

    pub fn rescan(&self, udid: &str) -> Result<(), Failure> {
        let workers = lock(&self.workers);
        let worker = workers
            .get(udid)
            .filter(|w| !w.gone.load(Ordering::Relaxed));
        let worker = worker.ok_or_else(|| Failure {
            code: ErrorCode::UnknownDevice,
            message: "That device is not connected and trusted.".into(),
        })?;
        let mut live = lock(&self.live);
        live.problems.remove(udid);
        live.scan_due.insert(udid.into());
        drop(live);
        worker.wake.notify_one();
        drop(workers);
        // Whoever waits for the new list must not take the old problem for its end.
        self.publish();
        Ok(())
    }

    pub fn add_archive(&self, path: &str) -> Result<ArchiveRecord, Failure> {
        let unavailable = |reason: String| Failure {
            code: ErrorCode::ArchiveUnavailable,
            message: format!("This folder cannot be used: {reason}."),
        };
        let folder = usable_folder(path).map_err(unavailable)?;
        let path = &*folder.to_string_lossy();
        let archive = Archive::create(&folder, &uuid::Uuid::new_v4().to_string())
            .map_err(|e| unavailable(e.to_string()))?;
        lock(&self.store)
            .add_archive(archive.id(), path, now())
            .map_err(storage)?;
        self.recount_all();
        self.wake_all();
        Ok(ArchiveRecord {
            id: archive.id().into(),
            path: path.into(),
        })
    }

    pub fn start(
        &self,
        udid: &str,
        archive: &str,
        selection: &Selection,
        on_conflict: OnConflict,
    ) -> Result<Started, Failure> {
        let mut store = lock(&self.store);
        let archives = store.archives().map_err(storage)?;
        let record = archives.iter().find(|a| a.id == archive);
        let record = record.ok_or_else(|| Failure {
            code: ErrorCode::UnknownArchive,
            message: "Choose a folder for imported files first.".into(),
        })?;
        if store.library(udid, None).map_err(storage)?.is_none() {
            return Err(Failure {
                code: ErrorCode::NotScanned,
                message: "The device's photos were not listed yet. Connect it and try again."
                    .into(),
            });
        }
        // The folder used last is the one that counts refer to.
        store
            .add_archive(archive, &record.path, now())
            .map_err(storage)?;
        let folder = match store.device_folder(udid, archive).map_err(storage)? {
            Some(folder) => folder,
            None => {
                let name = store
                    .remembered()
                    .map_err(storage)?
                    .into_iter()
                    .find(|d| d.udid == udid)
                    .map(|d| d.name);
                folder_name(name.as_deref().unwrap_or_default(), udid)
            }
        };
        let job = store
            .create_job(udid, archive, &folder, selection, on_conflict, now())
            .map_err(storage)?;
        let started = match job {
            Some(job) => Started::Queued { job },
            None => match store.library(udid, Some(archive)).map_err(storage)? {
                Some(l) if l.new_files > 0 => Started::AlreadyQueued,
                Some(l) if l.unread == 0 && l.files > 0 => Started::NothingNew,
                _ => Started::ScanIncomplete,
            },
        };
        drop(store);
        self.recount_all();
        self.wake_all();
        Ok(started)
    }

    pub fn import_on_connect(&self, udid: &str, on: bool) -> Result<(), Failure> {
        let known = lock(&self.store)
            .set_import_on_connect(udid, on)
            .map_err(storage)?;
        if !known {
            return Err(Failure {
                code: ErrorCode::UnknownDevice,
                message: "That device was never connected here.".into(),
            });
        }
        self.hub.reload_remembered();
        Ok(())
    }

    pub fn pause(&self, job: i64) -> Result<(), Failure> {
        self.change(job, JobState::Paused, |state| {
            matches!(
                state,
                JobState::Queued | JobState::Running | JobState::Waiting
            )
        })
    }

    pub fn resume(&self, job: i64) -> Result<(), Failure> {
        self.change(job, JobState::Queued, |state| {
            matches!(state, JobState::Paused | JobState::Waiting)
        })
    }

    /// Files that already arrived stay in the archive.
    pub fn cancel(&self, job: i64) -> Result<(), Failure> {
        self.change(job, JobState::Cancelled, |state| {
            !matches!(
                state,
                JobState::Done | JobState::Incomplete | JobState::Cancelled
            )
        })
    }

    pub fn retry_failed(&self, job: i64) -> Result<(), Failure> {
        let queued = lock(&self.store).retry_failed(job).map_err(storage)?;
        if !queued {
            return Err(Failure {
                code: ErrorCode::UnknownImport,
                message: "Nothing to try again. Files that changed on the device are offered as new ones.".into(),
            });
        }
        self.publish();
        self.wake_all();
        Ok(())
    }

    pub fn put_first(&self, job: i64) -> Result<(), Failure> {
        let running = {
            let store = lock(&self.store);
            let jobs = store.jobs().map_err(storage)?;
            let wanted = jobs
                .iter()
                .find(|j| j.id == job && j.state != JobState::Running);
            let device = wanted.map(|j| j.device.clone());
            store.put_first(job).map_err(storage)?;
            jobs.into_iter()
                .find(|j| Some(&j.device) == device.as_ref() && j.state == JobState::Running)
        };
        let is_open = |s| matches!(s, JobState::Paused | JobState::Waiting | JobState::Queued);
        self.change(job, JobState::Queued, is_open)?;
        // The other one goes on later from where it is now.
        if let Some(other) = running {
            let _ = self.change(other.id, JobState::Queued, |s| s == JobState::Running);
            if let Some(stop) = lock(&self.live).stops.get(&other.id) {
                stop.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    pub fn totals(&self) -> Result<ImportTotals, Failure> {
        lock(&self.store).import_totals().map_err(storage)
    }

    pub fn report(&self, job: i64, after: i64) -> Result<Vec<ReportItem>, Failure> {
        lock(&self.store).import_report(job, after).map_err(storage)
    }

    pub fn failures(&self, job: i64) -> Result<Vec<Failed>, Failure> {
        lock(&self.store).failures(job).map_err(storage)
    }

    fn change(
        &self,
        job: i64,
        to: JobState,
        allowed: impl Fn(JobState) -> bool,
    ) -> Result<(), Failure> {
        {
            let store = lock(&self.store);
            let state = store.job(job).map_err(storage)?.map(|j| j.state);
            if !state.is_some_and(allowed) {
                return Err(Failure {
                    code: ErrorCode::UnknownImport,
                    message: "That is not possible for this import any more.".into(),
                });
            }
            store.set_job_state(job, to, now()).map_err(storage)?;
        }
        if to != JobState::Queued
            && let Some(stop) = lock(&self.live).stops.get(&job)
        {
            stop.store(true, Ordering::Relaxed);
        }
        if to == JobState::Cancelled {
            lock(&self.live).active.retain(|_, a| a.job != job);
            self.clean_up(job).map_err(storage)?;
        }
        self.publish();
        self.wake_all();
        Ok(())
    }

    /// Frees the space of the file a cancelled import stopped in. While a worker still
    /// runs the import, the worker does this itself.
    fn clean_up(&self, job: i64) -> Result<(), StoreError> {
        if lock(&self.live).stops.contains_key(&job) {
            return Ok(());
        }
        let (job, item) = {
            let store = lock(&self.store);
            (store.job(job)?, store.next_item(job)?)
        };
        if let (Some(job), Some(item)) = (job, item)
            && let Ok(archive) = self.open_archive(&job.archive)?
        {
            discard_partial(&archive, &request(&job, &item, OnConflict::KeepBoth));
        }
        Ok(())
    }

    /// Ends all work at its next step. Everything continues when the service starts again.
    pub fn stop(&self) {
        for worker in lock(&self.workers).values() {
            worker.gone.store(true, Ordering::Relaxed);
        }
        let live = lock(&self.live);
        for stop in live.stops.values().chain(live.reading.values()) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn wake_all(&self) {
        for stop in lock(&self.live).reading.values() {
            stop.store(true, Ordering::Relaxed);
        }
        for worker in lock(&self.workers).values() {
            worker.wake.notify_one();
        }
    }

    /// For changes that affect every device, such as another folder or a forgotten device.
    pub fn recount_all(&self) {
        match lock(&self.store).remembered() {
            Ok(devices) => {
                let mut live = lock(&self.live);
                live.stale.extend(devices.into_iter().map(|d| d.udid));
            }
            Err(error) => tracing::error!(%error, "could not read remembered devices"),
        }
        self.recount();
    }

    /// Counts the libraries that changed, then publishes.
    fn recount(&self) {
        self.look_for_drive();
        let mut stale = std::mem::take(&mut lock(&self.live).stale);
        match lock(&self.store).remembered() {
            Ok(known) => {
                let is_known = |udid: &String| known.iter().any(|d| d.udid == *udid);
                stale.retain(is_known);
                lock(&self.live).libraries.retain(|udid, _| is_known(udid));
            }
            Err(error) => tracing::error!(%error, "could not read remembered devices"),
        }
        for udid in stale {
            let counted = {
                let store = lock(&self.store);
                store.archives().and_then(|archives| {
                    store.library(&udid, archives.first().map(|a| a.id.as_str()))
                })
            };
            match counted {
                Ok(library) => _ = lock(&self.live).libraries.insert(udid, library),
                Err(error) => tracing::error!(%error, "could not count media"),
            }
        }
        self.publish();
    }

    /// Looks at the drive at most every few seconds. A dead mount can block forever, so
    /// that happens on a thread of its own, and never twice at once.
    fn look_for_drive(&self) {
        let archive = match lock(&self.store).archives() {
            Ok(archives) => archives.into_iter().next(),
            Err(_) => None,
        };
        let Some(archive) = archive else { return };
        let known = lock(&self.live).reachable.clone();
        if known.is_some_and(|(id, at, _)| id == archive.id && at.elapsed() < RECHECK) {
            return;
        }
        let (answer, found) = mpsc::channel();
        let (id, looking) = (archive.id.clone(), self.looking.clone());
        if looking.swap(true, Ordering::Relaxed) {
            // Whoever looks already also records the answer.
            return;
        }
        std::thread::spawn(move || {
            let _ = answer.send(look_at(&archive).is_ok());
            looking.store(false, Ordering::Relaxed);
        });
        let reachable = found.recv_timeout(MOUNT).unwrap_or(false);
        lock(&self.live).reachable = Some((id, Instant::now(), reachable));
    }

    /// Ends all work for a device that was removed from the list.
    pub fn forget(&self, udid: &str) {
        // It leaves the list itself, so that no second one starts while it still copies.
        if let Some(worker) = lock(&self.workers).get(udid) {
            worker.ended.store(true, Ordering::Relaxed);
            worker.gone.store(true, Ordering::Relaxed);
            worker.wake.notify_one();
        }
        {
            let mut live = lock(&self.live);
            if let Some(active) = live.active.remove(udid)
                && let Some(stop) = live.stops.get(&active.job)
            {
                stop.store(true, Ordering::Relaxed);
            }
            if let Some(stop) = live.reading.get(udid) {
                stop.store(true, Ordering::Relaxed);
            }
            live.scan_due.remove(udid);
            live.hints_due.remove(udid);
            live.arrived.remove(udid);
            live.problems.remove(udid);
        }
        self.recount_all();
    }

    fn publish(&self) {
        let read = {
            let store = lock(&self.store);
            let catalog = store.catalog_revision();
            store
                .archives()
                .and_then(|a| Ok((a, store.jobs()?, catalog)))
        };
        let (archives, jobs, catalog) = match read {
            Ok(read) => read,
            Err(error) => {
                tracing::error!(%error, "could not read import state");
                return;
            }
        };
        let imports = {
            let live = lock(&self.live);
            let reachable = matches!(
                (archives.first(), &live.reachable),
                (Some(archive), Some((id, _, true))) if *id == archive.id
            );
            let media = live.libraries.iter().map(|(udid, library)| {
                let entry = DeviceMedia {
                    scanning: live.scanning.get(udid).copied(),
                    problem: live.problems.get(udid).cloned(),
                    library: library.clone(),
                };
                (udid.clone(), entry)
            });
            Imports {
                archives,
                reachable,
                jobs,
                media: media.collect(),
                active: live.active.values().cloned().collect(),
                catalog,
            }
        };
        self.hub.set_imports(imports);
    }
}

fn read_small(source: &mut dyn Source, path: &str, limit: u64) -> Result<Vec<u8>, SourceError> {
    let mut bytes = Vec::new();
    let mut too_large = false;
    source.read(path, 0, &mut |chunk| {
        too_large = (bytes.len() + chunk.len()) as u64 > limit;
        if too_large {
            return ControlFlow::Break(());
        }
        bytes.extend_from_slice(chunk);
        ControlFlow::Continue(())
    })?;
    if too_large {
        return Err(SourceError::Failed("the file is too large".into()));
    }
    Ok(bytes)
}

/// Counts what an earlier attempt already wrote.
fn has_room(archive: &Archive, request: &Job) -> bool {
    archive.free_bytes().map_or(true, |free| {
        free >= missing_bytes(archive, request) + RESERVE
    })
}

/// The real path of a folder that may hold an archive or a copy of one.
pub fn usable_folder(path: &str) -> Result<PathBuf, String> {
    let folder = Path::new(path);
    if !folder.is_absolute() {
        return Err("a full path is needed".into());
    }
    let folder = folder.canonicalize().map_err(|e| e.to_string())?;
    if folder.to_str().is_none() {
        return Err("its name is not valid text".into());
    }
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let mounted = read("/proc/self/mountinfo");
    if is_on_a_device(&folder, &mounted) {
        return Err("it is on a phone or tablet".into());
    }
    if lacks_its_drive(&folder, &read("/etc/fstab"), &mounted) {
        return Err("the drive that belongs there is not connected".into());
    }
    Ok(folder)
}

/// Nothing is ever written to a device, also not through another program's mount.
fn is_on_a_device(folder: &Path, mountinfo: &str) -> bool {
    device_mounts(mountinfo)
        .iter()
        .any(|at| folder.starts_with(at))
        || folder.components().any(|part| {
            let name = part.as_os_str().to_string_lossy();
            name.starts_with("afc:host=") || name.starts_with("gphoto2:host=")
        })
}

/// Whether a drive that is set up for this place in fstab is not mounted there.
fn lacks_its_drive(folder: &Path, fstab: &str, mountinfo: &str) -> bool {
    let mounted: Vec<PathBuf> = mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(4).map(unescape))
        .collect();
    fstab
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_whitespace().nth(1).map(unescape))
        .any(|at| at != Path::new("/") && folder.starts_with(&at) && !mounted.contains(&at))
}

fn waits_for(error: &SourceError) -> WaitFor {
    match error {
        SourceError::Locked | SourceError::Denied => WaitFor::Unlock,
        _ => WaitFor::Device,
    }
}

/// Readable, safe on every file system, and unique even if two devices share a name.
fn folder_name(name: &str, udid: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"/\:*?"<>|"#.contains(c) {
                ' '
            } else {
                c
            }
        })
        .take(60)
        .collect();
    let safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    let safe = safe.trim_matches(['.', ' ']);
    let safe = if safe.is_empty() { "Device" } else { safe };
    let from = udid.char_indices().rev().nth(3).map_or(0, |(at, _)| at);
    format!("{safe} {}", &udid[from..])
}

#[cfg(test)]
mod tests {
    use super::{folder_name, is_on_a_device, lacks_its_drive};
    use std::path::Path;

    #[test]
    fn an_empty_mount_point_is_recognized() {
        let fstab = "# <file system> <mount point>\nUUID=1 / ext4 rw 0 1\nUUID=2 /mnt/my\\040disk ext4 rw 0 2\nUUID=3 none swap sw 0 0\n";
        let root = "20 1 8:1 / / rw - ext4 /dev/sda1 rw\n";
        let both = format!("{root}21 20 8:2 / /mnt/my\\040disk rw - ext4 /dev/sdb1 rw\n");
        let inside = Path::new("/mnt/my disk/photos");
        assert!(lacks_its_drive(inside, fstab, root));
        assert!(!lacks_its_drive(inside, fstab, &both));
        assert!(!lacks_its_drive(Path::new("/home/a/photos"), fstab, root));
        let phone = "30 1 0:50 / /home/a/phone rw - fuse.ifuse ifuse rw\n";
        assert!(is_on_a_device(Path::new("/home/a/phone/DCIM"), phone));
        let gvfs = "/run/user/1000/gvfs/afc:host=0000/DCIM";
        assert!(is_on_a_device(Path::new(gvfs), ""));
        assert!(!is_on_a_device(Path::new("/home/a/photos"), phone));
    }

    #[test]
    fn folder_names_are_safe_everywhere() {
        assert_eq!(
            folder_name("Mara’s iPhone", "0000-ABCD1234"),
            "Mara’s iPhone 1234"
        );
        assert_eq!(folder_name("../../etc", "0000-ABCD1234"), "etc 1234");
        assert_eq!(folder_name("a/b:c\n", "x"), "a b c x");
        assert_eq!(folder_name("..", "0000-ABCD1234"), "Device 1234");
    }
}
