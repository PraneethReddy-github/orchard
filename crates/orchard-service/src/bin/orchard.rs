use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, Subcommand};
use orchard_core::copy::OnConflict;
use orchard_core::device::{Reading, Trust, mask};
use orchard_core::paths::Paths;
use orchard_core::protocol::{
    Bus, Check, ConnectedDevice, Finding, Reply, Request, Snapshot, Started,
};
use orchard_core::store::{JobState, JobSummary, Library, Selection, WaitFor};
use orchard_core::verify::{Depth, Problem, verify};
use orchard_service::client::{Client, ClientError};
use serde::Serialize;

const UNEXPECTED: &str = "the service sent an unexpected reply";

/// Import, verify and look after media from iPhone and iPad.
#[derive(Parser)]
#[command(name = "orchard", version)]
struct Options {
    /// Print one JSON document per result.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check that the service runs and can reach the USB device service.
    Health,
    /// Look for common reasons why a device or an import does not work.
    Diagnose,
    /// List connected and remembered devices.
    Devices {
        /// Show full device identifiers.
        #[arg(long)]
        reveal: bool,
    },
    /// Ask a connected device to trust this computer. Exits with 2 until it does.
    Trust {
        /// Name, identifier or its last characters.
        device: String,
    },
    /// Remove this computer's pairing with a device.
    Forget {
        /// Name, identifier or its last characters.
        device: String,
    },
    /// Read a device's media list again and show what is new.
    Scan {
        #[command(flatten)]
        device: Chosen,
    },
    /// Copy everything new from a device into a folder and verify it.
    Import {
        /// Folder for the originals. Defaults to the one used last.
        folder: Option<PathBuf>,
        #[command(flatten)]
        device: Chosen,
        /// Leave files alone whose name is taken, instead of adding a number.
        #[arg(long)]
        skip_conflicts: bool,
        /// Return as soon as the import is queued.
        #[arg(long)]
        detach: bool,
    },
    /// List imports, newest first.
    Imports,
    /// Pause an import until it is resumed.
    Pause { import: i64 },
    /// Continue a paused import, or stop waiting between checks.
    Resume { import: i64 },
    /// End an import. Files that already arrived stay.
    Cancel { import: i64 },
    /// Import the files that failed once more.
    Retry { import: i64 },
    /// Show why files of an import failed.
    Failures { import: i64 },
    /// Check an archive against its own records. Works offline and without the service.
    Verify {
        folder: PathBuf,
        /// Compare only sizes, which cannot notice changed contents.
        #[arg(long)]
        quick: bool,
    },
}

#[derive(clap::Args)]
struct Chosen {
    /// Name, identifier or its last characters. Needed only if several are connected.
    #[arg(long)]
    device: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Options::parse()).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("orchard: {error}");
            ExitCode::from(match error.downcast_ref::<ClientError>() {
                Some(ClientError::NotRunning) => 3,
                _ => 1,
            })
        }
    }
}

