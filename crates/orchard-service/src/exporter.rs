//! Copies of saved originals for other uses: sorted into folders, or converted.
//!
//! One export runs at a time, on its own thread. Originals are only read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use orchard_core::catalog::Piece;
use orchard_core::convert::{self, Action, ConvertError, Job, Metadata, Note};
use orchard_core::media::{Format, Part, format};
use orchard_core::organize::{self, Item, Outcome, Plan, Status, Template, Zone};
use orchard_core::output::OutputError;
use orchard_core::protocol::{
    ErrorCode, ExportItem, ExportPlan, ExportResult, ExportState, ExportTask, ExportWhat, Exported,
    Failure,
};
use orchard_core::store::Store;

use crate::gallery::rank;
use crate::hub::{Hub, lock, storage};
use crate::importer::usable_folder;
use crate::keeper::{page, sentence};

const PROGRESS: Duration = Duration::from_millis(250);
const JPEG_QUALITY: u8 = 90;
const LAST_WAIT: Duration = Duration::from_secs(5);

pub struct Exporter {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    state: ExportState,
    stop: Arc<AtomicBool>,
    plan: Option<Planned>,
    items: Vec<ExportItem>,
    /// Never used twice, so that an old window cannot apply a plan it does not show.
    plans: u32,
}

/// What a finished run leaves behind.
#[derive(Default)]
struct Outcomes {
    items: Vec<ExportItem>,
    plan: Option<Planned>,
    stopped: bool,
}

struct Planned {
    plan: Plan,
    /// What was selected and cannot be read. The result has to name it as well.
    missing: Vec<ExportItem>,
}

/// One file of an asset, on the device or saved.
struct Original {
    udid: String,
    key: String,
    piece: Piece,
    /// The saved file and its recorded hash. Absent if it cannot be read now.
    saved: Option<(PathBuf, String)>,
    device: String,
}

type Tell<'a> = &'a mut dyn FnMut(u64, u64, f64);

