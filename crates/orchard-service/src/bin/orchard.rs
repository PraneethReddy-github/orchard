use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::{Parser, Subcommand};
use orchard_core::backup::Backup;
use orchard_core::catalog::Filter;
use orchard_core::clips::{Clip, ClipKind, Hidden};
use orchard_core::contents::Kind;
use orchard_core::convert::Quality;
use orchard_core::copy::OnConflict;
use orchard_core::device::{Reading, Trust, mask};
use orchard_core::explore::{Entry, EntryKind, FilePlace};
use orchard_core::extend::{ApiSettings, EventKind, Integrations};
use orchard_core::extract::Wanted;
use orchard_core::inspect::{Inspected, LeftOut};
use orchard_core::paths::Paths;
use orchard_core::personal::{self, PersonalKind};
use orchard_core::protocol::{
    BackupContents, BackupItems, BackupStep, BackupsState, Bus, Check, ConnectedDevice, DriveSpace,
    ErrorCode, ExportFrom, ExportItem, ExportState, ExportWhat, Exported, Finding, Grant, ItemsOf,
    MirrorSound, MirrorStage, NoteKind, Phone, Reply, Request, Rights, Snapshot, Started,
    UsageReport, Wireless, WirelessState,
};
use orchard_core::replica::{self, Class};
use orchard_core::rules::{Run, RunState};
use orchard_core::store::{
    JobState, JobSummary, Library, ReportItem, Selection, Settings, WaitFor,
};
use orchard_core::verify::{Depth, Problem, verify};
use orchard_service::client::{Client, ClientError};
use orchard_service::desktop::lasting_program;
use orchard_service::desktop::tell_once;
use orchard_service::importer::usable_folder;
use orchard_service::keeper::{CLOCK_SLACK_NS, run_name};
use orchard_service::{units, update};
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

#[derive(Clone, Copy, clap::ValueEnum)]
enum ExportAs {
    /// Unchanged files, sorted into folders.
    Originals,
    Jpeg,
    Mp4,
    /// JPEG, MOV and MP4 without their location.
    NoLocation,
    /// JPEG, MOV and MP4 without date, location and camera.
    NoDetails,
}

#[derive(Subcommand)]
enum Command {
    /// Check that the service runs and can reach the USB device service.
    Health,
    /// Look for common reasons why a device or an import does not work.
    Diagnose,
    /// Let systemd start the service with every session, and look each hour that it runs.
    Background {
        /// Without it the state is shown.
        switch: Option<Switch>,
    },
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
        /// Take the place of files whose name is taken. Those are kept in `.orchard/displaced`.
        #[arg(long, conflicts_with = "skip_conflicts", requires = "yes")]
        replace_conflicts: bool,
        /// Confirms that files may be replaced.
        #[arg(long)]
        yes: bool,
        /// Return as soon as the import is queued.
        #[arg(long)]
        detach: bool,
    },
    /// List imports, newest first.
    Imports,
    /// Look for a signed update in a folder. Nothing is fetched from the network.
    Update {
        folder: PathBuf,
        /// Take the place of this AppImage. The old one stays next to it.
        #[arg(long)]
        install: bool,
    },
    /// Tell what became of every file of an import.
    Report { import: i64 },
    /// Tell how much was imported so far.
    Totals,
    /// Do this import now. Others of the same device wait.
    First { import: i64 },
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
    /// Show the clipboard history, pinned entries first.
    Clips {
        /// Only entries that contain this text.
        search: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Put an entry of the history on the clipboard again.
    Copy { entry: i64 },
    /// Stop looking at the clipboard: `on`, `off` or a number of minutes.
    Private { state: PrivateFor },
    /// Show what uses the space on every device and in every archive.
    Usage,
    /// Make copies of saved photos and videos in another folder. Originals stay as they are.
    Export {
        folder: PathBuf,
        #[arg(long = "as", value_enum, default_value_t = ExportAs::Originals)]
        kind: ExportAs,
        /// Only items whose name or folder contains this text.
        #[arg(long)]
        find: Option<String>,
        /// Folders and name of originals, such as `{year}/{month}/{name}`.
        #[arg(long, default_value = "{year}/{month}/{name}")]
        template: String,
        /// Longest side of JPEG and MP4, in pixels.
        #[arg(long)]
        side: Option<u32>,
        /// Copy originals. Without it, their names are only shown.
        #[arg(long)]
        apply: bool,
    },
    /// Look into a device when something is wrong. Nothing here changes it.
    #[command(subcommand)]
    Inspect(InspectCommand),
    /// Ask for a password in the window. It guards nothing else in this account.
    Lock {
        /// `off` also helps if the password was forgotten.
        switch: Option<Switch>,
        /// Minutes without input after which the window locks, 0 for only at its start.
        #[arg(long, default_value_t = 5)]
        minutes: u16,
    },
    /// What other programs get: answers over HTTP, news for addresses, and add-ons.
    Integrations {
        #[command(subcommand)]
        change: Option<IntegrationsCommand>,
    },
    /// Things that happen by themselves. Without more it lists the rules and what they did.
    #[command(subcommand)]
    Rules(RulesCommand),
    /// Look at files on a device and copy them. Photos on a device are only read.
    #[command(subcommand)]
    Files(FilesCommand),
    /// Back up a whole device, and look after its backups.
    #[command(subcommand)]
    Backup(BackupCommand),
    /// Phones that may connect. Without more it lists them, and what was sent and received.
    Phones {
        #[command(subcommand)]
        change: Option<PhonesCommand>,
    },
    /// The settings of the window. Without more it lists them with their values.
    Settings {
        #[command(subcommand)]
        change: Option<SettingsCommand>,
    },
    /// Notes, tasks and links for or from phones, and what phones may do here for a while.
    /// Without more it lists them.
    Handoff {
        #[command(subcommand)]
        change: Option<HandoffCommand>,
    },
    /// Show the screen of a phone in a window here. The phone begins with Screen Mirroring.
    /// Without more it tells what goes on, and the code that a phone needs.
    Mirror {
        #[command(subcommand)]
        change: Option<MirrorCommand>,
    },
    /// Offer files to a phone, and folders as ZIP files. It fetches them with its shortcut.
    Send {
        /// Name or identifier. Can be left out if there is only one phone.
        #[arg(long)]
        phone: Option<String>,
        /// Tell the result in a notification, for programs without a terminal.
        #[arg(long)]
        notify: bool,
        #[arg(required_unless_present = "notify")]
        paths: Vec<PathBuf>,
    },
    /// Check an archive against its own records. Works offline and without the service.
    Verify {
        folder: PathBuf,
        /// Compare only sizes, which cannot notice changed contents.
        #[arg(long)]
        quick: bool,
    },
    /// Keep a second copy of an archive. Works offline and without the service.
    #[command(subcommand)]
    Replica(ReplicaCommand),
}

#[derive(Subcommand)]
enum InspectCommand {
    /// List the apps on a device.
    Apps {
        #[command(flatten)]
        device: Chosen,
        /// Also those that belong to the system.
        #[arg(long)]
        all: bool,
    },
    /// List crash reports, newest first, or save some of them.
    Crashes {
        /// Reports to save, as the list names them.
        #[arg(requires = "to")]
        paths: Vec<String>,
        #[command(flatten)]
        save: SaveTo,
        #[command(flatten)]
        device: Chosen,
    },
    /// Read what a device writes into its log. It can show names, addresses and what apps do.
    Log {
        #[arg(long, default_value_t = 10)]
        seconds: u16,
        /// Confirms that private things may be shown.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        save: SaveTo,
        #[command(flatten)]
        device: Chosen,
    },
    /// Save a picture of the screen, which only some devices offer.
    Screenshot {
        #[command(flatten)]
        save: SaveTo,
        #[command(flatten)]
        device: Chosen,
    },
    /// Save facts about a device as JSON, with masked identifiers.
    Summary {
        #[command(flatten)]
        save: SaveTo,
        #[command(flatten)]
        device: Chosen,
    },
}

#[derive(clap::Args)]
struct SaveTo {
    /// Save into this folder.
    #[arg(long)]
    to: Option<PathBuf>,
    /// Leave names, addresses and identifiers in the saved file.
    #[arg(long, requires = "to")]
    plain: bool,
}

#[derive(Subcommand)]
enum MirrorCommand {
    /// Let phones in this network see this computer.
    On,
    Off,
    Volume {
        #[arg(value_parser = clap::value_parser!(u8).range(..=100))]
        percent: u8,
    },
    Mute {
        switch: Switch,
    },
    /// Every phone has to type a code again.
    Forget,
}

#[derive(Subcommand)]
enum PhonesCommand {
    /// Make a code, wait for a phone that uses it, and ask whether it may connect.
    Pair {
        /// What it may do, instead of everything but `without-asking`.
        #[arg(long, value_delimiter = ',')]
        may: Option<Vec<Right>>,
        /// A phone that is known already and only gets a new key. Its old one ends.
        #[arg(long, value_name = "PHONE")]
        replaces: Option<String>,
        /// Answer yes to the first phone with the code.
        #[arg(long)]
        yes: bool,
    },
    /// Change its name or what it may do.
    Change {
        phone: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_delimiter = ',')]
        allow: Vec<Right>,
        #[arg(long, value_delimiter = ',')]
        deny: Vec<Right>,
    },
    /// End its access at once.
    Remove { phone: String },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Right {
    SendClipboard,
    GetClipboard,
    SendFiles,
    GetFiles,
    Notes,
    /// Files from it are taken without a question.
    WithoutAsking,
}

impl Right {
    fn set(self, rights: &mut Rights, on: bool) {
        *match self {
            Self::SendClipboard => &mut rights.send_clipboard,
            Self::GetClipboard => &mut rights.get_clipboard,
            Self::SendFiles => &mut rights.send_files,
            Self::GetFiles => &mut rights.get_files,
            Self::Notes => &mut rights.notes,
            Self::WithoutAsking => &mut rights.without_asking,
        } = on;
    }
}

#[derive(Subcommand)]
enum SettingsCommand {
    /// Change one, for example: orchard settings set backups.keep 5
    Set {
        /// As `orchard settings` lists it.
        name: String,
        /// `null` for none.
        value: String,
    },
}