async fn run(options: Options) -> anyhow::Result<ExitCode> {
    let json = options.json;
    if let Command::Verify { folder, quick } = &options.command {
        return check(folder, *quick, json);
    }
    let socket = Paths::from_env()?.socket();
    let mut client = Client::connect(&socket).await?;
    match options.command {
        Command::Verify { .. } => unreachable!("handled without the service"),
        Command::Scan { device } => {
            let udid = device.find(&mut client).await?;
            let before = media(&snapshot(&mut client).await?, &udid).0;
            client.call(Request::Scan { udid: udid.clone() }).await?;
            let snapshot = settled(&socket, &udid, before).await?;
            let (_, library) = media(&snapshot, &udid);
            if json {
                print_json(&library)?;
            } else if let Some(library) = library {
                println!("{}", library_text(&library));
            }
        }
        Command::Import {
            folder,
            device,
            skip_conflicts,
            detach,
        } => {
            let udid = device.find(&mut client).await?;
            let archive = match folder {
                Some(folder) => {
                    let path = std::path::absolute(&folder)?;
                    let path = path
                        .to_str()
                        .context("the folder's name is not valid text")?;
                    let request = Request::AddArchive { path: path.into() };
                    match client.call(request).await? {
                        Reply::Archive(archive) => archive,
                        _ => anyhow::bail!(UNEXPECTED),
                    }
                }
                None => snapshot(&mut client)
                    .await?
                    .imports
                    .archives
                    .into_iter()
                    .next()
                    .context("name the folder for the originals: orchard import FOLDER")?,
            };
            settled(&socket, &udid, None).await?;
            let request = Request::StartImport {
                udid,
                archive: archive.id,
                selection: Selection::New,
                on_conflict: if skip_conflicts {
                    OnConflict::Skip
                } else {
                    OnConflict::KeepBoth
                },
            };
            let Reply::Import(started) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            let text = match started {
                Started::Queued { job } if !detach => return follow(&socket, job, json).await,
                Started::Queued { job } => format!("Import {job} is queued."),
                Started::NothingNew => format!(
                    "Nothing new. Everything found on the device is in {}.",
                    archive.path
                ),
                Started::ScanIncomplete => {
                    "Nothing new was found, but no complete list of the device's photos could be read.".into()
                }
                Started::AlreadyQueued => {
                    "Unfinished imports already cover everything new. See: orchard imports".into()
                }
            };
            if json {
                print_json(&started)?;
            } else {
                println!("{text}");
            }
            if started == Started::ScanIncomplete {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Imports => {
            let jobs = snapshot(&mut client).await?.imports.jobs;
            if json {
                print_json(&jobs.into_iter().map(conceal_job).collect::<Vec<_>>())?;
            } else if jobs.is_empty() {
                println!("No imports yet.");
            } else {
                for job in &jobs {
                    println!("{}  {}", job.id, job_text(job));
                }
            }
        }
        Command::Pause { import } => {
            control(
                &mut client,
                Request::PauseImport { job: import },
                json,
                "Paused.",
            )
            .await?;
        }
        Command::Resume { import } => {
            control(
                &mut client,
                Request::ResumeImport { job: import },
                json,
                "Resumed.",
            )
            .await?;
        }
        Command::Cancel { import } => {
            let text = "Cancelled. Files that already arrived were kept.";
            control(
                &mut client,
                Request::CancelImport { job: import },
                json,
                text,
            )
            .await?;
        }
        Command::Retry { import } => {
            control(
                &mut client,
                Request::RetryFailed { job: import },
                json,
                "Queued again.",
            )
            .await?;
        }
        Command::Failures { import } => {
            let Reply::Failures(failed) = client.call(Request::Failures { job: import }).await?
            else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&failed)?;
            } else {
                for file in &failed {
                    println!("{}: {}", file.path, file.reason);
                }
            }
        }
        Command::Health => {
            let Reply::Health(health) = client.call(Request::Health).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            let healthy = health.bus == Bus::Online;
            if json {
                print_json(&health)?;
            } else {
                println!("Service    {} running", health.version);
                println!("USB        {}", bus_text(&health.bus));
                println!("Connected  {}", health.connected);
                if health.simulated {
                    println!("Devices are simulated.");
                }
            }
            return Ok(ExitCode::from(if healthy { 0 } else { 2 }));
        }
        Command::Diagnose => {
            let Reply::Diagnosis(checks) = client.call(Request::Diagnose).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&checks)?;
            } else {
                for check in &checks {
                    println!("{}", check_text(check));
                }
            }
            let trouble = checks.iter().any(|c| c.ok == Some(false));
            return Ok(ExitCode::from(if trouble { 2 } else { 0 }));
        }
        Command::Devices { reveal } => {
            let Reply::Snapshot(mut snapshot) = client.call(Request::Snapshot).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if !reveal {
                conceal(&mut snapshot);
            }
            if json {
                print_json(&snapshot)?;
            } else {
                print_devices(&snapshot);
            }
        }
        Command::Trust { device } => {
            let udid = known(&mut client, &device).await?;
            let Reply::Trust(trust) = client.call(Request::RequestTrust { udid }).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&serde_json::json!({ "trust": trust }))?;
            } else {
                println!("{}", trust_text(trust));
            }
            return Ok(ExitCode::from(match trust {
                Trust::Trusted => 0,
                _ => 2,
            }));
        }
        Command::Forget { device } => {
            let udid = known(&mut client, &device).await?;
            client.call(Request::Forget { udid }).await?;
            if json {
                print_json(&serde_json::json!({ "forgotten": true }))?;
            } else {
                println!("Forgotten.");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn control(
    client: &mut Client,
    request: Request,
    json: bool,
    text: &str,
) -> anyhow::Result<()> {
    client.call(request).await?;
    if json {
        print_json(&serde_json::json!({ "done": true }))
    } else {
        println!("{text}");
        Ok(())
    }
}

async fn snapshot(client: &mut Client) -> anyhow::Result<Snapshot> {
    match client.call(Request::Snapshot).await? {
        Reply::Snapshot(snapshot) => Ok(snapshot),
        _ => anyhow::bail!(UNEXPECTED),
    }
}

/// Finds a device that is connected or was connected before.
async fn known(client: &mut Client, text: &str) -> anyhow::Result<String> {
    let snapshot = snapshot(client).await?;
    let connected = snapshot.connected.iter().map(|d| {
        let name = d.facts.as_ref().map(|f| f.name.as_str());
        (&d.udid, name)
    });
    let before = snapshot
        .remembered
        .iter()
        .map(|d| (&d.udid, Some(d.name.as_str())));
    let found: BTreeSet<&String> = connected
        .chain(before)
        .filter(|(udid, name)| *name == Some(text) || (text.len() >= 4 && udid.ends_with(text)))
        .map(|(udid, _)| udid)
        .collect();
    let mut found = found.into_iter();
    let udid = found.next().context("no such device is known")?;
    anyhow::ensure!(
        found.next().is_none(),
        "several devices match: use a longer part of the identifier"
    );
    Ok(udid.clone())
}

impl Chosen {
    async fn find(&self, client: &mut Client) -> anyhow::Result<String> {
        let snapshot = snapshot(client).await?;
        let wanted = |d: &&ConnectedDevice| {
            self.device.as_ref().is_none_or(|text| {
                d.udid.ends_with(text.as_str()) || d.facts.as_ref().is_some_and(|f| f.name == *text)
            })
        };
        let mut found = snapshot.connected.iter().filter(wanted);
        let device = found.next().context("no such device is connected")?;
        anyhow::ensure!(
            found.next().is_none(),
            "several devices match: choose one with --device"
        );
        anyhow::ensure!(
            device.trust == Trust::Trusted,
            "the device is {}",
            trust_text(device.trust)
        );
        Ok(device.udid.clone())
    }
}

/// When the media list was read, and what it holds.
fn media(snapshot: &Snapshot, udid: &str) -> (Option<i64>, Option<Library>) {
    let library = snapshot
        .imports
        .media
        .get(udid)
        .and_then(|m| m.library.clone());
    (library.as_ref().map(|l| l.scanned), library)
}

/// Waits until the media list is newer than `before`, or exists at all.
async fn settled(socket: &Path, udid: &str, before: Option<i64>) -> anyhow::Result<Snapshot> {
    let mut updates = Client::connect(socket).await?.subscribe().await?;
    loop {
        let snapshot = updates.next().await?;
        anyhow::ensure!(
            snapshot.connected.iter().any(|d| d.udid == udid),
            "the device was disconnected"
        );
        if let Some(problem) = snapshot
            .imports
            .media
            .get(udid)
            .and_then(|m| m.problem.clone())
        {
            anyhow::bail!("the media list could not be read: {problem}");
        }
        let scanned = media(&snapshot, udid).0;
        if scanned.is_some() && scanned != before {
            return Ok(snapshot);
        }
    }
}

async fn follow(socket: &Path, id: i64, json: bool) -> anyhow::Result<ExitCode> {
    let mut updates = Client::connect(socket).await?.subscribe().await?;
    let mut last = String::new();
    loop {
        let snapshot = updates.next().await?;
        let Some(job) = snapshot.imports.jobs.iter().find(|j| j.id == id) else {
            continue;
        };
        let ended = matches!(
            job.state,
            JobState::Done | JobState::Incomplete | JobState::Cancelled
        );
        // Progress goes to stderr, so that stdout holds nothing but the result.
        let text = job_text(job);
        if !json && !ended && text != last {
            eprintln!("{text}");
            last = text;
        }
        if ended {
            if json {
                print_json(&conceal_job(job.clone()))?;
            } else {
                println!("{}", job_text(job));
                if job.failed > 0 {
                    println!("See the reasons with: orchard failures {id}");
                }
            }
            return Ok(ExitCode::from(if job.state == JobState::Done {
                0
            } else {
                2
            }));
        }
    }
}

fn check(folder: &Path, quick: bool, json: bool) -> anyhow::Result<ExitCode> {
    let depth = if quick { Depth::Size } else { Depth::Hash };
    let mut told = Instant::now();
    let checked = verify(
        folder,
        depth,
        &AtomicBool::new(false),
        &mut |done, total| {
            if !json && told.elapsed() >= Duration::from_secs(2) {
                told = Instant::now();
                eprintln!("{done} of {total} files checked");
            }
        },
    )?;
    if json {
        let mut report = serde_json::to_value(&checked)?;
        // Sizes alone prove nothing about contents.
        report["sound"] = (!quick && checked.is_sound()).into();
        report["contents_read"] = (!quick).into();
        print_json(&report)?;
    } else {
        for finding in &checked.problems {
            let word = match finding.problem {
                Problem::Missing => "missing",
                Problem::Changed => "changed",
                Problem::Unreadable => "unreadable",
            };
            let detail = finding.detail.as_ref().map(|d| format!(": {d}"));
            println!("{word}  {}{}", finding.path, detail.unwrap_or_default());
        }
        if checked.lost_records > 0 {
            println!(
                "{} records were damaged, so their files were not checked.",
                checked.lost_records
            );
        }
        if quick {
            println!(
                "{} files have the expected size. Contents were not read.",
                checked.size_matches
            );
        } else {
            println!(
                "{} files match their records in this archive.",
                checked.verified
            );
        }
        if checked.problems.is_empty() && !checked.is_sound() && checked.lost_records == 0 {
            println!("This archive has no records yet, so nothing was proven.");
        }
    }
    Ok(ExitCode::from(if checked.is_sound() { 0 } else { 2 }))
}

fn library_text(library: &Library) -> String {
    let mut text = format!(
        "{} photos and videos on the device, {} new ({:.1} GB)",
        library.assets,
        library.new_assets,
        library.new_bytes as f64 / 1e9
    );
    if library.unread > 0 {
        text += &format!(
            "\n{} entries could not be read, so there may be more.",
            library.unread
        );
    }
    text
}

fn job_text(job: &JobSummary) -> String {
    let state = match job.state {
        JobState::Queued => "queued",
        JobState::Running => "importing",
        JobState::Paused => "paused",
        JobState::Waiting => match job.waiting_for {
            Some(WaitFor::Unlock) => "waiting: unlock the device",
            Some(WaitFor::Drive) => "waiting: connect the drive with the archive",
            Some(WaitFor::RightDrive) => "waiting: another drive is mounted at the archive's place",
            Some(WaitFor::Space) => "waiting: the drive is full",
            Some(WaitFor::Writable) => "waiting: the archive cannot be written",
            Some(WaitFor::Device) | None => "waiting: connect the device",
        },
        JobState::Done => "done",
        JobState::Incomplete => "finished with problems",
        JobState::Cancelled => "cancelled",
    };
    format!(
        "{state}: {} of {} files, {} imported, {} already there, {} skipped, {} failed",
        job.settled_files, job.files, job.imported, job.already_present, job.skipped, job.failed
    )
}

fn conceal_job(mut job: JobSummary) -> JobSummary {
    job.device = mask(&job.device);
    job
}

fn print_json(value: &impl Serialize) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn conceal(snapshot: &mut Snapshot) {
    for device in &mut snapshot.connected {
        device.udid = device.masked_id.clone();
        if let Some(facts) = &mut device.facts
            && let Reading::Known(serial) = &mut facts.serial
        {
            *serial = mask(serial);
        }
    }
    for device in &mut snapshot.remembered {
        device.udid = mask(&device.udid);
    }
    for job in &mut snapshot.imports.jobs {
        job.device = mask(&job.device);
    }
    snapshot.imports.media = std::mem::take(&mut snapshot.imports.media)
        .into_iter()
        .map(|(udid, media)| (mask(&udid), media))
        .collect();
}

fn check_text(check: &Check) -> String {
    let name = match check.finding {
        Finding::DeviceService => "USB device service",
        Finding::Cable => "Cable",
        Finding::Speed => "Connection speed",
        Finding::OtherPrograms => "Other programs using the device",
        Finding::DeadMounts => "Device folders that stopped answering",
        Finding::ImportFolder => "Import folder",
    };
    let state = match check.ok {
        Some(true) => "ok",
        Some(false) => "look here",
        None => "unknown",
    };
    match &check.detail {
        Some(detail) => format!("{state:<10} {name}: {detail}"),
        None => format!("{state:<10} {name}"),
    }
}

fn bus_text(bus: &Bus) -> String {
    match bus {
        Bus::Starting => "starting".into(),
        Bus::Online => "ready".into(),
        Bus::Offline { reason } => format!("unavailable: {reason}"),
    }
}

fn trust_text(trust: Trust) -> &'static str {
    match trust {
        Trust::Checking => "checking",
        Trust::Untrusted => "not trusted yet",
        Trust::Pending => "waiting: unlock the device and tap Trust",
        Trust::Denied => "trust was declined on the device",
        Trust::Locked => "locked: enter the passcode on the device",
        Trust::Trusted => "ready",
        Trust::Unreachable => "not answering",
    }
}

fn print_devices(snapshot: &Snapshot) {
    if snapshot.bus != Bus::Online {
        println!("USB {}", bus_text(&snapshot.bus));
    }
    if snapshot.connected.is_empty() {
        println!("No device is connected.");
    }
    for device in &snapshot.connected {
        let name = device.facts.as_ref().map_or("Unnamed device", |f| &f.name);
        let state = trust_text(device.trust);
        println!("{name}  {}  {state}", device.udid);
    }
    for device in &snapshot.remembered {
        println!("remembered: {}  {}", device.name, device.udid);
    }
}