impl Exporter {
    pub fn new(hub: Arc<Hub>, store: Arc<Mutex<Store>>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            store,
            inner: Mutex::default(),
        })
    }

    pub fn stop(&self) {
        lock(&self.inner).stop.store(true, Ordering::Relaxed);
    }

    /// Before the service ends, so that no program goes on and no partial file stays.
    pub fn stop_and_wait(&self) {
        self.stop();
        let started = Instant::now();
        while lock(&self.inner).state.task.is_some() && started.elapsed() < LAST_WAIT {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Converts at once. Sorting into folders only plans, and waits for `apply`.
    pub fn start(
        self: &Arc<Self>,
        assets: BTreeMap<String, Vec<String>>,
        output: &str,
        what: ExportWhat,
    ) -> Result<(), Failure> {
        let output = usable_folder(output)
            .map_err(|reason| refused(&format!("This folder cannot be used: {reason}.")))?;
        // Said now, while the person still looks at what they typed.
        let template = match &what {
            ExportWhat::Originals { template, .. } => {
                Some(Template::parse(template).map_err(|e| refused(&sentence(&e.to_string())))?)
            }
            _ => None,
        };
        if assets.values().all(Vec::is_empty) {
            return Err(refused("Nothing saved was selected."));
        }
        let exporter = self.clone();
        let folder = output.to_string_lossy().into_owned();
        self.run(folder, None, move |stop, tell, _| {
            let (originals, mut items) = exporter.originals(&assets, stop)?;
            if let (Some(template), ExportWhat::Originals { utc, .. }) = (template, &what) {
                let zone = if *utc { Zone::Utc } else { Zone::Local };
                let mut wanted = Vec::new();
                for original in originals {
                    match item(&original) {
                        Some(item) => wanted.push(item),
                        None => items.push(unreadable(&name_in(&original.piece.path))),
                    }
                }
                let plan = organize::plan(&wanted, &template, zone, &output, stop);
                let Some(plan) = plan.map_err(|e| words(&e))? else {
                    return Ok(Outcomes {
                        stopped: true,
                        ..Outcomes::default()
                    });
                };
                let missing = items.clone();
                items.extend(plan.entries.iter().map(planned));
                return Ok(Outcomes {
                    items,
                    plan: Some(Planned { plan, missing }),
                    stopped: false,
                });
            }
            let stopped = convert_all(&originals, &output, &what, stop, tell, &mut items);
            Ok(Outcomes {
                items,
                plan: None,
                stopped,
            })
        })
    }

    /// Copies exactly what the plan with this number said.
    pub fn apply(self: &Arc<Self>, number: u32) -> Result<(), Failure> {
        let folder = lock(&self.inner).state.folder.clone();
        self.run(folder, Some(number), move |stop, tell, plan| {
            let Planned { plan, missing } = plan.ok_or("There was nothing to copy.")?;
            // The drive may be gone since the plan was made.
            let output = plan.output.to_string_lossy();
            usable_folder(&output)
                .map_err(|reason| format!("This folder cannot be used: {reason}."))?;
            let total = plan.entries.len() as u64;
            let mut end = 0;
            let ends: Vec<u64> = plan
                .entries
                .iter()
                .map(|entry| {
                    end += entry.item.size;
                    end
                })
                .collect();
            let report = organize::run(&plan, stop, &mut |done, bytes| {
                let share = done as f64 / bytes.max(1) as f64;
                let files = ends.partition_point(|end| *end <= done);
                tell(files as u64, total, share);
            })
            .map_err(|error| words(&error))?;
            let items = report.entries.into_iter().map(|done| {
                let (outcome, detail) = match done.outcome {
                    Outcome::Created => (Exported::Made, None),
                    Outcome::AlreadyPresent => (Exported::Present, None),
                    Outcome::Mismatch => (Exported::Failed, Some(sentence(CHANGED))),
                    Outcome::Failed(why) => (Exported::Failed, Some(sentence(&why))),
                    Outcome::NotDone => (Exported::NotReached, None),
                };
                ExportItem {
                    source: name_of(&done.source),
                    target: done.target,
                    outcome,
                    detail,
                }
            });
            Ok(Outcomes {
                items: missing.into_iter().chain(items).collect(),
                plan: None,
                stopped: report.stopped,
            })
        })
    }

    /// Takes a plan or a result off the screen.
    pub fn dismiss(&self) {
        let mut inner = lock(&self.inner);
        if inner.state.task.is_none() {
            // The next export probably goes to the same place.
            inner.state = ExportState {
                folder: std::mem::take(&mut inner.state.folder),
                ..ExportState::default()
            };
            inner.plan = None;
            inner.items = Vec::new();
        }
        self.hub.set_export(inner.state.clone());
    }

    pub fn items(&self, offset: usize, limit: usize) -> (Vec<ExportItem>, bool) {
        page(lock(&self.inner).items.iter().skip(offset).cloned(), limit)
    }

    /// Every file of the assets that is on a device or saved, and assets without any.
    fn originals(
        &self,
        assets: &BTreeMap<String, Vec<String>>,
        stop: &AtomicBool,
    ) -> Result<(Vec<Original>, Vec<ExportItem>), String> {
        let (archives, remembered) = {
            let store = lock(&self.store);
            let read = store
                .archives()
                .and_then(|archives| Ok((archives, store.remembered()?)));
            read.map_err(|error| storage(error).message)?
        };
        let (mut found, mut missing) = (Vec::new(), Vec::new());
        for (device, keys) in assets {
            let known = remembered.iter().find(|d| d.udid == *device);
            let name = known.map_or("iPhone", |d| &d.name);
            for key in keys {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // Locked for each one, so that a large export does not hold up everything else.
                let pieces = lock(&self.store).pieces(device, key);
                let pieces = pieces.map_err(|error| storage(error).message)?;
                let before = found.len();
                for piece in pieces {
                    // A former version that was never saved is nobody's loss now.
                    if piece.copies.is_empty() && !piece.on_device {
                        continue;
                    }
                    let saved = piece.copies.iter().find_map(|copy| {
                        let archive = archives.iter().find(|a| a.id == copy.archive)?;
                        let path = Path::new(&archive.path).join(&copy.path);
                        let is_there = path
                            .symlink_metadata()
                            .is_ok_and(|m| m.is_file() && m.len() == piece.size);
                        is_there.then(|| (path, copy.sha256.clone()))
                    });
                    found.push(Original {
                        udid: device.clone(),
                        key: key.clone(),
                        piece,
                        saved,
                        device: name.into(),
                    });
                }
                if found.len() == before {
                    missing.push(unreadable(&name_in(key)));
                }
            }
        }
        Ok((found, missing))
    }

    fn run(
        self: &Arc<Self>,
        folder: String,
        number: Option<u32>,
        work: impl FnOnce(&AtomicBool, Tell, Option<Planned>) -> Result<Outcomes, String>
        + Send
        + 'static,
    ) -> Result<(), Failure> {
        let (stop, plan) = {
            let mut inner = lock(&self.inner);
            if inner.state.task.is_some() {
                return Err(Failure {
                    code: ErrorCode::Busy,
                    message: "Another export is running. Wait for it, or stop it.".into(),
                });
            }
            if number.is_some() && number != inner.state.plan.map(|plan| plan.number) {
                return Err(refused("This list is out of date. Make it again."));
            }
            let plan = inner.plan.take().filter(|_| number.is_some());
            inner.stop = Arc::default();
            inner.items = Vec::new();
            inner.state = ExportState {
                folder,
                task: Some(ExportTask::default()),
                ..ExportState::default()
            };
            self.hub.set_export(inner.state.clone());
            (inner.stop.clone(), plan)
        };
        let exporter = self.clone();
        std::thread::spawn(move || {
            let mut told = Instant::now();
            let mut tell = |files: u64, total: u64, share: f64| {
                if told.elapsed() < PROGRESS {
                    return;
                }
                told = Instant::now();
                let mut inner = lock(&exporter.inner);
                inner.state.task = Some(ExportTask {
                    files,
                    total,
                    percent: (share.clamp(0.0, 1.0) * 100.0) as u32,
                });
                exporter.hub.set_export(inner.state.clone());
            };
            // A bug in one export must not keep every later one from starting.
            let worked = std::panic::AssertUnwindSafe(|| work(&stop, &mut tell, plan));
            let result = std::panic::catch_unwind(worked)
                .unwrap_or_else(|_| Err("Something went wrong inside the service.".into()));
            exporter.finish(result);
        });
        Ok(())
    }

    fn finish(&self, result: Result<Outcomes, String>) {
        let mut inner = lock(&self.inner);
        inner.state.task = None;
        match result {
            Err(problem) => inner.state.problem = Some(problem),
            Ok(outcomes) => {
                let count = |wanted| {
                    let same = outcomes.items.iter().filter(|i| i.outcome == wanted);
                    same.count() as u64
                };
                if outcomes.plan.is_some() {
                    inner.plans += 1;
                    inner.state.plan = Some(ExportPlan {
                        number: inner.plans,
                        new: count(Exported::Planned),
                        present: count(Exported::Present),
                        failed: count(Exported::Failed),
                    });
                } else {
                    inner.state.result = Some(ExportResult {
                        made: count(Exported::Made),
                        present: count(Exported::Present),
                        failed: count(Exported::Failed),
                        not_reached: count(Exported::NotReached),
                        stopped: outcomes.stopped,
                    });
                }
                inner.plan = outcomes.plan;
                inner.items = outcomes.items;
                // What needs a look comes first.
                inner.items.sort_by_key(|i| i.outcome != Exported::Failed);
            }
        }
        self.hub.set_export(inner.state.clone());
    }
}

const CHANGED: &str = "the original is not what was recorded about it any more";

fn item(original: &Original) -> Option<Item> {
    let (path, sha256) = original.saved.clone()?;
    Some(Item {
        path,
        scope: original.udid.clone(),
        relative: original.piece.path.clone(),
        size: original.piece.size,
        sha256,
        taken: original.piece.modified,
        device: original.device.clone(),
    })
}

fn unreadable(name: &str) -> ExportItem {
    ExportItem {
        source: name.into(),
        target: String::new(),
        outcome: Exported::Failed,
        detail: Some("It is not saved yet, or the drive with its archive is not connected.".into()),
    }
}

fn planned(entry: &organize::Entry) -> ExportItem {
    let (outcome, detail) = match entry.status {
        Status::New => (Exported::Planned, None),
        Status::Present => (Exported::Present, None),
        Status::NoName => (Exported::Failed, Some("No free name was found.".into())),
    };
    ExportItem {
        source: name_of(&entry.item.path),
        target: entry.target.clone(),
        outcome,
        detail,
    }
}

/// The files of one asset that an export uses. A person expects to get the edit, so one
/// that is not saved is not replaced by the original without a word.
fn suitable<'a>(files: &[&'a Original], what: &ExportWhat) -> Vec<&'a Original> {
    let best = |wanted: Format| {
        files
            .iter()
            .filter(|o| format(&o.piece.path) == wanted)
            .filter_map(|o| Some((rank(&o.piece)?, *o)))
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, original)| original)
    };
    match what {
        ExportWhat::Jpeg { .. } => best(Format::Image).into_iter().collect(),
        ExportWhat::Mp4 { .. } => best(Format::Video).into_iter().collect(),
        _ => [Format::Image, Format::Video]
            .into_iter()
            .filter_map(best)
            .collect(),
    }
}