#[derive(Subcommand)]
enum HandoffCommand {
    /// Leave a note for a phone. It fetches it with its shortcut.
    Note {
        text: String,
        /// As a reminder.
        #[arg(long)]
        task: bool,
        #[arg(long, conflicts_with = "task")]
        link: bool,
        /// Name or identifier. Can be left out if there is only one phone.
        #[arg(long)]
        phone: Option<String>,
    },
    /// Print a whole note. A link is never opened.
    Show {
        id: String,
    },
    /// Mark a note as done.
    Done {
        id: String,
    },
    Remove {
        id: String,
    },
    /// Let a phone control music, volume and slides, or only see how busy this computer is.
    Allow {
        /// At most 480.
        #[arg(long, default_value_t = 60)]
        minutes: u32,
        /// Load, memory, free space and battery instead of control.
        #[arg(long)]
        summary: bool,
        #[arg(long)]
        phone: Option<String>,
    },
    /// Take both back at once.
    Stop {
        #[arg(long)]
        phone: Option<String>,
    },
    /// Do not lock the screen this time.
    StayUnlocked,
}

#[derive(Subcommand)]
enum IntegrationsCommand {
    /// Answer programs on this computer that have a token.
    Api {
        switch: Switch,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Make a token and show it once.
    AddToken {
        name: String,
        /// It may also run rules.
        #[arg(long)]
        act: bool,
    },
    RemoveToken {
        id: String,
    },
    /// Send a signed message to an address when something ends. Shows the secret once.
    AddHook {
        url: String,
        /// Such as import_finished, backup_finished, rule_finished or files_received.
        #[arg(long = "event", required = true, value_parser = event_kind)]
        events: Vec<EventKind>,
    },
    RemoveHook {
        id: String,
    },
    /// Copy an add-on from a folder. It does nothing until it is allowed.
    AddAddon {
        folder: PathBuf,
    },
    /// Show what an add-on asks for, and allow exactly that with the digest that is shown.
    Allow {
        id: String,
        #[arg(long)]
        digest: Option<String>,
    },
    Block {
        id: String,
    },
    /// Also removes what it kept.
    RemoveAddon {
        id: String,
    },
    /// Send a trial event to `hook:` or `addon:` and its identifier.
    Test {
        target: String,
    },
}

fn event_kind(text: &str) -> Result<EventKind, String> {
    serde_json::from_value(text.into()).map_err(|_| "there is no such event".into())
}

#[derive(Subcommand)]
enum RulesCommand {
    /// List rules and what happened.
    List,
    /// Begin a rule now and wait for its end. Exits with 2 if it did not do everything.
    Run {
        /// Name or identifier.
        rule: String,
        /// Identifier of the device, if several are connected.
        #[arg(long)]
        device: Option<String>,
    },
    /// Stop a rule that is running.
    Stop { rule: String },
    /// Tell what a rule would do now, without doing it.
    Preview {
        rule: String,
        #[arg(long)]
        device: Option<String>,
    },
    /// Add or change a rule. Reads it as JSON, as `--json rules list` prints it.
    Save,
    /// Delete a rule and its history. Files stay as they are.
    Remove { rule: String },
}

#[derive(Subcommand)]
enum BackupCommand {
    /// Keep backups in this folder, or in a new one inside if it holds other things.
    Folder { folder: PathBuf },
    /// Make a backup. The device may ask for its passcode.
    Create {
        #[command(flatten)]
        device: Chosen,
        /// Go on although the drive may be too small.
        #[arg(long)]
        confirm: bool,
    },
    /// List backups, newest first.
    List,
    /// Read every file of a backup again. Exits with 2 if any is damaged.
    Check {
        /// As shown by `list`.
        backup: String,
        #[command(flatten)]
        of: Owner,
    },
    /// Show how much changed from one backup to a later one.
    Compare {
        old: String,
        new: String,
        #[command(flatten)]
        of: Owner,
    },
    /// Delete a backup. The newest good one of a device always stays.
    Remove {
        backup: String,
        #[command(flatten)]
        of: Owner,
    },
    /// Show what is in a backup. Without more it lists personal data, apps and what takes room.
    /// Asks for the password if there is one, or reads it from standard input. The service
    /// keeps the backup open until nobody used it for ten minutes.
    Show {
        backup: String,
        #[command(flatten)]
        part: BackupPart,
        #[command(flatten)]
        of: Owner,
    },
    /// Copy something out of a backup into a new folder. The backup stays as it is.
    Extract {
        backup: String,
        #[command(flatten)]
        part: BackupPart,
        /// The new folder is made in here.
        #[arg(long)]
        to: PathBuf,
        #[command(flatten)]
        of: Owner,
    },
    /// Replace what is on a connected device by a backup. Shows first what that means, and then
    /// asks for the name of the device. Works only in a terminal, never from a script.
    Restore {
        backup: String,
        /// The device that gets the backup.
        #[arg(long)]
        to: String,
        #[command(flatten)]
        of: Owner,
    },
    /// Close the backup that `show` or `extract` opened, and forget its keys.
    Close,
    /// Encrypt all backups of a device with a password, or stop that. Asks for the password,
    /// or reads it from standard input.
    Password {
        state: Switch,
        #[command(flatten)]
        device: Chosen,
    },
    /// Stop what is being done with backups.
    Stop,
}

#[derive(clap::Args)]
struct BackupPart {
    /// All of one kind.
    #[arg(value_enum)]
    kind: Option<PersonalData>,
    /// Only this conversation, by the number that `show <backup> messages` gives.
    #[arg(long, conflicts_with_all = ["kind", "files"])]
    chat: Option<i64>,
    /// Files of an app or a part of the system, by a name that `show <backup>` gives, such as
    /// `AppDomain-org.example` or `AppDomain-org.example/Documents/list.txt`.
    #[arg(long, conflicts_with = "kind", value_name = "PLACE")]
    files: Option<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PersonalData {
    Contacts,
    Calendar,
    Calls,
    Messages,
    Memos,
    Notes,
}

impl From<PersonalData> for PersonalKind {
    fn from(data: PersonalData) -> Self {
        match data {
            PersonalData::Contacts => Self::Contacts,
            PersonalData::Calendar => Self::Events,
            PersonalData::Calls => Self::Calls,
            PersonalData::Messages => Self::Messages,
            PersonalData::Memos => Self::Memos,
            PersonalData::Notes => Self::Notes,
        }
    }
}

impl BackupPart {
    fn wanted(&self) -> Option<Wanted> {
        if let Some(kind) = self.kind {
            return Some(Wanted::Personal { kind: kind.into() });
        }
        if let Some(chat) = self.chat {
            return Some(Wanted::Chat { chat });
        }
        let files = self.files.as_ref()?;
        let (domain, path) = files.split_once('/').unwrap_or((files, ""));
        Some(Wanted::Files {
            domain: domain.into(),
            path: path.trim_end_matches('/').into(),
        })
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(clap::Args)]
struct Owner {
    /// Name, identifier or its last characters of the device that was backed up. Needed only
    /// if two have a backup of the same time.
    #[arg(long)]
    device: Option<String>,
}

#[derive(Subcommand)]
enum ReplicaCommand {
    /// Prepare a folder as the second copy of an archive.
    Create {
        archive: PathBuf,
        folder: PathBuf,
        /// Accept a folder that is not empty or on the same drive as the archive.
        #[arg(long)]
        confirm: bool,
    },
    /// Show what an update would do. Changes nothing without `--apply`.
    Sync {
        archive: PathBuf,
        folder: PathBuf,
        /// Trust sizes and times, which cannot notice changed contents.
        #[arg(long)]
        quick: bool,
        /// Update the copy. Replaced files are kept in its displaced folder.
        #[arg(long)]
        apply: bool,
        /// Also move files aside that only the copy has.
        #[arg(long, requires = "apply")]
        move_extra: bool,
    },
    /// List files that updates moved aside.
    Displaced { folder: PathBuf },
    /// Put such a file back. What is in its place now is moved aside itself.
    Restore {
        folder: PathBuf,
        run: String,
        path: String,
    },
}

/// A location is a path on this computer, `phone:/DCIM` for the photos of a device or
/// `org.example.app:/` for the documents of an app.
#[derive(Subcommand)]
enum FilesCommand {
    /// List apps on a device that share their documents.
    Apps {
        #[command(flatten)]
        device: Chosen,
    },
    /// List a folder.
    List {
        location: String,
        #[command(flatten)]
        device: Chosen,
    },
    /// Look for names that contain a text, in a folder and everything below it.
    Find {
        location: String,
        text: String,
        #[command(flatten)]
        device: Chosen,
    },
    /// Copy files and folders. A taken name gets a number, and nothing is replaced.
    Copy {
        #[arg(required = true)]
        from: Vec<String>,
        /// The folder that receives them.
        to: String,
        #[command(flatten)]
        device: Chosen,
    },
    /// Make a folder.
    Folder {
        location: String,
        #[command(flatten)]
        device: Chosen,
    },
    Rename {
        location: String,
        name: String,
        #[command(flatten)]
        device: Chosen,
    },
    /// Move files to the trash. An app on a device has none and needs `--forever`.
    Remove {
        #[arg(required = true)]
        locations: Vec<String>,
        #[arg(long)]
        forever: bool,
        #[command(flatten)]
        device: Chosen,
    },
    /// Show a device as a read-only folder of this computer. Needs the program ifuse.
    Mount {
        location: String,
        #[command(flatten)]
        device: Chosen,
    },
    Unmount {
        folder: PathBuf,
    },
}

#[derive(Clone, Copy)]
enum PrivateFor {
    On,
    Off,
    Minutes(u32),
}

impl std::str::FromStr for PrivateFor {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            _ => match text.parse() {
                Ok(minutes) if minutes > 0 => Ok(Self::Minutes(minutes)),
                _ => Err("use on, off or a number of minutes"),
            },
        }
    }
}

#[derive(clap::Args)]
struct Chosen {
    /// Name, identifier or its last characters. Needed only if several are connected.
    #[arg(long)]
    device: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let options = Options::parse();
    let notify = matches!(options.command, Command::Send { notify: true, .. });
    match run(options).await {
        Ok(code) => code,
        Err(error) => {
            if notify {
                let text = printable(&error.to_string());
                let _ = tell_once("Nothing was offered to the phone", &text).await;
            }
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
    if let Command::Replica(command) = &options.command {
        return replicate(command, json);
    }
    if let Command::Background { switch } = options.command {
        return background(switch, json);
    }
    if let Command::Update { folder, install } = &options.command {
        return update(folder, *install, json);
    }
    let socket = Paths::from_env()?.socket();
    let mut client = Client::connect(&socket).await?;
    match options.command {
        Command::Verify { .. }
        | Command::Replica(_)
        | Command::Update { .. }
        | Command::Background { .. } => {
            unreachable!("handled without the service")
        }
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
            replace_conflicts,
            yes: _,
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
                } else if replace_conflicts {
                    OnConflict::Replace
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
        Command::Clips { search, limit } => {
            let request = Request::Clips {
                search: Hidden(search.unwrap_or_default()),
                offset: 0,
                limit,
            };
            let Reply::Clips(clips) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&clips)?;
            } else if clips.is_empty() {
                println!("No entries.");
            } else {
                for clip in &clips {
                    println!("{}  {}", clip.id, clip_text(clip));
                }
            }
        }
        Command::Export {
            folder,
            kind,
            find,
            template,
            side,
            apply,
        } => {
            let what = match kind {
                ExportAs::Originals => ExportWhat::Originals {
                    template,
                    utc: false,
                },
                ExportAs::Jpeg => ExportWhat::Jpeg { longest_side: side },
                ExportAs::Mp4 => ExportWhat::Mp4 {
                    quality: Quality::Balanced,
                    longest_side: side,
                },
                ExportAs::NoLocation => ExportWhat::WithoutLocation,
                ExportAs::NoDetails => ExportWhat::WithoutMetadata,
            };
            let output = std::path::absolute(folder)?;
            let output = output
                .to_str()
                .context("the folder's name is not valid text")?;
            let filter = Filter {
                text: find.unwrap_or_default(),
                ..Filter::default()
            };
            client
                .call(Request::Export {
                    from: ExportFrom::Saved { filter },
                    output: output.into(),
                    what,
                })
                .await?;
            let mut state = settled_export(&mut client).await?;
            if let Some(plan) = state.plan
                && apply
            {
                client
                    .call(Request::ApplyExport { plan: plan.number })
                    .await?;
                state = settled_export(&mut client).await?;
            }
            let mut items = Vec::new();
            loop {
                let request = Request::ExportItems {
                    offset: items.len(),
                    limit: 500,
                };
                let Reply::ExportItems { items: next, more } = client.call(request).await? else {
                    anyhow::bail!(UNEXPECTED);
                };
                items.extend(next);
                if !more {
                    break;
                }
            }
            if json {
                print_json(&serde_json::json!({ "state": state, "items": items }))?;
            } else {
                print!("{}", export_text(&state, &items));
            }
            let is_whole = state.problem.is_none()
                && items
                    .iter()
                    .all(|i| !matches!(i.outcome, Exported::Failed | Exported::NotReached));
            if !is_whole {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Files(command) => return files(&mut client, command, json).await,
        Command::Usage => {
            let Reply::Usage(report) = client.call(Request::Usage).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&report)?;
            } else {
                print!(
                    "{}",
                    usage_text(&report, &snapshot(&mut client).await?.drives)
                );
            }
        }
        Command::Lock { switch, minutes } => {
            match switch {
                Some(Switch::On) => {
                    let new = tokio::task::spawn_blocking(|| ask_password(true)).await??;
                    let request = Request::SetAppLock {
                        present: None,
                        new: Some(Hidden(new)),
                        minutes,
                    };
                    client.call(request).await?;
                }
                Some(Switch::Off) => {
                    client.call(Request::RemoveAppLock).await?;
                }
                None => {}
            }
            let Reply::AppLock(minutes) = client.call(Request::AppLock).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            match minutes {
                _ if json => print_json(&serde_json::json!({ "minutes": minutes }))?,
                None => println!("off"),
                Some(0) => println!("on, at the start of the window"),
                Some(minutes) => println!("on, after {minutes} min without input"),
            }
        }
        Command::Integrations { change } => integrations(change, &mut client, json).await?,
        Command::Inspect(command) => inspect(command, &mut client, json).await?,
        Command::Rules(command) => return rules(command, &mut client, &socket, json).await,
        Command::Backup(command) => return back_up(command, &mut client, &socket, json).await,
        Command::Mirror { change } => mirror(change, &mut client, json).await?,
        Command::Handoff { change } => handoff(change, &mut client, json).await?,
        Command::Phones { change } => phones(change, &mut client, json).await?,
        Command::Settings { change } => settings(change, &mut client, json).await?,
        Command::Send {
            phone,
            notify,
            paths,
        } => {
            anyhow::ensure!(!paths.is_empty(), "only files on this computer can be sent");
            let mut phones = snapshot(&mut client).await?.wireless.phones;
            if phone.is_none() {
                phones.retain(|phone| phone.rights.get_files);
            }
            if notify && phone.is_none() && phones.len() != 1 {
                anyhow::bail!(if phones.is_empty() {
                    "No phone may fetch files yet. Connect one in Send & receive."
                } else {
                    "Several phones may fetch files. Choose one in Send & receive."
                });
            }
            let phone = chosen_phone(&phones, phone.as_deref())?;
            let absolute = |path: &PathBuf| {
                let path = std::path::absolute(path)?;
                let path = path.to_str().context("a file's name is not valid text")?;
                Ok(path.to_owned())
            };
            let request = Request::SendFiles {
                phone: phone.id.clone(),
                paths: paths.iter().map(absolute).collect::<anyhow::Result<_>>()?,
            };
            client.call(request).await?;
            let text = format!("{} can fetch it now.", printable(&phone.name));
            if notify && tell_once("Ready for the phone", &text).await.is_err() {
                eprintln!("the notification could not be shown");
            }
            if !json {
                println!("Ready. {text}");
            }
        }
        Command::Copy { entry } => {
            client.call(Request::CopyClip { id: entry }).await?;
        }
        Command::Private { state } => {
            let (on, minutes) = match state {
                PrivateFor::Off => (false, None),
                PrivateFor::On => (true, None),
                PrivateFor::Minutes(minutes) => (true, Some(minutes)),
            };
            client.call(Request::SetPrivate { on, minutes }).await?;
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
        Command::Report { import } => {
            let mut items: Vec<ReportItem> = Vec::new();
            loop {
                let after = items.last().map_or(0, |item| item.id);
                let request = Request::ImportReport { job: import, after };
                match client.call(request).await? {
                    Reply::ImportReport(more) if more.is_empty() => break,
                    Reply::ImportReport(more) => items.extend(more),
                    _ => anyhow::bail!(UNEXPECTED),
                }
            }
            if json {
                print_json(&items)?;
            } else {
                for item in &items {
                    let state = serde_json::to_value(item.state)?;
                    let note = item.note.as_deref().unwrap_or_default();
                    println!(
                        "{:<16} {}  {}",
                        state.as_str().unwrap_or_default(),
                        printable(&item.path),
                        printable(note)
                    );
                }
            }
        }
        Command::Totals => {
            let Reply::ImportTotals(totals) = client.call(Request::ImportTotals).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&totals)?;
            } else {
                println!(
                    "{} imports, {} files written ({} bytes), {} failed",
                    totals.imports, totals.files, totals.bytes, totals.failed
                );
            }
        }
        Command::First { import } => {
            let request = Request::ImportFirst { job: import };
            control(&mut client, request, json, "This one goes first.").await?;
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
        Reply::Snapshot(snapshot) => Ok(*snapshot),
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

impl Owner {
    fn find(&self, made: &[Backup], id: &str) -> anyhow::Result<Backup> {
        let mut found = made.iter().filter(|b| {
            let is_wanted = |text: &String| b.udid.ends_with(text) || b.device == *text;
            b.id == id && self.device.as_ref().is_none_or(is_wanted)
        });
        let backup = found.next().context("there is no such backup")?;
        anyhow::ensure!(
            found.next().is_none(),
            "several devices have this backup: choose one with --device"
        );
        Ok(backup.clone())
    }
}

async fn back_up(
    command: BackupCommand,
    client: &mut Client,
    socket: &Path,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let state = snapshot(client).await?.backups;
    match command {
        BackupCommand::Folder { folder } => {
            let path = std::path::absolute(folder)?;
            let path = path.to_str().context("its name is not valid text")?.into();
            client.call(Request::ChooseBackupFolder { path }).await?;
            let folder = snapshot(client).await?.backups.folder;
            if json {
                print_json(&folder)?;
            } else if let Some(folder) = folder {
                println!("Backups go to {}", printable(&folder.path));
            }
        }
        BackupCommand::Create { device, confirm } => {
            let udid = device.find(client).await?;
            let request = Request::StartBackup {
                udid: udid.clone(),
                confirmed: confirm,
            };
            client.call(request).await?;
            let state = backup_ended(socket, &udid, json).await?;
            let made = state.made.iter().find(|b| b.udid == udid);
            if json {
                print_json(&made)?;
            } else if let Some(made) = made {
                println!("{}", backup_text(made));
            }
        }
        BackupCommand::List => {
            if json {
                print_json(&state.made)?;
            } else {
                if let Some(problem) = state.folder.and_then(|folder| folder.problem) {
                    eprintln!("{problem}");
                }
                for backup in &state.made {
                    println!("{}", backup_text(backup));
                }
            }
        }
        BackupCommand::Check { backup, of } => {
            let backup = of.find(&state.made, &backup)?;
            let (udid, id) = (backup.udid, backup.id);
            let request = Request::CheckBackup {
                udid: udid.clone(),
                id: id.clone(),
            };
            client.call(request).await?;
            let state = backup_done(socket, &udid, json).await?;
            let made = state.made.iter().find(|b| b.udid == udid && b.id == id);
            let checked = made.and_then(|b| b.checked);
            let checked = checked.with_context(|| {
                let end = state.ended.get(&udid);
                let problem = end.and_then(|end| end.problem.clone());
                problem.unwrap_or_else(|| "the check was stopped".into())
            })?;
            if json {
                print_json(&checked)?;
            } else if checked.damaged == 0 {
                println!("Every file is unchanged.");
            } else {
                println!("{} files are missing or damaged.", checked.damaged);
            }
            if checked.damaged > 0 {
                return Ok(ExitCode::from(2));
            }
        }
        BackupCommand::Compare { old, new, of } => {
            let old = of.find(&state.made, &old)?;
            let request = Request::CompareBackups {
                udid: old.udid,
                old: old.id,
                new,
            };
            let Reply::BackupDifference(found) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&found)?;
            } else {
                println!("{:>8} new, {}", found.added, size(found.added_bytes));
                println!(
                    "{:>8} changed, {}",
                    found.changed,
                    size(found.changed_bytes)
                );
                println!("{:>8} gone, {}", found.removed, size(found.removed_bytes));
                println!("{:>8} the same", found.same);
            }
        }
        BackupCommand::Remove { backup, of } => {
            let backup = of.find(&state.made, &backup)?;
            let udid = backup.udid.clone();
            let request = Request::RemoveBackup {
                udid: backup.udid,
                id: backup.id,
            };
            client.call(request).await?;
            backup_ended(socket, &udid, json).await?;
        }
        BackupCommand::Password { state, device } => {
            let udid = device.find(client).await?;
            let on = matches!(state, Switch::On);
            if on {
                eprintln!(
                    "Without this password nobody can read or restore these backups. It cannot be recovered."
                );
            }
            let password = tokio::task::spawn_blocking(move || ask_password(on)).await??;
            let request = Request::ProtectBackups {
                udid: udid.clone(),
                password: Hidden(password),
                on,
            };
            client.call(request).await?;
            eprintln!("Confirm it on the device.");
            backup_ended(socket, &udid, json).await?;
            if !json {
                println!(
                    "{}",
                    if on {
                        "New backups are encrypted."
                    } else {
                        "New backups are not encrypted."
                    }
                );
            }
        }
        BackupCommand::Show { backup, part, of } => {
            let backup = of.find(&state.made, &backup)?;
            let about = open_backup(client, &backup).await?;
            match part.wanted() {
                None if json => print_json(&about)?,
                None => print_contents(&about),
                Some(wanted) => {
                    let of = match wanted {
                        Wanted::Personal { kind } => ItemsOf::Personal { kind },
                        Wanted::Chat { chat } => ItemsOf::Chat { chat },
                        Wanted::Files { domain, path } => ItemsOf::Folder { domain, path },
                    };
                    show_items(client, &backup, &of, json).await?;
                }
            }
        }
        BackupCommand::Extract {
            backup,
            part,
            to,
            of,
        } => {
            let backup = of.find(&state.made, &backup)?;
            let wanted = part.wanted();
            let wanted = wanted.context("say what to extract: a kind, --chat or --files")?;
            let to = std::path::absolute(to)?;
            let folder = to.to_str().context("its name is not valid text")?.into();
            open_backup(client, &backup).await?;
            let request = Request::ExtractBackup {
                udid: backup.udid.clone(),
                id: backup.id,
                wanted,
                folder,
            };
            client.call(request).await?;
            let state = backup_done(socket, &backup.udid, json).await?;
            let end = state.ended.get(&backup.udid).context("it was stopped")?;
            if json {
                print_json(end)?;
            } else if let Some(folder) = &end.folder {
                println!("{}", printable(folder));
            }
            if let Some(problem) = &end.problem {
                anyhow::bail!("{}", printable(problem));
            }
        }
        BackupCommand::Restore { backup, to, of } => {
            use std::io::IsTerminal;
            anyhow::ensure!(
                std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                "a restore has to be confirmed by a person in a terminal"
            );
            let backup = of.find(&state.made, &backup)?;
            let target = Chosen { device: Some(to) }.find(client).await?;
            let password = if backup.encrypted {
                let asked = tokio::task::spawn_blocking(|| ask_password(false));
                Some(Hidden(asked.await??))
            } else {
                None
            };
            let request = Request::PlanRestore {
                target: target.clone(),
                udid: backup.udid,
                id: backup.id,
                password,
            };
            let Reply::RestorePlan(plan) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            for text in plan.problems.iter().chain(&plan.warnings) {
                eprintln!("- {}", printable(text));
            }
            let token = plan.token.context("the restore is not possible")?;
            eprintln!(
                "This replaces the settings, messages and app data on “{0}” ({2}, {3})\n\
                 by those of {1}. Whatever is newer on it can be lost.\n\
                 Turn off Find My on it first, and leave it connected until it has started again.\n\
                 It cannot be stopped once the device gets data. Type its name to go on: {0}",
                printable(&plan.device),
                date(plan.backup.started),
                printable(&plan.model),
                plan.masked_id
            );
            let name = tokio::task::spawn_blocking(|| {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).map(|_| line)
            });
            let name = name.await??.trim().to_owned();
            client.call(Request::RestoreBackup { token, name }).await?;
            backup_ended(socket, &target, json).await?;
            println!("The backup was sent. The device starts again and finishes by itself.");
        }
        BackupCommand::Close => {
            client.call(Request::CloseBackup).await?;
        }
        BackupCommand::Stop => {
            client.call(Request::StopBackup).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn open_backup(client: &mut Client, backup: &Backup) -> anyhow::Result<BackupContents> {
    let request = |password| Request::OpenBackup {
        udid: backup.udid.clone(),
        id: backup.id.clone(),
        password,
    };
    let reply = match client.call(request(None)).await {
        Err(ClientError::Refused(failure)) if failure.code == ErrorCode::NeedsPassword => {
            let password = tokio::task::spawn_blocking(|| ask_password(false)).await??;
            client.call(request(Some(Hidden(password)))).await?
        }
        reply => reply?,
    };
    let Reply::BackupContents(about) = reply else {
        anyhow::bail!(UNEXPECTED);
    };
    Ok(about)
}

fn print_contents(about: &BackupContents) {
    for kind in &about.kinds {
        let name = match kind {
            PersonalKind::Contacts => "contacts",
            PersonalKind::Events => "calendar",
            PersonalKind::Calls => "calls",
            PersonalKind::Messages => "messages",
            PersonalKind::Memos => "memos",
            PersonalKind::Notes => "notes",
        };
        println!("{name}");
    }
    println!("{} apps", about.apps.len());
    for domain in &about.domains {
        let size = size(domain.bytes);
        println!(
            "{size:>10}  {:>7} files  {}",
            domain.files,
            printable(&domain.name)
        );
    }
}

async fn show_items(
    client: &mut Client,
    backup: &Backup,
    of: &ItemsOf,
    json: bool,
) -> anyhow::Result<()> {
    let mut offset = 0;
    loop {
        let request = Request::BackupItems {
            udid: backup.udid.clone(),
            id: backup.id.clone(),
            of: of.clone(),
            offset,
            limit: 500,
        };
        let Reply::BackupItems(page) = client.call(request).await? else {
            anyhow::bail!(UNEXPECTED);
        };
        let lines = item_lines(&page.items);
        offset += lines.len();
        if json {
            // One page in each line, because there can be very many.
            println!("{}", serde_json::to_string(&page.items)?);
        } else {
            lines.iter().for_each(|line| println!("{line}"));
        }
        if !page.more || lines.is_empty() {
            return Ok(());
        }
    }
}

fn item_lines(items: &BackupItems) -> Vec<String> {
    let values = |values: &[personal::Labelled]| -> String {
        values.iter().map(|v| format!("  {}", v.value)).collect()
    };
    let lines: Vec<String> = match items {
        BackupItems::Contacts(all) => all
            .iter()
            .map(|c| format!("{}{}{}", c.name(), values(&c.phones), values(&c.emails)))
            .collect(),
        BackupItems::Events(all) => all
            .iter()
            .map(|e| format!("{}  {}  {}", date(e.start), e.title, e.place))
            .collect(),
        BackupItems::Calls(all) => all
            .iter()
            .map(|c| {
                let way = match (c.outgoing, c.answered) {
                    (true, _) => "to",
                    (false, true) => "from",
                    (false, false) => "missed from",
                };
                format!(
                    "{}  {way} {} {}  {} s",
                    date(c.at),
                    c.number,
                    c.name,
                    c.seconds
                )
            })
            .collect(),
        BackupItems::Chats(all) => all
            .iter()
            .map(|c| {
                let who = c.members.join(", ");
                format!(
                    "{:>6}  {}  {} messages  {} {who}",
                    c.id,
                    date(c.last),
                    c.messages,
                    c.name
                )
            })
            .collect(),
        BackupItems::Messages(all) => all
            .iter()
            .map(|m| {
                let from = if m.own { "me" } else { &m.from };
                let files: String = m
                    .attachments
                    .iter()
                    .map(|a| format!(" [{}]", a.name))
                    .collect();
                format!("{}  {from}: {}{files}", date(m.at), m.text)
            })
            .collect(),
        BackupItems::Memos(all) => all
            .iter()
            .map(|m| format!("{}  {} s  {}", date(m.at), m.seconds, m.title))
            .collect(),
        BackupItems::Notes(all) => all
            .iter()
            .map(|n| {
                let locked = if n.locked { "  (locked)" } else { "" };
                format!("{}  {}/{}{locked}", date(n.changed), n.folder, n.title)
            })
            .collect(),
        BackupItems::Files(all) => all
            .iter()
            .map(|f| match f.kind {
                Kind::Folder => format!("{:>10}  {}/", "", f.name),
                _ => format!("{:>10}  {}", size(f.size), f.name),
            })
            .collect(),
    };
    lines
        .iter()
        .map(|line| printable(line).to_string())
        .collect()
}

/// Waits for the end of the task, which has to have worked.
async fn backup_ended(socket: &Path, udid: &str, json: bool) -> anyhow::Result<BackupsState> {
    let state = backup_done(socket, udid, json).await?;
    let end = state.ended.get(udid).context("it was stopped")?;
    if let Some(problem) = &end.problem {
        anyhow::bail!("{}", printable(problem));
    }
    Ok(state)
}

fn update(folder: &Path, install: bool, json: bool) -> anyhow::Result<ExitCode> {
    let found = update::look(folder, update::KEY)?;
    let mut old = None;
    if install {
        // Nothing follows the name of a program that is no AppImage.
        let (image, part) = lasting_program("orchardd", " --service")?;
        anyhow::ensure!(!part.is_empty(), update::UpdateError::NoFile);
        old = Some(update::install(folder, &found, &image)?);
    }
    if json {
        print_json(&serde_json::json!({ "version": found.version, "previous": old }))?;
    } else if let Some(old) = old {
        println!(
            "Version {} is installed. The old one is {}.",
            found.version,
            old.display()
        );
    } else {
        println!("Version {} can be installed: add --install.", found.version);
    }
    Ok(ExitCode::SUCCESS)
}

fn background(switch: Option<Switch>, json: bool) -> anyhow::Result<ExitCode> {
    let folder = Paths::from_env()?.units;
    match switch {
        Some(Switch::On) => {
            let (program, part) = lasting_program("orchardd", " --service")?;
            anyhow::ensure!(program.is_file(), "{} is missing", program.display());
            units::turn_on(&folder, (&program, part), &units::systemctl)?;
        }
        Some(Switch::Off) => units::turn_off(&folder, &units::systemctl)?,
        None => {}
    }
    let on = units::are_on(&folder, &units::systemctl)?;
    if json {
        print_json(&serde_json::json!({ "background": on }))?;
    } else {
        println!("{}", if on { "on" } else { "off" });
    }
    Ok(ExitCode::SUCCESS)
}

async fn mirror(
    change: Option<MirrorCommand>,
    client: &mut Client,
    json: bool,
) -> anyhow::Result<()> {
    let state = snapshot(client).await?.mirror;
    let request = match change {
        None if json => return print_json(&state),
        None => {
            println!(
                "{}",
                match &state.stage {
                    MirrorStage::Off => "Off. Phones do not see this computer.".into(),
                    MirrorStage::Starting => "Starting.".into(),
                    MirrorStage::Waiting =>
                        format!("Phones see “{}”.", printable(&state.settings.name)),
                    MirrorStage::Code { pin } => format!("Type this code on the phone: {pin}"),
                    MirrorStage::Showing { phone } =>
                        format!("{} shows its screen.", printable(phone)),
                    MirrorStage::Problem { reason, detail } => format!(
                        "Off: {reason:?} {}. The window tells what to do.",
                        printable(detail.as_deref().unwrap_or_default())
                    ),
                }
            );
            return Ok(());
        }
        Some(MirrorCommand::On) => Request::SwitchMirror { on: true },
        Some(MirrorCommand::Off) => Request::SwitchMirror { on: false },
        Some(MirrorCommand::Volume { percent }) => Request::MirrorSound {
            sound: MirrorSound {
                volume: percent,
                ..state.sound
            },
        },
        Some(MirrorCommand::Mute { switch }) => Request::MirrorSound {
            sound: MirrorSound {
                muted: matches!(switch, Switch::On),
                ..state.sound
            },
        },
        Some(MirrorCommand::Forget) => Request::ForgetMirrored,
    };
    client.call(request).await?;
    Ok(())
}

async fn phones(
    change: Option<PhonesCommand>,
    client: &mut Client,
    json: bool,
) -> anyhow::Result<()> {
    let wireless = snapshot(client).await?.wireless;
    let known = |phone: &str| chosen_phone(&wireless.phones, Some(phone)).cloned();
    match change {
        None if json => print_json(&wireless),
        None => {
            print!("{}", phones_text(&wireless));
            Ok(())
        }
        Some(PhonesCommand::Pair { may, replaces, yes }) => {
            let replaces = replaces.map(|phone| known(&phone)).transpose()?;
            pair(may, replaces, yes, client, json).await
        }
        Some(PhonesCommand::Change {
            phone,
            name,
            allow,
            deny,
        }) => {
            let phone = known(&phone)?;
            anyhow::ensure!(
                !allow.iter().any(|right| deny.contains(right)),
                "a right cannot be allowed and denied at once"
            );
            let mut rights = phone.rights;
            for (list, on) in [(allow, true), (deny, false)] {
                for right in list {
                    right.set(&mut rights, on);
                }
            }
            let request = Request::ChangePhone {
                id: phone.id,
                name: name.unwrap_or(phone.name),
                rights,
            };
            control(client, request, json, "Changed.").await
        }
        Some(PhonesCommand::Remove { phone }) => {
            let id = known(&phone)?.id;
            let request = Request::RemovePhone { id };
            control(client, request, json, "It has no access any more.").await
        }
    }
}

async fn pair(
    may: Option<Vec<Right>>,
    replaces: Option<Phone>,
    yes: bool,
    client: &mut Client,
    json: bool,
) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        yes || std::io::stdin().is_terminal(),
        "somebody has to answer in a terminal, or use --yes"
    );
    let mut rights = replaces.as_ref().map_or(
        Rights {
            send_clipboard: true,
            get_clipboard: true,
            send_files: true,
            get_files: true,
            without_asking: false,
            notes: true,
        },
        |phone| phone.rights,
    );
    if let Some(may) = &may {
        for right in <Right as clap::ValueEnum>::value_variants() {
            right.set(&mut rights, may.contains(right));
        }
    }
    let Reply::PairingCode { code, until } = client.call(Request::PairingCode).await? else {
        anyhow::bail!(UNEXPECTED);
    };
    let WirelessState::On { address, .. } = snapshot(client).await?.wireless.state else {
        anyhow::bail!("the connection for phones is not ready, see: orchard phones");
    };
    eprintln!(
        "Address: {address}\nCode:    {code}\n\
         The code works once, for five minutes. Type it on the phone in the shortcut that connects it.\n\
         How to make that shortcut: Send & receive, “Connect a phone…”, or docs/shortcuts.md."
    );
    let asking = loop {
        if let Some(asking) = snapshot(client).await?.wireless.request {
            break asking;
        }
        anyhow::ensure!(
            chrono::Utc::now().timestamp_millis() < until,
            "no phone used the code in time"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let name = printable(&asking.name);
    let accept = yes || {
        eprint!(
            "“{name}” at {} wants to connect. Allow it? [y/N] ",
            asking.from
        );
        let answer = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        });
        matches!(answer.await??.trim(), "y" | "Y" | "yes")
    };
    let request = Request::AnswerPhone {
        request: asking.request,
        rights: accept.then_some(rights),
        replaces: replaces.map(|phone| phone.id).filter(|_| accept),
    };
    client.call(request).await?;
    anyhow::ensure!(accept, "it was refused");
    if json {
        print_json(&serde_json::json!({ "paired": asking.name }))
    } else {
        println!("“{name}” may connect now.");
        Ok(())
    }
}

async fn settings(
    change: Option<SettingsCommand>,
    client: &mut Client,
    json: bool,
) -> anyhow::Result<()> {
    let Reply::Settings(settings) = client.call(Request::Settings).await? else {
        anyhow::bail!(UNEXPECTED);
    };
    match change {
        None if json => print_json(&settings),
        None => {
            for (name, value) in setting_lines(&serde_json::to_value(&settings)?) {
                println!("{name} = {}", printable(&value.to_string()));
            }
            Ok(())
        }
        Some(SettingsCommand::Set { name, value }) => {
            let settings = with_setting(&settings, &name, &value)?;
            let request = Request::SaveSettings { settings };
            control(client, request, json, "Saved.").await
        }
    }
}

/// Every setting with its name, such as `backups.keep`. The way to a phone stays in one piece,
/// because its parts only make sense together.
fn setting_lines(value: &serde_json::Value) -> Vec<(String, &serde_json::Value)> {
    let mut found = Vec::new();
    for (name, value) in value.as_object().into_iter().flatten() {
        if value.is_object() && value.get("kind").is_none() {
            let inner = setting_lines(value).into_iter();
            found.extend(inner.map(|(rest, value)| (format!("{name}.{rest}"), value)));
        } else {
            found.push((name.clone(), value));
        }
    }
    found
}

fn with_setting(settings: &Settings, name: &str, text: &str) -> anyhow::Result<Settings> {
    let before = serde_json::to_value(settings)?;
    anyhow::ensure!(
        setting_lines(&before)
            .iter()
            .any(|(known, _)| known == name),
        "there is no such setting, see: orchard settings"
    );
    let place = format!("/{}", name.replace('.', "/"));
    // A folder can be called `5`, and a number is no text.
    let as_json = serde_json::from_str(text).ok();
    for value in as_json.into_iter().chain([text.into()]) {
        let mut after = before.clone();
        if let Some(found) = after.pointer_mut(&place) {
            *found = value;
        }
        if let Ok(settings) = serde_json::from_value(after) {
            return Ok(settings);
        }
    }
    anyhow::bail!("this value does not fit {name}")
}

async fn handoff(
    change: Option<HandoffCommand>,
    client: &mut Client,
    json: bool,
) -> anyhow::Result<()> {
    let state = snapshot(client).await?;
    let phones = &state.wireless.phones;
    let chosen = |phone: Option<String>| {
        chosen_phone(phones, phone.as_deref()).map(|phone| phone.id.clone())
    };
    let request = match change {
        None if json => return print_json(&state.handoff),
        None => {
            print!("{}", handoff_text(&state));
            return Ok(());
        }
        Some(HandoffCommand::Note {
            text,
            task,
            link,
            phone,
        }) => Request::SendNote {
            phone: chosen(phone)?,
            kind: match (task, link) {
                (true, _) => NoteKind::Task,
                (_, true) => NoteKind::Link,
                _ => NoteKind::Text,
            },
            text,
        },
        Some(HandoffCommand::Show { id }) => {
            let Reply::NoteText { text, link } = client.call(Request::NoteText { id }).await?
            else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                return print_json(&serde_json::json!({ "text": text, "link": link }));
            }
            let kept = |c: &char| !steers(*c) && (!c.is_control() || matches!(c, '\n' | '\t'));
            println!("{}", text.chars().filter(kept).collect::<String>());
            return Ok(());
        }
        Some(HandoffCommand::Done { id }) => Request::FinishNote { id },
        Some(HandoffCommand::Remove { id }) => Request::RemoveNote { id },
        Some(HandoffCommand::Allow {
            minutes,
            summary,
            phone,
        }) => Request::AllowControl {
            id: chosen(phone)?,
            grant: if summary {
                Grant::Summary
            } else {
                Grant::Actions
            },
            minutes: Some(minutes),
        },
        Some(HandoffCommand::Stop { phone }) => {
            let id = chosen(phone)?;
            let first = Request::AllowControl {
                id: id.clone(),
                grant: Grant::Actions,
                minutes: None,
            };
            client.call(first).await?;
            Request::AllowControl {
                id,
                grant: Grant::Summary,
                minutes: None,
            }
        }
        Some(HandoffCommand::StayUnlocked) => Request::StayUnlocked,
    };
    client.call(request).await?;
    Ok(())
}

