//! Versioned JSON lines spoken over the per-user socket.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::extend::{ApiSettings, EventKind, Integrations};
use crate::inspect::{CrashReport, Inspected, InstalledApp, LeftOut};

use crate::backup::{Backup, BackupDifference};
use crate::catalog::{Asset, Filter, Outline, Piece};
use crate::clips::{Clip, Hidden};
use crate::contents::{Domain, Kind};
use crate::convert::Quality;
use crate::copy::OnConflict;
use crate::device::{Facts, Link, SharingApp, Trust};
use crate::explore::{Bookmark, ExplorerState, FileDetails, FilePlace, Listing, Match};
use crate::extract::Wanted;
use crate::personal::{self, PersonalKind};
use crate::replica::{Displaced, Ended, Totals};
use crate::restore::RestorePlan;
use crate::rules::{Rule, RulesState};
use crate::store::{
    ArchiveRecord, Failed, JobSummary, Library, RememberedDevice, Selection, Settings,
};
use crate::store::{ImportTotals, ReportItem};
use crate::usage::{LastScan, Space, Usage};

pub const PROTOCOL: u32 = 1;
/// Longest accepted line. Bulk data never travels over this socket.
pub const MAX_LINE: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    /// Must be the first request on a connection.
    Hello {
        protocol: u32,
    },
    Health,
    Snapshot,
    /// Streams an event after every state change until the connection closes.
    Subscribe,
    Refresh,
    RequestTrust {
        udid: String,
    },
    Forget {
        udid: String,
    },
    Settings,
    SaveSettings {
        settings: Settings,
    },
    /// Looks for common reasons why devices or imports do not work.
    Diagnose,
    /// Keeps backups in this folder from now on, or in a new one inside if it holds other things.
    ChooseBackupFolder {
        path: String,
    },
    StartBackup {
        udid: String,
        /// Go on although the drive may be too small.
        confirmed: bool,
    },
    /// Ends whatever is being done with backups.
    StopBackup,
    /// Reads every file of a backup again.
    CheckBackup {
        udid: String,
        id: String,
    },
    RemoveBackup {
        udid: String,
        id: String,
    },
    CompareBackups {
        udid: String,
        old: String,
        new: String,
    },
    /// Whether the device encrypts its backups.
    BackupEncryption {
        udid: String,
    },
    /// Sets a password for all backups of the device, or removes it with the present one.
    ProtectBackups {
        udid: String,
        #[cfg_attr(test, ts(as = "String"))]
        password: Hidden,
        on: bool,
    },
    /// Looks into a backup. It stays open for the next requests until it is not used for some
    /// minutes. Without a password it only opens what is not encrypted, or open already.
    OpenBackup {
        udid: String,
        id: String,
        #[cfg_attr(test, ts(as = "Option<String>"))]
        password: Option<Hidden>,
    },
    CloseBackup,
    BackupItems {
        udid: String,
        id: String,
        of: ItemsOf,
        offset: usize,
        limit: usize,
    },
    /// Adds a rule, or changes the one with its id.
    SaveRule {
        rule: Rule,
    },
    RemoveRule {
        id: String,
    },
    /// Begins a rule now, with this device if it needs one. Its conditions still count.
    RunRule {
        id: String,
        device: Option<String>,
    },
    StopRule {
        id: String,
    },
    /// Tells what a rule would do now, without doing it.
    PreviewRule {
        rule: Rule,
        device: Option<String>,
    },
    /// Looks whether a backup can go onto a connected device, without changing anything.
    PlanRestore {
        target: String,
        udid: String,
        id: String,
        #[cfg_attr(test, ts(as = "Option<String>"))]
        password: Option<Hidden>,
    },
    /// Does what was planned, once. Somebody has to type the name of the device for it.
    RestoreBackup {
        token: String,
        name: String,
    },
    /// Copies something out of a backup into a new folder below this one.
    ExtractBackup {
        udid: String,
        id: String,
        wanted: Wanted,
        folder: String,
    },
    /// Reads the device's media list again.
    Scan {
        udid: String,
    },
    /// Uses an existing folder as an archive for imported originals.
    AddArchive {
        path: String,
    },
    StartImport {
        udid: String,
        archive: String,
        selection: Selection,
        on_conflict: OnConflict,
    },
    /// Imports everything new into the latest archive whenever the device connects.
    ImportOnConnect {
        udid: String,
        on: bool,
    },
    PauseImport {
        job: i64,
    },
    ResumeImport {
        job: i64,
    },
    CancelImport {
        job: i64,
    },
    RetryFailed {
        job: i64,
    },
    /// Goes on with this one now. Others of the device wait.
    ImportFirst {
        job: i64,
    },
    ImportTotals,
    ImportReport {
        job: i64,
        after: i64,
    },
    Failures {
        job: i64,
    },
    /// The outline of everything that matches.
    Browse {
        filter: Filter,
    },
    /// Part of a view. At most 500 items are returned.
    Assets {
        filter: Filter,
        offset: usize,
        limit: usize,
    },
    Pieces {
        udid: String,
        key: String,
    },
    /// Makes a picture for the screen and answers where it is.
    Picture {
        udid: String,
        key: String,
        size: PictureSize,
    },
    /// Compares an archive or a second copy with its own records.
    CheckFolder {
        id: String,
        /// Reads every file. Otherwise only sizes are compared.
        contents: bool,
    },
    /// Uses a folder as the second copy of an archive.
    AddReplica {
        archive: String,
        path: String,
        /// The person knows that it is not empty or on the same drive.
        confirmed: bool,
    },
    /// Forgets a second copy. Its files stay.
    RemoveReplica {
        id: String,
    },
    /// Finds out what an update would do. Changes nothing.
    PreviewReplica {
        id: String,
        contents: bool,
    },
    /// Applies exactly the plan that was shown.
    ApplyReplica {
        id: String,
        plan: u32,
        /// Moves files that only the copy has into its folder for displaced files.
        displace: bool,
    },
    StopUpkeep {
        id: String,
    },
    /// The files that the last check, preview or update has something to say about.
    /// At most 500 are returned, fewer when their text is long: ask on at the offset.
    UpkeepItems {
        id: String,
        offset: usize,
        limit: usize,
    },
    /// Files of a second copy that an update moved aside, newest first. Paged like
    /// `UpkeepItems`.
    Displaced {
        id: String,
        offset: usize,
        limit: usize,
    },
    /// Puts such a file back. What is in its place now is moved aside itself.
    Restore {
        id: String,
        run: String,
        path: String,
    },
    /// Part of the clipboard history. At most 200 entries are returned.
    Clips {
        #[cfg_attr(test, ts(as = "String"))]
        search: Hidden,
        offset: usize,
        limit: usize,
    },
    /// Adds text that the user pasted into the app by hand.
    AddClip {
        #[cfg_attr(test, ts(as = "String"))]
        text: Hidden,
    },
    /// Puts an entry on the clipboard of this computer.
    CopyClip {
        id: i64,
    },
    /// The whole text of an entry, for desktops where only a window can copy.
    ClipText {
        id: i64,
    },
    /// A small JPEG of an image entry.
    ClipPicture {
        id: i64,
    },
    PinClip {
        id: i64,
        on: bool,
    },
    RemoveClip {
        id: i64,
    },
    /// Removes every entry that is not pinned.
    ClearClips,
    /// While it is on, the clipboard is not looked at and nothing of it is shared.
    SetPrivate {
        on: bool,
        /// Ends by itself after this time.
        minutes: Option<u32>,
    },
    /// Makes a code that one phone can use once to ask for access.
    PairingCode,
    /// Answers the phone that is asking. Nothing for a refusal.
    AnswerPhone {
        request: u32,
        rights: Option<Rights>,
        /// The phone that gets a new key this way. Its old one ends.
        replaces: Option<String>,
    },
    ChangePhone {
        id: String,
        name: String,
        rights: Rights,
    },
    /// Ends everything that the phone does right now, too.
    RemovePhone {
        id: String,
    },
    /// Lets a phone do something for so many minutes, at most eight hours. Nothing ends it.
    AllowControl {
        id: String,
        grant: Grant,
        minutes: Option<u32>,
    },
    AnswerScreen {
        id: u32,
        accept: bool,
    },
    /// Leaves the screen unlocked this time.
    StayUnlocked,
    /// Makes this computer visible for Screen Mirroring, or not any more.
    SwitchMirror {
        on: bool,
    },
    SaveMirror {
        settings: MirrorSettings,
    },
    MirrorSound {
        sound: MirrorSound,
    },
    MirrorOutputs,
    /// Every phone has to type a code again.
    ForgetMirrored,
    SendNote {
        phone: String,
        kind: NoteKind,
        text: String,
    },
    FinishNote {
        id: String,
    },
    RemoveNote {
        id: String,
    },
    /// All of a text that is cut in the state.
    NoteText {
        id: String,
    },
    /// Lets phones fetch what is on the clipboard for a while. Nothing ends it.
    ShareClipboard {
        minutes: Option<u32>,
    },
    /// Lets a phone fetch one entry of the history once.
    ShareClip {
        id: i64,
    },
    /// Offers files to a phone. Folders are packed first, which can take a while.
    SendFiles {
        phone: String,
        paths: Vec<String>,
    },
    AnswerOffer {
        id: String,
        accept: bool,
    },
    /// Ends an exchange, and removes it from the list. Received files stay.
    RemoveExchange {
        id: String,
    },
    /// Tries again to get ready for phones.
    RetryWireless,
    /// Makes copies of saved originals in another folder. Originals are only planned, and
    /// wait for `ApplyExport`.
    Export {
        from: ExportFrom,
        output: String,
        what: ExportWhat,
    },
    /// Copies exactly what the plan with this number showed.
    ApplyExport {
        plan: u32,
    },
    StopExport,
    /// What uses the space on every device and in every archive.
    Usage,
    /// Forgets the last plan or result. Files stay.
    DismissExport,
    /// The files of the last plan or result, failures first. Paged like `UpkeepItems`.
    ExportItems {
        offset: usize,
        limit: usize,
    },
    InstalledApps {
        udid: String,
    },
    DeveloperMode {
        udid: String,
    },
    CrashReports {
        udid: String,
    },
    /// Reads the log of a device for some seconds. Needs a confirmation, because it is private.
    ReadLog {
        udid: String,
        seconds: u16,
        confirmed: bool,
    },
    /// Drops a log that was read.
    ForgetLog {
        id: u64,
    },
    /// Whether the window asks for a password, and after how many minutes without input.
    AppLock,
    /// Sets or changes the password of the window. A change needs the present one.
    SetAppLock {
        #[cfg_attr(test, ts(as = "Option<String>"))]
        present: Option<Hidden>,
        #[cfg_attr(test, ts(as = "Option<String>"))]
        new: Option<Hidden>,
        minutes: u16,
    },
    Unlock {
        #[cfg_attr(test, ts(as = "String"))]
        password: Hidden,
    },
    /// Works without the password: it only guards the window, not this account.
    RemoveAppLock,
    /// Everything that is set up for other programs.
    Integrations,
    SetApi {
        settings: ApiSettings,
    },
    /// Answers with the token. Nobody can see it again.
    AddToken {
        name: String,
        can_act: bool,
    },
    RemoveToken {
        id: String,
    },
    /// Answers with the secret that signs what is sent.
    AddHook {
        url: String,
        events: Vec<EventKind>,
    },
    RemoveHook {
        id: String,
    },
    /// Copies an add-on from a folder. It does nothing until it is allowed.
    AddAddon {
        path: String,
    },
    /// Allows exactly the add-on with this digest, or nothing any more.
    AllowAddon {
        id: String,
        digest: Option<String>,
    },
    /// Also removes what it kept.
    RemoveAddon {
        id: String,
    },
    /// Sends a trial event to `hook:` or `addon:` and its identifier.
    TestIntegration {
        target: String,
    },
    /// Removes the small pictures that were made of photos. They are made again when needed.
    ClearPictures,
    /// Writes a file or a folder. What tells who somebody is goes away unless `plain` is set.
    SaveInspected {
        udid: String,
        what: Inspected,
        folder: String,
        plain: bool,
    },
    /// Apps on a device that share their documents.
    SharingApps {
        udid: String,
    },
    ListFiles {
        place: FilePlace,
        folder: String,
    },
    /// Looks for names that contain the text, in a folder and everything below it.
    FindFiles {
        place: FilePlace,
        folder: String,
        text: String,
    },
    FileDetails {
        place: FilePlace,
        path: String,
    },
    /// Checks that a file can be opened without running anything, and brings a private copy
    /// of it here if it is on a device.
    OpenFile {
        place: FilePlace,
        path: String,
    },
    MakeFolder {
        place: FilePlace,
        path: String,
    },
    RenameFile {
        place: FilePlace,
        path: String,
        name: String,
    },
    /// On this computer, moves to the trash. A device has none, so `forever` must be set.
    RemoveFiles {
        place: FilePlace,
        paths: Vec<String>,
        forever: bool,
    },
    /// Never replaces anything: a taken name gets a number.
    CopyFiles {
        from: FilePlace,
        paths: Vec<String>,
        to: FilePlace,
        folder: String,
    },
    StopCopy,
    DismissCopy,
    /// Shows a device in the file manager of this computer. Read-only.
    Mount {
        place: FilePlace,
    },
    Unmount {
        path: String,
    },
    AddBookmark(Bookmark),
    RemoveBookmark {
        place: FilePlace,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportFrom {
    Items {
        /// Keys of assets, by device.
        assets: BTreeMap<String, Vec<String>>,
    },
    /// Everything saved that fits, because so many keys may not fit into one request.
    Saved { filter: Filter },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportWhat {
    /// Unchanged files under names from a template.
    Originals {
        template: String,
        /// Dates in UTC instead of the time zone of this computer.
        utc: bool,
    },
    Jpeg {
        longest_side: Option<u32>,
    },
    Mp4 {
        quality: Quality,
        longest_side: Option<u32>,
    },
    WithoutLocation,
    WithoutMetadata,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ExportState {
    pub folder: String,
    pub task: Option<ExportTask>,
    pub plan: Option<ExportPlan>,
    pub result: Option<ExportResult>,
    /// Why nothing could be done at all.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ExportTask {
    pub files: u64,
    /// Zero until it is known.
    pub total: u64,
    pub percent: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ExportPlan {
    pub number: u32,
    pub new: u64,
    pub present: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ExportResult {
    pub made: u64,
    pub present: u64,
    pub failed: u64,
    pub not_reached: u64,
    pub stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ExportItem {
    pub source: String,
    /// Relative to the folder. Empty if there is none.
    pub target: String,
    pub outcome: Exported,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Exported {
    Planned,
    Made,
    /// The same contents were there already.
    Present,
    Failed,
    NotReached,
}

/// The end of a log that was read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct LogPage {
    pub id: u64,
    pub total: usize,
    /// There was too much of it, so the reading ended before its time.
    pub is_cut: bool,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum PictureSize {
    Small,
    Large,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Call {
    pub id: u64,
    #[serde(flatten)]
    pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Reply {
    Hello {
        protocol: u32,
        version: String,
    },
    Health(Health),
    Snapshot(Box<Snapshot>),
    Settings(Settings),
    Trust(Trust),
    Archive(ArchiveRecord),
    Import(Started),
    ImportTotals(ImportTotals),
    ImportReport(Vec<ReportItem>),
    Failures(Vec<Failed>),
    Diagnosis(Vec<Check>),
    BackupDifference(BackupDifference),
    BackupEncryption(bool),
    NoteText {
        text: String,
        link: bool,
    },
    MirrorOutputs(Vec<MirrorOutput>),
    BackupContents(BackupContents),
    BackupItems(BackupPage),
    RestorePlan(Box<RestorePlan>),
    RulePreview(Vec<String>),
    Outline(Outline),
    Assets {
        revision: u64,
        assets: Vec<Asset>,
    },
    Pieces(Vec<Piece>),
    /// A JPEG file in the private cache.
    Picture {
        path: String,
    },
    Clips(Vec<Clip>),
    ClipText(#[cfg_attr(test, ts(as = "String"))] Hidden),
    /// Base64, because clipboard contents are never written to the cache.
    ClipPicture(#[cfg_attr(test, ts(as = "String"))] Hidden),
    Replica(ReplicaRecord),
    /// `more` says that the list goes on after these.
    UpkeepItems {
        items: Vec<UpkeepItem>,
        more: bool,
    },
    Displaced {
        files: Vec<Displaced>,
        more: bool,
    },
    Usage(UsageReport),
    ExportItems {
        items: Vec<ExportItem>,
        more: bool,
    },
    SharingApps(Vec<SharingApp>),
    InstalledApps(Vec<InstalledApp>),
    DeveloperMode(Option<bool>),
    CrashReports(Vec<CrashReport>),
    Log(LogPage),
    AppLock(Option<u16>),
    Integrations(Box<Integrations>),
    Secret(#[cfg_attr(test, ts(as = "String"))] Hidden),
    Files(Listing),
    Matches {
        matches: Vec<Match>,
        /// The search ended before it saw everything.
        more: bool,
    },
    FileDetails(Box<FileDetails>),
    /// A file or a folder, and what could not be put there.
    Saved {
        path: String,
        left_out: Vec<LeftOut>,
    },
    /// A file on this computer.
    File {
        path: String,
    },
    PairingCode {
        code: String,
        /// Unix milliseconds.
        until: i64,
    },
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    IncompatibleProtocol,
    UnknownDevice,
    UnknownImport,
    UnknownArchive,
    NotScanned,
    NoPicture,
    UnknownClip,
    ClipboardUnavailable,
    ArchiveUnavailable,
    NeedsPassword,
    WrongPassword,
    /// Possible, but the person should know what the message says.
    NeedsConfirmation,
    Busy,
    DeviceGone,
    DeviceTimeout,
    BusUnavailable,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[error("{message}")]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Finding {
    DeviceService,
    Cable,
    Speed,
    OtherPrograms,
    DeadMounts,
    ImportFolder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Check {
    pub finding: Finding,
    /// Absent if it could not be found out.
    pub ok: Option<bool>,
    pub detail: Option<String>,
}

/// One line from the service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerLine {
    Ok { id: u64, reply: Reply },
    Error { id: u64, error: Failure },
    Event { snapshot: Box<Snapshot> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Bus {
    Starting,
    Online,
    Offline { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ConnectedDevice {
    pub udid: String,
    pub masked_id: String,
    pub link: Link,
    pub trust: Trust,
    pub facts: Option<Facts>,
}

/// Complete device state. Sent whole so a client that reconnects cannot drift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Snapshot {
    pub revision: u64,
    /// True when the service was started with simulated devices.
    pub simulated: bool,
    pub bus: Bus,
    pub connected: Vec<ConnectedDevice>,
    pub remembered: Vec<RememberedDevice>,
    pub imports: Imports,
    pub clipboard: ClipboardState,
    pub desktop: DesktopState,
    pub upkeep: Upkeep,
    pub wireless: Wireless,
    pub export: ExportState,
    /// Drives of archives that are connected.
    pub drives: Vec<DriveSpace>,
    pub explorer: ExplorerState,
    pub backups: BackupsState,
    pub rules: RulesState,
    pub handoff: Handoff,
    pub mirror: MirrorState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupsState {
    pub folder: Option<BackupFolder>,
    /// Of all devices, newest first. What was there last if the folder cannot be read now.
    pub made: Vec<Backup>,
    pub task: Option<BackupTask>,
    /// How the last task of each device ended since the service started.
    pub ended: BTreeMap<String, BackupEnd>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupFolder {
    pub path: String,
    pub free: u64,
    /// Why it cannot be used now.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum BackupWork {
    Make,
    Check,
    Remove,
    Protect,
    Unprotect,
    Extract,
    Restore,
}

/// What somebody wants to see of an open backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum ItemsOf {
    /// For messages these are the conversations.
    Personal {
        kind: PersonalKind,
    },
    /// The messages of a conversation, newest first.
    Chat {
        chat: i64,
    },
    Folder {
        domain: String,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupContents {
    /// The personal data that it holds.
    pub kinds: Vec<PersonalKind>,
    /// Identifiers of the apps that were installed.
    pub apps: Vec<String>,
    /// What takes room, the largest first.
    pub domains: Vec<Domain>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupPage {
    pub items: BackupItems,
    pub more: bool,
}

/// Long texts are cut in these, but not when they are extracted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "kind", content = "items", rename_all = "snake_case")]
pub enum BackupItems {
    Contacts(Vec<personal::Contact>),
    Events(Vec<personal::Event>),
    Calls(Vec<personal::Call>),
    Chats(Vec<personal::Chat>),
    Messages(Vec<personal::Message>),
    Memos(Vec<personal::Memo>),
    Notes(Vec<personal::Note>),
    Files(Vec<StoredFile>),
}

/// They are private, so a log must not get them by accident.
impl std::fmt::Debug for BackupItems {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("items of a backup")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct StoredFile {
    pub name: String,
    #[cfg_attr(test, ts(as = "crate::contents::Kind"))]
    pub kind: Kind,
    pub size: u64,
    /// Unix milliseconds.
    pub modified: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupTask {
    pub udid: String,
    pub work: BackupWork,
    /// The backup that is checked, deleted or read.
    pub backup: Option<String>,
    pub step: BackupStep,
    pub bytes: u64,
    /// Absent while nobody can tell.
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum BackupStep {
    Preparing,
    /// The device has sent nothing yet, and may ask for its passcode.
    Waiting,
    Receiving,
    /// Reads what arrived.
    Checking,
    /// The device gets a backup. This cannot be stopped.
    Sending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct BackupEnd {
    pub work: BackupWork,
    /// Unix milliseconds.
    pub at: i64,
    /// The name of the device.
    pub device: String,
    /// Why it did not work. Stopping it is no problem.
    pub problem: Option<String>,
    /// The new folder with what was extracted.
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct DriveSpace {
    pub archive: String,
    pub path: String,
    pub space: Space,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct UsageReport {
    pub devices: Vec<PlaceUsage>,
    pub archives: Vec<PlaceUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct PlaceUsage {
    /// Of the device or the archive.
    pub id: String,
    /// The name of the device or the folder of the archive.
    pub name: String,
    pub usage: Usage,
    /// Absent for archives and for devices whose files were never read.
    pub scan: Option<LastScan>,
    /// The first day and the latest ones, at most one for each day.
    pub history: Vec<Space>,
}

/// The service for phones on the network.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Wireless {
    pub state: WirelessState,
    pub phones: Vec<Phone>,
    /// A phone with a valid code waits for an answer.
    pub request: Option<PhoneRequest>,
    pub shared: Option<SharedClipboard>,
    /// Newest first.
    pub exchanges: Vec<Exchanged>,
    /// Where received files go.
    pub folder: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WirelessState {
    #[default]
    Off,
    Starting,
    On {
        /// What the phone needs, such as `https://name:8473`.
        address: String,
        /// Why phones will refuse the connection, although it works here.
        untrusted: Option<String>,
    },
    Problem {
        reason: WirelessProblem,
        /// What the system said, if that helps.
        detail: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum WirelessProblem {
    NoTailscale,
    TailscaleOff,
    /// Certificates are not switched on for this network.
    TailscaleNoCertificates,
    /// Certificates are possible, but this account may not ask for one.
    TailscaleNotAllowed,
    Certificate,
    /// The name does not lead to this computer.
    Name,
    PortTaken,
    Other,
}

/// What a phone may do. Everything needs an action on the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Rights {
    pub send_clipboard: bool,
    pub get_clipboard: bool,
    pub send_files: bool,
    pub get_files: bool,
    /// Files from this phone are taken without a question.
    pub without_asking: bool,
    /// Exchange short texts, tasks and links.
    #[serde(default)]
    pub notes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Phone {
    pub id: String,
    pub name: String,
    pub rights: Rights,
    pub added: i64,
    /// Absent until the phone used its access for the first time.
    pub seen: Option<i64>,
    /// Until when it may do a few fixed things here.
    #[serde(default)]
    pub control: Option<i64>,
    /// Until when it may read how busy this computer is.
    #[serde(default)]
    pub summary: Option<i64>,
}

/// What a phone gets only for a while, and never while it is paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    Actions,
    Summary,
}

/// The screen of a phone in a window here, through a separate receiver.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct MirrorState {
    pub settings: MirrorSettings,
    pub stage: MirrorStage,
    pub sound: MirrorSound,
    /// How many phones may come back without a code.
    pub known: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(default)]
pub struct MirrorSettings {
    /// What phones show in their list.
    pub name: String,
    /// The first of three that follow each other, for TCP and UDP.
    pub port: u16,
    pub full_screen: bool,
    pub rotate: Rotate,
    /// How long phones see it while none is connected. Zero for no limit.
    pub visible_minutes: u16,
}

impl Default for MirrorSettings {
    fn default() -> Self {
        Self {
            name: crate::product::NAME.into(),
            port: 7100,
            full_screen: false,
            rotate: Rotate::None,
            visible_minutes: 10,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum Rotate {
    #[default]
    None,
    Left,
    Right,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum MirrorStage {
    #[default]
    Off,
    Starting,
    /// Phones see it in their list.
    Waiting,
    /// A phone asks for this code.
    Code {
        pin: String,
    },
    Showing {
        phone: String,
    },
    Problem {
        reason: MirrorProblem,
        detail: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum MirrorProblem {
    NoReceiver,
    /// It cannot ask for a code.
    OldReceiver,
    /// Nothing tells the network about it.
    NoAnnouncer,
    PortTaken,
    NoScreen,
    /// A part that decodes pictures or sound is missing.
    Codec,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct MirrorSound {
    /// Percent.
    pub volume: u8,
    pub muted: bool,
    /// Absent for the usual one.
    pub output: Option<String>,
}

impl Default for MirrorSound {
    fn default() -> Self {
        Self {
            volume: 100,
            muted: false,
            output: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct MirrorOutput {
    pub id: String,
    pub name: String,
}

/// What goes on between this computer and phones besides files and the clipboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Handoff {
    /// Newest first. Long texts are cut.
    pub notes: Vec<Memo>,
    /// A phone wants a picture of the screen.
    pub question: Option<ScreenQuestion>,
    /// What phones did here since the service started, newest first.
    pub actions: Vec<Acted>,
    /// The screen is about to be locked.
    pub locking: Option<Locking>,
    /// Why the screen is not locked although it should be.
    pub lock_problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Memo {
    pub id: String,
    pub phone: String,
    pub incoming: bool,
    pub kind: NoteKind,
    pub text: String,
    pub at: i64,
    /// When somebody was done with it.
    pub done: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum NoteKind {
    Text,
    Task,
    Link,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ScreenQuestion {
    pub id: u32,
    pub phone: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Acted {
    pub phone: String,
    pub action: String,
    pub at: i64,
    /// Why it did not work.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Locking {
    /// The name of the device that left.
    pub device: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct PhoneRequest {
    pub request: u32,
    pub name: String,
    /// The network address it comes from.
    pub from: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct SharedClipboard {
    pub until: i64,
    /// One entry that can be fetched once, instead of whatever is copied.
    pub once: bool,
}

/// One delivery of files to or from a phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Exchanged {
    pub id: String,
    pub phone: String,
    pub incoming: bool,
    pub state: ExchangeState,
    pub added: i64,
    /// Nothing more can be fetched or sent after this.
    pub until: i64,
    /// The first few names.
    pub names: Vec<String>,
    pub files: u64,
    pub bytes: u64,
    pub done_files: u64,
    pub done_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ExchangeState {
    /// Files from a phone wait for an answer here, files for a phone wait to be fetched.
    Waiting,
    Accepted,
    /// The receiver has everything, and said so.
    Done,
    Declined,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ReplicaRecord {
    pub id: String,
    pub archive: String,
    pub path: String,
}

/// Care for archives and their second copies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Upkeep {
    pub replicas: Vec<ReplicaRecord>,
    /// By the id of an archive or a second copy.
    pub folders: BTreeMap<String, FolderState>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct FolderState {
    pub task: Option<Task>,
    pub checked: Option<CheckResult>,
    pub synced: Option<SyncResult>,
    /// Waits for a decision. Gone after a restart, because folders change.
    pub plan: Option<PlanSummary>,
    /// Why the last task did not work, written for a person.
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Check,
    Preview,
    Apply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Task {
    pub kind: TaskKind,
    pub files: u64,
    /// Absent while it is not known.
    pub total: Option<u64>,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct CheckResult {
    pub at: i64,
    /// Whether every file was read. Sizes alone prove nothing about contents.
    pub contents: bool,
    pub files: u64,
    pub bytes: u64,
    pub problems: u64,
    pub lost_records: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct SyncResult {
    pub at: i64,
    pub written: u64,
    pub moved_aside: u64,
    /// Left as they were: changed since the preview, doubtful or only in the copy.
    pub left: u64,
    pub failed: u64,
    /// Not reached, because the update ended early.
    pub not_reached: u64,
    pub ended: Option<Ended>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct PlanSummary {
    pub number: u32,
    pub contents: bool,
    pub totals: Totals,
}

/// One file with the reason why it is listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct UpkeepItem {
    pub path: String,
    pub what: What,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum What {
    // Found by a check.
    Missing,
    Damaged,
    Unreadable,
    // Planned by a preview.
    New,
    Changed,
    ReplicaOnly,
    TimestampOnly,
    Unrecorded,
    Uncertain,
    // Left over by an update.
    Stale,
    Kept,
    Failed,
    NotReached,
}

/// What the desktop does not offer although it is wanted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct DesktopState {
    pub no_tray: bool,
    pub no_shortcuts: bool,
    pub no_notifications: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClipboardAccess {
    #[default]
    Starting,
    Full,
    /// The reason is written for a person.
    Unavailable {
        reason: String,
    },
}

/// Where the history is kept right now, whatever the settings ask for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ClipboardStorage {
    #[default]
    Memory,
    Disk,
    /// The settings ask for a file that cannot be used, so only memory holds the history.
    Failed,
}

/// Never holds any content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct ClipboardState {
    pub access: ClipboardAccess,
    pub private: Option<Private>,
    pub entries: u64,
    /// How many of the entries are pinned.
    pub pinned: u64,
    pub storage: ClipboardStorage,
    /// Changes whenever a list of entries would look different.
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Private {
    /// Unix milliseconds. Absent if it stays on until somebody turns it off.
    pub until: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Started {
    Queued {
        job: i64,
    },
    /// The archive has everything the last scan found.
    NothingNew,
    /// Unfinished imports already cover all of it.
    AlreadyQueued,
    /// Nothing new was found, but the device could not be read completely.
    ScanIncomplete,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Imports {
    pub archives: Vec<ArchiveRecord>,
    /// Whether the folder that is used now can be read.
    pub reachable: bool,
    /// The most recent imports, newest first.
    pub jobs: Vec<JobSummary>,
    /// Keyed by device identifier.
    pub media: BTreeMap<String, DeviceMedia>,
    pub active: Vec<Active>,
    /// Changes whenever browsing would show something else.
    pub catalog: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct DeviceMedia {
    /// Files found so far while a scan runs.
    pub scanning: Option<u64>,
    /// Why the device's files could not be listed the last time.
    pub problem: Option<String>,
    pub library: Option<Library>,
}

/// The file an import copies right now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Active {
    pub job: i64,
    pub path: String,
    pub size: u64,
    pub copied: u64,
    pub bytes_per_second: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(export))]
pub struct Health {
    pub version: String,
    pub uptime_seconds: u64,
    pub simulated: bool,
    pub bus: Bus,
    pub connected: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_is_stable() {
        let call = Call {
            id: 7,
            request: Request::RequestTrust { udid: "u".into() },
        };
        let text = r#"{"id":7,"method":"request_trust","params":{"udid":"u"}}"#;
        assert_eq!(serde_json::to_string(&call).unwrap(), text);
        assert_eq!(serde_json::from_str::<Call>(text).unwrap(), call);
        assert_eq!(
            serde_json::from_str::<Call>(r#"{"id":1,"method":"health"}"#)
                .unwrap()
                .request,
            Request::Health
        );
    }
}