/// True when it was stopped.
fn convert_all(
    originals: &[Original],
    output: &Path,
    what: &ExportWhat,
    stop: &AtomicBool,
    tell: Tell,
    items: &mut Vec<ExportItem>,
) -> bool {
    let action = match *what {
        ExportWhat::Jpeg { longest_side } => Action::ToJpeg {
            quality: JPEG_QUALITY,
            longest_side,
        },
        ExportWhat::Mp4 {
            quality,
            longest_side,
        } => Action::ToMp4 {
            quality,
            longest_side,
        },
        ExportWhat::WithoutLocation => Action::Copy {
            metadata: Metadata::WithoutLocation,
        },
        ExportWhat::WithoutMetadata | ExportWhat::Originals { .. } => Action::Copy {
            metadata: Metadata::None,
        },
    };
    let mut assets: BTreeMap<(&str, &str), Vec<&Original>> = BTreeMap::new();
    for original in originals {
        let asset = (original.udid.as_str(), original.key.as_str());
        assets.entry(asset).or_default().push(original);
    }
    let mut chosen = Vec::new();
    for files in assets.values() {
        let fitting = suitable(files, what);
        if fitting.is_empty() {
            let first = files.iter().min_by_key(|o| o.piece.part);
            items.push(ExportItem {
                source: first.map(|o| name_in(&o.piece.path)).unwrap_or_default(),
                target: String::new(),
                outcome: Exported::Failed,
                detail: Some("There is nothing in it that could become this format.".into()),
            });
        }
        chosen.extend(fitting);
    }
    let total = chosen.len() as u64;
    // The items may be incomplete already.
    let mut stopped = stop.load(Ordering::Relaxed);
    // A full drive or a wrong folder fails for every other file, too.
    let mut halted = false;
    for (index, original) in chosen.into_iter().enumerate() {
        let source = name_in(&original.piece.path);
        stopped |= stop.load(Ordering::Relaxed);
        let item = |target: String, outcome, detail| ExportItem {
            source: source.clone(),
            target,
            outcome,
            detail,
        };
        if stopped || halted {
            items.push(item(String::new(), Exported::NotReached, None));
            continue;
        }
        let Some((path, sha256)) = original.saved.clone() else {
            items.push(unreadable(&source));
            continue;
        };
        let job = Job {
            source: path,
            output: output.into(),
            sha256: Some(sha256),
            name: export_name(original),
            action,
        };
        let done = index as u64;
        let made = convert::convert(&job, stop, &mut |share| {
            tell(done, total, (done as f64 + share) / total as f64);
        });
        tell(done + 1, total, (done + 1) as f64 / total as f64);
        items.push(match made {
            Ok(made) => {
                let notes: Vec<_> = made.notes.iter().map(note).collect();
                let detail = (!notes.is_empty()).then(|| notes.join(" "));
                item(name_of(&made.path), Exported::Made, detail)
            }
            Err(ConvertError::Stopped) => {
                stopped = true;
                item(String::new(), Exported::NotReached, None)
            }
            Err(error) => {
                halted = match &error {
                    ConvertError::Output(OutputError::Unusable(e)) | ConvertError::Io(e) => {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
                        )
                    }
                    ConvertError::Output(_) => true,
                    _ => false,
                };
                let why = match &error {
                    ConvertError::Output(error) => words(error),
                    other => sentence(&other.to_string()),
                };
                item(String::new(), Exported::Failed, Some(why))
            }
        });
    }
    stopped
}

/// Edits have names that say nothing, such as "FullSizeRender".
fn export_name(original: &Original) -> String {
    let path = match original.piece.part {
        // The key is a name without extension already.
        Part::Edit => return original.key.rsplit('/').next().unwrap_or_default().into(),
        _ => Path::new(&original.piece.path),
    };
    let stem = path.file_stem().unwrap_or_default();
    stem.to_string_lossy().into_owned()
}

fn note(note: &Note) -> &'static str {
    match note {
        Note::ToneMapped => "HDR became normal colors.",
        Note::HdrNotToneMapped => {
            "HDR became normal colors, which may look pale: ffmpeg here lacks the filter for it."
        }
        Note::ColorDepthReduced => "Fine color steps were reduced to 8 bits.",
        Note::HdrPictureReduced => "The extra brightness of the HDR picture is left out.",
        Note::MetadataUnreadable => "The date could not be read, so it may be missing.",
    }
}

fn words(error: &OutputError) -> String {
    match error {
        OutputError::InsideArchive(folder) => format!(
            "{} belongs to an archive or its second copy. Choose a folder outside of it.",
            folder.display()
        ),
        other => sentence(&other.to_string()),
    }
}

fn name_in(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).into()
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}