fn handoff_text(state: &Snapshot) -> String {
    let name = |id: &str| {
        let phone = state.wireless.phones.iter().find(|p| p.id == id);
        phone.map_or("a removed phone".into(), |p| printable(&p.name))
    };
    let mut lines = Vec::new();
    for phone in &state.wireless.phones {
        let may = [
            (phone.control, "control this computer"),
            (phone.summary, "see how busy it is"),
        ];
        for (until, what) in may {
            if let Some(until) = until {
                let minutes = (until - chrono::Utc::now().timestamp_millis()).max(0) / 60_000;
                lines.push(format!(
                    "{} may {what} for {minutes} more minutes",
                    printable(&phone.name)
                ));
            }
        }
    }
    for note in &state.handoff.notes {
        let way = if note.incoming { "from" } else { "to" };
        let done = if note.done.is_some() { ", done" } else { "" };
        let kind = format!("{:?}", note.kind).to_lowercase();
        let text: String = note.text.chars().filter(|c| !steers(*c)).collect();
        let text = text.replace(char::is_control, " ");
        lines.push(format!(
            "{}  {kind} {way} {}{done}: {text}",
            note.id,
            name(&note.phone)
        ));
    }
    for done in &state.handoff.actions {
        let problem = done.problem.as_deref().map(|p| format!(": {p}"));
        lines.push(format!(
            "{} did “{}”{}",
            name(&done.phone),
            done.action,
            problem.unwrap_or_default()
        ));
    }
    if lines.is_empty() {
        lines.push("Nothing was exchanged, and no phone may control this computer.".into());
    }
    lines.join("\n") + "\n"
}

async fn integrations(
    change: Option<IntegrationsCommand>,
    client: &mut Client,
    json: bool,
) -> anyhow::Result<()> {
    let state = match client.call(Request::Integrations).await? {
        Reply::Integrations(state) => *state,
        _ => anyhow::bail!(UNEXPECTED),
    };
    let request = match change {
        None if json => return print_json(&state),
        None => {
            show_integrations(&state);
            return Ok(());
        }
        Some(IntegrationsCommand::Api { switch, port }) => Request::SetApi {
            settings: ApiSettings {
                on: matches!(switch, Switch::On),
                port: port.unwrap_or(state.api.port),
            },
        },
        Some(IntegrationsCommand::AddToken { name, act }) => {
            Request::AddToken { name, can_act: act }
        }
        Some(IntegrationsCommand::RemoveToken { id }) => Request::RemoveToken { id },
        Some(IntegrationsCommand::AddHook { url, events }) => Request::AddHook { url, events },
        Some(IntegrationsCommand::RemoveHook { id }) => Request::RemoveHook { id },
        Some(IntegrationsCommand::AddAddon { folder }) => Request::AddAddon {
            path: std::path::absolute(folder)?
                .to_str()
                .context("its name is not valid text")?
                .into(),
        },
        Some(IntegrationsCommand::Allow { id, digest }) => {
            let addon = state.addons.into_iter().find(|a| a.id == id);
            let addon = addon.context("there is no such add-on")?;
            let manifest = addon.manifest.context("it cannot be used")?;
            let Some(digest) = digest else {
                println!("{} asks for:", printable(&manifest.name));
                println!("  {}", names_of(&manifest.permissions));
                println!("It runs on: {}", names_of(&manifest.events));
                anyhow::bail!(
                    "nothing was allowed yet: add --digest {} to allow this",
                    addon.digest
                );
            };
            Request::AllowAddon {
                id,
                digest: Some(digest),
            }
        }
        Some(IntegrationsCommand::Block { id }) => Request::AllowAddon { id, digest: None },
        Some(IntegrationsCommand::RemoveAddon { id }) => Request::RemoveAddon { id },
        Some(IntegrationsCommand::Test { target }) => Request::TestIntegration { target },
    };
    match client.call(request).await? {
        Reply::Secret(secret) if json => {
            print_json(&serde_json::json!({ "secret": secret.0 }))?;
        }
        Reply::Secret(secret) => {
            println!("{}", secret.0);
            eprintln!("Keep it now. It cannot be shown again.");
        }
        _ => {}
    }
    Ok(())
}

/// As they are written in a manifest.
fn names_of(list: &[impl serde::Serialize]) -> String {
    let names = list.iter().filter_map(|one| {
        let name = serde_json::to_value(one).ok()?;
        name.as_str().map(str::to_owned)
    });
    let names: Vec<_> = names.collect();
    match names.is_empty() {
        true => "nothing more".into(),
        false => names.join(", "),
    }
}

fn show_integrations(state: &Integrations) {
    match (&state.api_problem, state.api.on) {
        (Some(problem), true) => println!("api: {problem}"),
        (None, true) => println!("api: http://127.0.0.1:{}/v1/", state.api.port),
        (_, false) => println!("api: off"),
    }
    for token in &state.tokens {
        let may = if token.can_act { "act" } else { "read" };
        println!("token {}  {}  {may}", token.id, printable(&token.name));
    }
    for hook in &state.hooks {
        let events = names_of(&hook.events);
        println!("hook:{}  {}  {events}", hook.id, printable(&hook.url));
    }
    for addon in &state.addons {
        let about = match (&addon.problem, addon.allowed) {
            (Some(problem), _) => printable(problem),
            (None, true) => "allowed".into(),
            (None, false) => "not allowed yet".into(),
        };
        println!("addon:{}  {about}", printable(&addon.id));
    }
    for delivery in &state.deliveries {
        println!(
            "{}  {}  {}  {}",
            date(delivery.event.at),
            printable(&delivery.target),
            names_of(&[delivery.state]),
            printable(delivery.answer.as_deref().unwrap_or("-")),
        );
    }
}

async fn inspect(command: InspectCommand, client: &mut Client, json: bool) -> anyhow::Result<()> {
    let (udid, what, save) = match command {
        InspectCommand::Apps { device, all } => {
            let udid = device.find(client).await?;
            let request = Request::InstalledApps { udid };
            let Reply::InstalledApps(mut apps) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            apps.retain(|app| all || !app.is_system);
            if json {
                return print_json(&apps);
            }
            for app in &apps {
                let version = app.version.as_deref().unwrap_or("-");
                println!(
                    "{}  {}  {}",
                    printable(&app.name),
                    printable(version),
                    printable(&app.id)
                );
            }
            return Ok(());
        }
        InspectCommand::Crashes {
            paths,
            save,
            device,
        } => {
            let udid = device.find(client).await?;
            if save.to.is_none() {
                let request = Request::CrashReports { udid };
                let Reply::CrashReports(reports) = client.call(request).await? else {
                    anyhow::bail!(UNEXPECTED);
                };
                if json {
                    return print_json(&reports);
                }
                for report in &reports {
                    println!("{}  {}", date(report.at), printable(&report.path));
                }
                return Ok(());
            }
            (udid, Inspected::Crashes { paths }, save)
        }
        InspectCommand::Log {
            seconds,
            yes,
            save,
            device,
        } => {
            anyhow::ensure!(
                yes,
                "the log can show names, addresses and what apps are used for: add --yes to read it"
            );
            let udid = device.find(client).await?;
            let request = Request::ReadLog {
                udid: udid.clone(),
                seconds,
                confirmed: yes,
            };
            let Reply::Log(page) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if page.is_cut {
                eprintln!("orchard: there was too much, so the reading ended early");
            }
            if save.to.is_none() {
                client.call(Request::ForgetLog { id: page.id }).await?;
                if page.lines.len() < page.total {
                    eprintln!(
                        "orchard: the last {} of {} lines, --to saves all",
                        page.lines.len(),
                        page.total
                    );
                }
                if json {
                    return print_json(&page);
                }
                page.lines
                    .iter()
                    .for_each(|line| println!("{}", printable(line)));
                return Ok(());
            }
            (udid, Inspected::Log { id: page.id }, save)
        }
        InspectCommand::Screenshot { save, device } => {
            (device.find(client).await?, Inspected::Screenshot, save)
        }
        InspectCommand::Summary { save, device } => {
            (device.find(client).await?, Inspected::Summary, save)
        }
    };
    let to = std::path::absolute(save.to.context("say where to save it with --to")?)?;
    let log = match what {
        Inspected::Log { id } => Some(id),
        _ => None,
    };
    let request = Request::SaveInspected {
        udid,
        what,
        folder: to.to_str().context("its name is not valid text")?.into(),
        plain: save.plain,
    };
    let saved = client.call(request).await;
    if let Some(id) = log {
        client.call(Request::ForgetLog { id }).await?;
    }
    let Reply::Saved { path, left_out } = saved? else {
        anyhow::bail!(UNEXPECTED);
    };
    if json {
        return print_json(&serde_json::json!({ "path": path, "left_out": left_out }));
    }
    println!("{}", printable(&path));
    for LeftOut { path, reason } in &left_out {
        eprintln!("orchard: left out {}: {reason}", printable(path));
    }
    Ok(())
}

async fn rules(
    command: RulesCommand,
    client: &mut Client,
    socket: &Path,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let state = snapshot(client).await?.rules;
    let find = |wanted: &str| {
        let mut fitting = state
            .rules
            .iter()
            .filter(|r| r.id == wanted || r.name.eq_ignore_ascii_case(wanted));
        match (fitting.next(), fitting.next()) {
            (Some(rule), None) => Ok(rule.clone()),
            (None, _) => anyhow::bail!("no such rule, see: orchard rules list"),
            _ => anyhow::bail!("several rules have this name, use the identifier"),
        }
    };
    match command {
        RulesCommand::List if json => print_json(&state)?,
        RulesCommand::List => {
            for rule in &state.rules {
                let on = if rule.on { "on " } else { "off" };
                println!("{on}  {}", printable(&rule.name));
            }
            for run in &state.runs {
                println!("{}  {}", date(run.began), run_text(run));
            }
        }
        RulesCommand::Run { rule, device } => {
            let rule = find(&rule)?;
            let before = state.runs.first().map_or(0, |run| run.id);
            let request = Request::RunRule {
                id: rule.id.clone(),
                device,
            };
            client.call(request).await?;
            let mut updates = Client::connect(socket).await?.subscribe().await?;
            let run = loop {
                let runs = updates.next().await?.rules.runs;
                let ours = |run: &Run| run.rule == rule.id && run.id > before;
                let ended = runs.into_iter().find(ours);
                if let Some(run) = ended.filter(|run| run.state != RunState::Running) {
                    break run;
                }
            };
            if json {
                print_json(&run)?;
            } else {
                println!("{}", run_text(&run));
            }
            if run.state != RunState::Done {
                return Ok(ExitCode::from(2));
            }
        }
        RulesCommand::Stop { rule } => {
            let id = find(&rule)?.id;
            client.call(Request::StopRule { id }).await?;
        }
        RulesCommand::Preview { rule, device } => {
            let rule = find(&rule)?;
            let request = Request::PreviewRule { rule, device };
            let Reply::RulePreview(lines) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&lines)?;
            } else {
                lines
                    .iter()
                    .for_each(|line| println!("{}", printable(line)));
            }
        }
        RulesCommand::Save => {
            let text = tokio::task::spawn_blocking(|| std::io::read_to_string(std::io::stdin()));
            let rule = serde_json::from_str(&text.await??).context("this is no rule")?;
            client.call(Request::SaveRule { rule }).await?;
        }
        RulesCommand::Remove { rule } => {
            let id = find(&rule)?.id;
            client.call(Request::RemoveRule { id }).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_text(run: &Run) -> String {
    let state = match run.state {
        RunState::Running => "running",
        RunState::Done => "done",
        RunState::NotNow => "not begun",
        RunState::Failed => "did not finish",
        RunState::NeedsPerson => "waits for you",
        RunState::Stopped => "stopped",
    };
    let more = run.steps.iter().chain(&run.problem);
    let more: Vec<_> = more.map(|text| printable(text)).collect();
    format!("{}: {state}. {}", printable(&run.name), more.join(" "))
}

/// Waits until nothing is being done with the backups of the device.
async fn backup_done(socket: &Path, udid: &str, json: bool) -> anyhow::Result<BackupsState> {
    let mut updates = Client::connect(socket).await?.subscribe().await?;
    let mut last = String::new();
    loop {
        let state = updates.next().await?.backups;
        let Some(task) = state.task.as_ref().filter(|task| task.udid == udid) else {
            return Ok(state);
        };
        let text = match (task.step, task.percent) {
            (BackupStep::Preparing, _) => "preparing".into(),
            (BackupStep::Waiting, _) => {
                "waiting for the device, which may ask for its passcode".into()
            }
            (BackupStep::Receiving, Some(percent)) => format!("{percent} %, {}", size(task.bytes)),
            (BackupStep::Receiving, None) => size(task.bytes),
            (BackupStep::Checking, _) => format!("checking, {}", size(task.bytes)),
            (BackupStep::Sending, _) => {
                format!(
                    "restoring, leave the device connected, {}",
                    size(task.bytes)
                )
            }
        };
        if !json && text != last {
            eprintln!("{text}");
            last = text;
        }
    }
}

fn backup_text(backup: &Backup) -> String {
    let mut text = format!(
        "{}  {}, iOS {}, {}",
        backup.id,
        printable(&backup.device),
        printable(&backup.os_version),
        size(backup.bytes)
    );
    if backup.encrypted {
        text += ", encrypted";
    }
    match backup.checked {
        Some(checked) if checked.damaged > 0 => {
            text += &format!(", {} files damaged", checked.damaged);
        }
        Some(checked) => text += &format!(", checked {}", date(checked.at)),
        None => {}
    }
    text
}

/// Typed text is not shown. Anything but a terminal has to send one line.
fn ask_password(twice: bool) -> anyhow::Result<String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    let input = std::io::stdin();
    let read = |label: &str| -> anyhow::Result<String> {
        if !label.is_empty() {
            eprint!("{label}: ");
        }
        let mut line = String::new();
        input.read_line(&mut line)?;
        let line = line.strip_suffix('\n').unwrap_or(&line);
        Ok(line.strip_suffix('\r').unwrap_or(line).to_owned())
    };
    let Ok(shown) = tcgetattr(&input) else {
        return read("");
    };
    let mut hidden = shown.clone();
    hidden.local_modes.remove(LocalModes::ECHO);
    hidden.local_modes.insert(LocalModes::ECHONL);
    tcsetattr(&input, OptionalActions::Flush, &hidden)?;
    let typed = read("Password").and_then(|first| {
        anyhow::ensure!(
            !twice || read("Again")? == first,
            "the two passwords are not the same"
        );
        Ok(first)
    });
    tcsetattr(&input, OptionalActions::Flush, &shown)?;
    typed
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

fn replicate(command: &ReplicaCommand, json: bool) -> anyhow::Result<ExitCode> {
    let never = AtomicBool::new(false);
    match command {
        ReplicaCommand::Create {
            archive,
            folder,
            confirm,
        } => {
            let id = uuid::Uuid::new_v4().to_string();
            // The same checks as in the service: no device, no unmounted drive.
            let text = folder
                .to_str()
                .context("the folder name is not valid text")?;
            let folder = usable_folder(text)
                .map_err(|reason| anyhow::anyhow!("this folder cannot be used: {reason}"))?;
            replica::create_replica(archive, &folder, &id, *confirm)?;
            if json {
                print_json(&serde_json::json!({ "id": id }))?;
            } else {
                println!("Ready. See what would be copied with: orchard replica sync");
            }
        }
        ReplicaCommand::Sync {
            archive,
            folder,
            quick,
            apply,
            move_extra,
        } => {
            let options = replica::Options {
                hash: !quick,
                clock_slack_ns: CLOCK_SLACK_NS,
            };
            let mut told = Instant::now();
            let mut tell = |progress: replica::Progress| {
                if !json && told.elapsed() >= Duration::from_secs(2) {
                    told = Instant::now();
                    eprintln!("{} files", progress.items);
                }
            };
            let plan = replica::preview(archive, folder, &options, &never, &mut tell)?;
            if !apply {
                return show_plan(&plan, json);
            }
            let choices = replica::Choices {
                displace_replica_only: *move_extra,
            };
            let run = run_name();
            let report = replica::apply(archive, folder, &plan, &choices, &run, &never, &mut tell)?;
            return show_report(&report, json);
        }
        ReplicaCommand::Displaced { folder } => {
            let found = replica::displaced(folder)?;
            if json {
                print_json(&found)?;
            }
            for file in found.iter().filter(|_| !json) {
                println!("{}  {}", file.run, printable(&file.path));
            }
        }
        ReplicaCommand::Restore { folder, run, path } => {
            let (_, archive) = replica::identify(folder)?;
            replica::restore(folder, &archive, run, path, &never)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Exits with 2 as long as the copy differs.
fn show_plan(plan: &replica::Plan, json: bool) -> anyhow::Result<ExitCode> {
    if json {
        print_json(plan)?;
    } else {
        for entry in &plan.entries {
            let word = match entry.class {
                Class::New => "new",
                Class::Changed => "changed",
                Class::ReplicaOnly => "only in the copy",
                Class::TimestampOnly => "other time",
                Class::Unrecorded => "no record",
                Class::Uncertain => "uncertain",
            };
            let why = entry.reason.as_ref().map(|r| format!(": {r}"));
            let path = printable(&entry.path);
            println!("{word}  {path}{}", why.unwrap_or_default());
        }
        let totals = &plan.totals;
        if plan.options.hash {
            println!("{} files are equal.", totals.proven_equal);
        } else {
            println!(
                "{} files have the same size and time. Contents were not read.",
                totals.assumed_equal
            );
        }
    }
    Ok(ExitCode::from(if plan.entries.is_empty() { 0 } else { 2 }))
}

fn show_report(report: &replica::Report, json: bool) -> anyhow::Result<ExitCode> {
    let good = |item: &&replica::Item| item.outcome == replica::Outcome::Verified;
    if json {
        print_json(report)?;
    } else {
        for item in report.items.iter().filter(|i| !good(i)) {
            let why = item.reason.as_deref().unwrap_or("not done");
            println!("{}: {why}", printable(&item.path));
        }
        let count = report.items.iter().filter(good).count();
        println!("{count} files updated and verified.");
        if let Some(ended) = report.ended {
            println!("The update ended early: {ended:?}.");
        }
    }
    let complete = report.ended.is_none() && report.items.iter().all(|i| good(&i));
    Ok(ExitCode::from(if complete { 0 } else { 2 }))
}

/// Names come from a device, and must not steer a terminal.
/// In local time.
fn date(at: i64) -> String {
    let time = chrono::DateTime::from_timestamp_millis(at).unwrap_or_default();
    let local = time.with_timezone(&chrono::Local);
    local.format("%Y-%m-%d").to_string()
}

fn usage_text(report: &UsageReport, drives: &[DriveSpace]) -> String {
    let gb = |bytes: u64| format!("{:.1} GB", bytes as f64 / 1e9);
    let mut text = String::new();
    for place in report.devices.iter().chain(&report.archives) {
        let usage = &place.usage;
        text += &format!("{}\n", printable(&place.name));
        if let Some(space) = place.history.last() {
            let (free, total) = (gb(space.free), gb(space.total));
            let day = date(space.at);
            text += &format!("  {free} free of {total}, measured {day}\n");
            if space.is_low() {
                text += "  Almost full.\n";
            }
        }
        let is_archive = report.archives.iter().any(|a| a.id == place.id);
        if is_archive && drives.iter().all(|d| d.archive != place.id) {
            text += "  Its drive was not connected when last looked at.\n";
        }
        match place.scan {
            Some(scan) => {
                text += &format!("  Files as of {}\n", date(scan.at));
                if !scan.complete {
                    text += "  Some files could not be read, so this is not everything.\n";
                }
            }
            None if is_archive => {}
            None => {
                text += "  Its files were not read yet.\n";
                continue;
            }
        }
        for (what, share) in [
            ("photos and videos", usage.all),
            ("videos older than a year", usage.old_videos),
            ("PNG pictures, mostly screenshots", usage.screenshots),
            ("repeated files with the same contents", usage.repeated),
        ] {
            text += &format!("  {} {what}, {}\n", share.items, gb(share.bytes));
        }
    }
    text
}

/// Splits a location into its place and a path in it.
async fn locate(
    client: &mut Client,
    text: &str,
    device: &Chosen,
) -> anyhow::Result<(FilePlace, String)> {
    let (place, path) = match text.split_once(':') {
        Some((place, path)) if !place.is_empty() && !place.contains('/') => (place, path),
        _ => {
            let path = std::path::absolute(text)?;
            // Without this, `..` would end at a different folder than in the shell.
            let parent = path.parent().and_then(|p| p.canonicalize().ok());
            let path = match (parent, path.file_name()) {
                (Some(parent), Some(name)) => parent.join(name),
                _ => path.canonicalize()?,
            };
            let path = path.to_str().context("the path is not valid text")?;
            return Ok((FilePlace::Computer, path.into()));
        }
    };
    let udid = device.find(client).await?;
    let place = match place {
        "phone" => FilePlace::Media { udid },
        app => FilePlace::App {
            udid,
            app: app.into(),
        },
    };
    Ok((place, format!("/{}", path.trim_start_matches('/'))))
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn entry_text(name: &str, entry: &Entry) -> String {
    match entry.kind {
        EntryKind::Folder => format!("{:>10}  {}/", "", printable(name)),
        EntryKind::File => format!("{:>10}  {}", size(entry.size), printable(name)),
        EntryKind::Other => format!("{:>10}  {}", "?", printable(name)),
    }
}

async fn files(client: &mut Client, command: FilesCommand, json: bool) -> anyhow::Result<ExitCode> {
    match command {
        FilesCommand::Apps { device } => {
            let udid = device.find(client).await?;
            let Reply::SharingApps(apps) = client.call(Request::SharingApps { udid }).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&apps)?;
            } else {
                for app in apps {
                    println!("{}  {}", printable(&app.id), printable(&app.name));
                }
            }
        }
        FilesCommand::List { location, device } => {
            let (place, folder) = locate(client, &location, &device).await?;
            let request = Request::ListFiles { place, folder };
            let Reply::Files(listing) = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&listing)?;
            } else {
                for entry in &listing.entries {
                    println!("{}", entry_text(&entry.name, entry));
                }
                if listing.left_out > 0 {
                    println!("{} more are not shown", listing.left_out);
                }
            }
        }
        FilesCommand::Find {
            location,
            text,
            device,
        } => {
            let (place, folder) = locate(client, &location, &device).await?;
            let request = Request::FindFiles {
                place,
                folder,
                text,
            };
            let Reply::Matches { matches, more } = client.call(request).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            if json {
                print_json(&serde_json::json!({ "matches": matches, "more": more }))?;
            } else {
                for found in &matches {
                    println!("{}", entry_text(&found.path, &found.entry));
                }
                if more {
                    println!("the search ended early, so there may be more");
                }
            }
            if matches.is_empty() {
                return Ok(ExitCode::from(2));
            }
        }
        FilesCommand::Copy { from, to, device } => {
            let (to, folder) = locate(client, &to, &device).await?;
            let mut source = None;
            let mut paths = Vec::new();
            for location in from {
                let (place, path) = locate(client, &location, &device).await?;
                if source.get_or_insert_with(|| place.clone()) != &place {
                    anyhow::bail!("copy from one place at a time");
                }
                paths.push(path);
            }
            let from = source.context("choose something to copy")?;
            let request = Request::CopyFiles {
                from,
                paths,
                to,
                folder,
            };
            client.call(request).await?;
            let copy = loop {
                let copy = snapshot(client).await?.explorer.copy;
                let copy = copy.context(UNEXPECTED)?;
                if !copy.running {
                    break copy;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            if json {
                print_json(&copy)?;
            } else {
                println!("{} of {} files copied", copy.files, copy.total);
                for left in &copy.failed {
                    println!("{}: {}", printable(&left.path), printable(&left.reason));
                }
                if let Some(problem) = &copy.problem {
                    println!("{}", printable(problem));
                }
            }
            if copy.failures > 0 || copy.problem.is_some() {
                return Ok(ExitCode::from(2));
            }
        }
        FilesCommand::Folder { location, device } => {
            let (place, path) = locate(client, &location, &device).await?;
            client.call(Request::MakeFolder { place, path }).await?;
        }
        FilesCommand::Rename {
            location,
            name,
            device,
        } => {
            let (place, path) = locate(client, &location, &device).await?;
            let request = Request::RenameFile { place, path, name };
            client.call(request).await?;
        }
        FilesCommand::Remove {
            locations,
            forever,
            device,
        } => {
            for location in locations {
                let (place, path) = locate(client, &location, &device).await?;
                let request = Request::RemoveFiles {
                    place,
                    paths: vec![path],
                    forever,
                };
                client.call(request).await?;
            }
        }
        FilesCommand::Mount { location, device } => {
            let (place, _) = locate(client, &location, &device).await?;
            let Reply::File { path } = client.call(Request::Mount { place }).await? else {
                anyhow::bail!(UNEXPECTED);
            };
            println!("{path}");
        }
        FilesCommand::Unmount { folder } => {
            let path = std::path::absolute(folder)?;
            let path = path.to_str().context("the path is not valid text")?.into();
            client.call(Request::Unmount { path }).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn settled_export(client: &mut Client) -> anyhow::Result<ExportState> {
    loop {
        let state = snapshot(client).await?.export;
        if state.task.is_none() {
            return Ok(state);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn export_text(state: &ExportState, items: &[ExportItem]) -> String {
    let mut lines: Vec<String> = state.problem.iter().map(|p| printable(p)).collect();
    lines.extend(items.iter().map(|item| {
        let what = match item.outcome {
            Exported::Planned => "would copy",
            Exported::Made => "made",
            Exported::Present => "there already",
            Exported::Failed => "failed",
            Exported::NotReached => "not reached",
        };
        let detail = item.detail.as_deref().map(printable).unwrap_or_default();
        let (source, target) = (printable(&item.source), printable(&item.target));
        let line = format!("{what}: {source} {target} {detail}");
        line.trim_end().to_owned()
    }));
    if state.plan.is_some_and(|plan| plan.new > 0) {
        lines.push("Nothing was written. Add --apply to copy these files.".into());
    }
    lines.join("\n") + "\n"
}

fn chosen_phone<'a>(phones: &'a [Phone], wanted: Option<&str>) -> anyhow::Result<&'a Phone> {
    let mut fitting = phones
        .iter()
        .filter(|p| wanted.is_none_or(|w| p.id == w || p.name.eq_ignore_ascii_case(w)));
    match (fitting.next(), fitting.next()) {
        (Some(phone), None) => Ok(phone),
        (Some(_), Some(_)) => anyhow::bail!("several phones fit, see: orchard --json phones"),
        (None, _) => anyhow::bail!("no such phone may connect, see: orchard phones"),
    }
}

fn phones_text(wireless: &Wireless) -> String {
    let mut lines = vec![match &wireless.state {
        WirelessState::Off => "Off. Nothing is reachable.".to_owned(),
        WirelessState::Starting => "Starting.".into(),
        WirelessState::On { address, untrusted } => match untrusted {
            None => format!("Reachable at {address}"),
            Some(why) => format!("Phones will refuse {address}: {}", printable(why)),
        },
        WirelessState::Problem { reason, .. } => {
            format!("Not reachable: {reason:?}. The window tells what to do.")
        }
    }];
    if wireless.phones.is_empty() {
        lines.push("No phone may connect.".into());
    }
    lines.extend(wireless.phones.iter().map(|p| printable(&p.name)));
    lines.extend(wireless.exchanges.iter().map(|exchange| {
        let way = if exchange.incoming { "from" } else { "to" };
        let phone = wireless.phones.iter().find(|p| p.id == exchange.phone);
        let phone = phone.map_or("a removed phone".into(), |p| printable(&p.name));
        let state = format!("{:?}", exchange.state).to_lowercase();
        let (done, files) = (exchange.done_files, exchange.files);
        format!("{done} of {files} files {way} {phone}, {state}")
    }));
    lines.join("\n") + "\n"
}

fn printable(text: &str) -> String {
    text.replace(|c: char| c.is_control(), "\u{fffd}")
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

/// One line, without anything that could steer a terminal.
fn clip_text(clip: &Clip) -> String {
    let what = match clip.kind {
        ClipKind::Image => format!("[picture, {} bytes]", clip.bytes),
        _ => {
            let kept = clip.preview.chars().filter(|c| !steers(*c));
            kept.map(|c| if c.is_control() { ' ' } else { c })
                .take(100)
                .collect()
        }
    };
    if clip.pinned {
        format!("{what}  (pinned)")
    } else {
        what
    }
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
    println!("{}", json_line(value)?);
    Ok(())
}

/// Characters that can steer a terminal or reorder the text around them: the C1 controls
/// and the bidirectional ones. JSON gets them as escapes, so the line stays as it is.
fn steers(c: char) -> bool {
    matches!(c, '\u{80}'..='\u{9f}' | '\u{61c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn json_line(value: &impl Serialize) -> anyhow::Result<String> {
    let mut line = String::new();
    for c in serde_json::to_string(value)?.chars() {
        if steers(c) {
            line.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            line.push(c);
        }
    }
    Ok(line)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(preview: &str) -> Clip {
        Clip {
            id: 1,
            kind: ClipKind::Text,
            preview: preview.into(),
            bytes: 0,
            origin: Some("Ph\u{85}one".into()),
            at: 0,
            pinned: false,
        }
    }

    #[test]
    fn nothing_that_steers_a_terminal_comes_out() {
        let nasty = "a\u{9b}31m b\u{202e}cd\u{2066}\u{85}\nline\u{1b}[2J";
        let plain = clip_text(&clip(nasty));
        assert_eq!(plain, "a31m bcd line [2J");
        let json = json_line(&vec![clip(nasty)]).unwrap();
        assert!(json.is_ascii(), "{json}");
        assert!(
            json.contains("a\\u009b31m b\\u202ecd\\u2066\\u0085"),
            "{json}"
        );
        assert!(json.contains("Ph\\u0085one"), "{json}");
        // Still the same text for whoever reads the JSON.
        let back: Vec<Clip> = serde_json::from_str(&json).unwrap();
        assert_eq!(back[0].preview, nasty);
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        let json = json_line(&vec![clip("Grüße 👋")]).unwrap();
        assert!(json.contains("Grüße 👋"), "{json}");
    }

    #[test]
    fn settings_are_changed_by_their_names_and_only_to_what_fits() {
        let old = Settings::default();
        let value = serde_json::to_value(&old).unwrap();
        let names: Vec<String> = setting_lines(&value).into_iter().map(|(n, _)| n).collect();
        for name in [
            "theme",
            "backups.keep",
            "wireless.route",
            "desktop.lock_after",
        ] {
            assert!(names.iter().any(|known| known == name), "{names:?}");
        }
        let set = |name, text| with_setting(&old, name, text);
        assert_eq!(set("backups.keep", "5").unwrap().backups.keep, Some(5));
        assert_eq!(set("backups.keep", "null").unwrap().backups.keep, None);
        assert_ne!(set("theme", "dark").unwrap(), old);
        let folder = set("wireless.folder", "5").unwrap().wireless.folder;
        assert_eq!(folder.as_deref(), Some("5"));
        let own = r#"{"kind":"own","host":"a.example","certificate":"/c","key":"/k"}"#;
        assert_ne!(set("wireless.route", own).unwrap(), old);
        for (name, text) in [
            ("backups", "{}"),
            ("backups.kept", "5"),
            ("backups.keep", "many"),
            ("backups.keep", "-1"),
            ("wireless.on", "5"),
        ] {
            assert!(set(name, text).is_err(), "{name} {text}");
        }
    }
}
