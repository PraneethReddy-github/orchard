//! Shows the screen of a phone with UxPlay, a separate program that is only started here.
//!
//! The phone begins with its own Screen Mirroring. Without a code that somebody types on the
//! phone, nothing gets through, and a receiver that cannot ask for one stays off.

use std::ffi::OsString;
use std::fs::{DirBuilder, OpenOptions};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use orchard_core::protocol::{
    ErrorCode, Failure, MirrorOutput, MirrorProblem, MirrorSettings, MirrorSound, MirrorStage,
    MirrorState, Rotate,
};
use orchard_core::store::{Store, StoreError};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

use crate::hub::{Hub, lock, storage};

const KEY: &str = "mirror";
const TICK: Duration = Duration::from_secs(2);
/// The first start takes long, because GStreamer looks at all its parts.
const READY: Duration = Duration::from_secs(60);
const END: Duration = Duration::from_secs(4);
/// A receiver that ends this often in a row does not work here.
const TRIES: u32 = 3;
const PORTS: u16 = 3;

pub struct Mirror {
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    /// Holds the key of the receiver and the list of phones that typed a code.
    folder: PathBuf,
    /// UxPlay, by name or by path.
    receiver: PathBuf,
    /// Where the program listens that announces this computer in the network.
    announcer: PathBuf,
    /// Whether it should run, and a number that changes when it has to start again.
    wanted: watch::Sender<(bool, u32)>,
}

struct Problem(MirrorProblem, Option<String>);

/// What the receiver says that matters here.
#[derive(Debug, PartialEq, Eq)]
enum Said {
    Listening,
    Pin(String),
    Asking(String),
    Streaming,
    Gone,
    WrongPin,
    Trouble(String),
}

fn heard(line: &str) -> Option<Said> {
    let between = |from: &str, to: &str| {
        let rest = line.split_once(from)?.1;
        Some(rest.split_once(to)?.0.to_owned())
    };
    if let Some(pin) = between("ENTER PIN = \"", "\"") {
        return Some(Said::Pin(pin));
    }
    if let Some(rest) = line.split_once("connection request from ") {
        // The name can hold anything, also brackets.
        let name = rest.1.rsplit_once(" with deviceID")?.0;
        let name = name.rsplit_once(" (").map_or(name, |(name, _)| name);
        return Some(Said::Asking(name.to_owned()));
    }
    let has = |text: &str| line.contains(text);
    if has("Initialized server socket") {
        Some(Said::Listening)
    // The second one is all that comes when a phone sends only sound.
    } else if has("Begin streaming to GStreamer") || has("raop_rtp starting audio") {
        Some(Said::Streaming)
    } else if has("Client Authentication Failure") {
        Some(Said::WrongPin)
    } else if has("lost connection with client") || line.trim() == "Open connections: 0" {
        Some(Said::Gone)
    } else if has("GStreamer error") || has("is missing, cannot") || has("Error initializing") {
        Some(Said::Trouble(line.trim().to_owned()))
    } else {
        None
    }
}

/// The first version that keeps a list of the phones that may come back.
fn is_new_enough(said: &str) -> bool {
    let version = said.split_whitespace().find_map(|word| {
        let (major, rest) = word.trim_end_matches([';', ':', ',']).split_once('.')?;
        let minor = rest.split(['.', '-']).next()?;
        Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
    });
    version.is_some_and(|version| version >= (1, 68))
}

impl Mirror {
    pub fn new(
        hub: Arc<Hub>,
        store: Arc<Mutex<Store>>,
        folder: PathBuf,
        receiver: PathBuf,
        announcer: PathBuf,
    ) -> Result<Arc<Self>, StoreError> {
        let settings = lock(&store).value(KEY)?.unwrap_or_default();
        let mirror = Arc::new(Self {
            hub,
            store,
            folder,
            receiver,
            announcer,
            wanted: watch::channel((false, 0)).0,
        });
        let known = mirror.known();
        mirror.change(|state| {
            state.settings = settings;
            state.known = known;
        });
        Ok(mirror)
    }

    fn change<T>(&self, change: impl FnOnce(&mut MirrorState) -> T) -> T {
        self.hub.change_mirror(change)
    }

    fn state(&self) -> MirrorState {
        self.hub.snapshot().mirror
    }

    /// Never kept: after a restart of the service nothing is visible until somebody wants it.
    pub fn switch(&self, on: bool) {
        self.wanted.send_modify(|(wanted, run)| {
            *wanted = on;
            *run += 1;
        });
    }

    pub fn save(&self, settings: MirrorSettings) -> Result<(), Failure> {
        let name = settings.name.trim();
        // The receiver takes a name as one argument, and it is shown on phones.
        let is_bad = name.is_empty() || name.len() > 60 || name.chars().any(char::is_control);
        if is_bad || name.starts_with('-') {
            return Err(refused("Give it a name of up to 60 letters."));
        }
        if !(1024..=u16::MAX - PORTS).contains(&settings.port) {
            return Err(refused("Choose a port from 1024 to 65532."));
        }
        let settings = MirrorSettings {
            name: name.into(),
            ..settings
        };
        lock(&self.store)
            .set_value(KEY, &settings)
            .map_err(storage)?;
        let has_changed = self.change(|state| {
            let same_start = MirrorSettings {
                visible_minutes: settings.visible_minutes,
                ..state.settings.clone()
            };
            let has_changed = same_start != settings;
            state.settings = settings;
            has_changed
        });
        if has_changed && self.wanted.borrow().0 {
            self.switch(true);
        }
        Ok(())
    }

    pub fn set_sound(&self, sound: MirrorSound) -> Result<(), Failure> {
        if sound.volume > 100 {
            return Err(refused("The volume goes from 0 to 100."));
        }
        self.change(|state| state.sound = sound);
        Ok(())
    }

    /// Every phone needs a code again.
    pub fn forget(&self) -> Result<(), Failure> {
        for name in ["phones", "key"] {
            match std::fs::remove_file(self.folder.join(name)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(refused(&format!("They could not be forgotten: {error}.")));
                }
                _ => {}
            }
        }
        self.change(|state| state.known = 0);
        if self.wanted.borrow().0 {
            self.switch(true);
        }
        Ok(())
    }

    fn known(&self) -> u32 {
        let list = std::fs::read_to_string(self.folder.join("phones")).unwrap_or_default();
        let count = list.lines().filter(|line| !line.trim().is_empty()).count();
        count.try_into().unwrap_or(u32::MAX)
    }

    fn show(&self, stage: MirrorStage) {
        self.change(|state| state.stage = stage);
    }

    /// Runs until the service ends.
    pub async fn run(self: Arc<Self>) {
        let mut wanted = self.wanted.subscribe();
        let mut tries = 0;
        loop {
            let now = *wanted.borrow_and_update();
            if !now.0 {
                tries = 0;
                // A problem stays readable until the next try.
                if !matches!(self.state().stage, MirrorStage::Problem { .. }) {
                    self.show(MirrorStage::Off);
                }
                if wanted.changed().await.is_err() {
                    return;
                }
                continue;
            }
            self.show(MirrorStage::Starting);
            let began = Instant::now();
            let ended = match self.start().await {
                Ok((mut child, lines)) => {
                    let ended = self.follow(&child, lines, &mut wanted).await;
                    stop(&mut child).await;
                    ended
                }
                Err(problem) => Err(problem),
            };
            match ended {
                // Somebody wants something else, or it begins anew after sleep.
                Ok(()) => tries = 0,
                Err(Problem(MirrorProblem::Ended, detail)) => {
                    tries = if began.elapsed() > READY {
                        1
                    } else {
                        tries + 1
                    };
                    if tries >= TRIES {
                        self.give_up(now.1, MirrorProblem::Ended, detail);
                    } else {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
                Err(Problem(reason, detail)) => self.give_up(now.1, reason, detail),
            }
        }
    }

    /// Unless somebody asked for something else meanwhile.
    fn give_up(&self, run: u32, reason: MirrorProblem, detail: Option<String>) {
        tracing::info!(?reason, "the screen of a phone cannot be shown");
        self.show(MirrorStage::Problem { reason, detail });
        self.wanted
            .send_modify(|(wanted, now)| *wanted &= *now != run);
    }

    async fn start(&self) -> Result<(Child, mpsc::Receiver<String>), Problem> {
        let mut version = Command::new(&self.receiver);
        version.arg("-v").stdin(Stdio::null()).kill_on_drop(true);
        let answer = tokio::time::timeout(Duration::from_secs(10), version.output()).await;
        let answer = match answer {
            Ok(Ok(answer)) => String::from_utf8_lossy(&answer.stdout).into_owned(),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Problem(MirrorProblem::NoReceiver, None));
            }
            Ok(Err(error)) => return Err(Problem(MirrorProblem::Ended, Some(error.to_string()))),
            Err(_) => return Err(Problem(MirrorProblem::Ended, None)),
        };
        // Older ones let phones in without a code.
        if !is_new_enough(&answer) {
            return Err(Problem(MirrorProblem::OldReceiver, None));
        }
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err(Problem(MirrorProblem::NoScreen, None));
        }
        if tokio::net::UnixStream::connect(&self.announcer)
            .await
            .is_err()
        {
            return Err(Problem(MirrorProblem::NoAnnouncer, None));
        }
        let settings = self.state().settings;
        let taken: Vec<String> = (settings.port..settings.port + PORTS)
            .filter(|port| {
                let place = (Ipv4Addr::UNSPECIFIED, *port);
                TcpListener::bind(place).is_err() || UdpSocket::bind(place).is_err()
            })
            .map(|port| port.to_string())
            .collect();
        if !taken.is_empty() {
            return Err(Problem(MirrorProblem::PortTaken, Some(taken.join(", "))));
        }
        let failed = |error: std::io::Error| Problem(MirrorProblem::Ended, Some(error.to_string()));
        self.prepare().map_err(failed)?;
        // It must not outlive this service, and it only writes to a pipe line by line if told.
        let mut command = Command::new("setpriv");
        command.args(["--pdeathsig", "TERM", "stdbuf", "-oL", "-eL"]);
        command.arg(&self.receiver).args(self.arguments(&settings));
        // The person's own options could switch the code off.
        command.env("UXPLAYRC", self.folder.join("options"));
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let (tell, lines) = mpsc::channel(64);
        if let Some(output) = child.stdout.take() {
            tokio::spawn(read(output, tell.clone()));
        }
        if let Some(errors) = child.stderr.take() {
            tokio::spawn(read(errors, tell));
        }
        Ok((child, lines))
    }

    fn arguments(&self, settings: &MirrorSettings) -> Vec<OsString> {
        let mut arguments: Vec<OsString> = vec!["-n".into(), (&settings.name).into(), "-nh".into()];
        // A new code for each new phone, and only those that typed one come back.
        arguments.extend([
            "-pin".into(),
            "-reg".into(),
            self.folder.join("phones").into(),
        ]);
        arguments.extend(["-key".into(), self.folder.join("key").into()]);
        arguments.extend(["-p".into(), settings.port.to_string().into()]);
        // Its sound can then be found and moved by the number of its process.
        arguments.extend(["-as".into(), "pulsesink".into()]);
        if settings.full_screen {
            arguments.push("-fs".into());
        }
        match settings.rotate {
            Rotate::None => {}
            Rotate::Left => arguments.extend(["-r".into(), "L".into()]),
            Rotate::Right => arguments.extend(["-r".into(), "R".into()]),
        }
        arguments
    }

    fn prepare(&self) -> std::io::Result<()> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.folder)?;
        // Made here first, so that nobody else can read the key.
        for name in ["options", "phones"] {
            let mut file = OpenOptions::new();
            file.append(true).create(true).mode(0o600);
            file.open(self.folder.join(name))?;
        }
        Ok(())
    }

    /// Returns when it has to start again or stop. An error if it ended by itself.
    async fn follow(
        &self,
        child: &Child,
        mut lines: mpsc::Receiver<String>,
        wanted: &mut watch::Receiver<(bool, u32)>,
    ) -> Result<(), Problem> {
        let pid = child.id();
        let began = Instant::now();
        let mut idle = Instant::now();
        let mut is_ready = false;
        let mut phone = String::new();
        let mut trouble = None;
        let applied = Arc::<tokio::sync::Mutex<_>>::default();
        let mut before = (Instant::now(), SystemTime::now());
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = wanted.changed() => return Ok(()),
                line = lines.recv() => {
                    let Some(line) = line else {
                        return Err(Problem(MirrorProblem::Ended, trouble));
                    };
                    match heard(&line) {
                        Some(Said::Listening) => {
                            is_ready = true;
                            idle = Instant::now();
                            self.show(MirrorStage::Waiting);
                        }
                        Some(Said::Pin(pin)) => {
                            idle = Instant::now();
                            self.show(MirrorStage::Code { pin });
                        }
                        Some(Said::Asking(name)) => phone = name,
                        Some(Said::Streaming) => {
                            let phone = phone.clone();
                            let known = self.known();
                            self.change(|state| {
                                state.stage = MirrorStage::Showing { phone };
                                state.known = known;
                            });
                        }
                        Some(Said::Gone | Said::WrongPin) => {
                            idle = Instant::now();
                            self.show(MirrorStage::Waiting);
                        }
                        Some(Said::Trouble(text)) => {
                            if text.contains("is missing, cannot") {
                                return Err(Problem(MirrorProblem::Codec, Some(text)));
                            }
                            trouble = Some(text);
                        }
                        None => {}
                    }
                }
                _ = ticks.tick() => {
                    if !is_ready && began.elapsed() > READY {
                        return Err(Problem(MirrorProblem::Ended, trouble));
                    }
                    let state = self.state();
                    match state.stage {
                        MirrorStage::Showing { .. } => {
                            idle = Instant::now();
                            // The sound system may take its time. Nothing else waits for it.
                            if let (Some(pid), Ok(mut applied)) =
                                (pid, applied.clone().try_lock_owned())
                            {
                                tokio::spawn(async move {
                                    apply(pid, &state.sound, &mut applied).await
                                });
                            }
                        }
                        // Nobody types a code for that long.
                        MirrorStage::Code { .. } if idle.elapsed() > READY * 2 => {
                            self.show(MirrorStage::Waiting);
                        }
                        _ => {}
                    }
                    let visible = u64::from(state.settings.visible_minutes) * 60;
                    if visible > 0 && idle.elapsed().as_secs() >= visible {
                        self.wanted.send_modify(|(wanted, _)| *wanted = false);
                        continue;
                    }
                    // The clock went on without this program, so the computer slept, and the
                    // network has forgotten about the receiver.
                    let now = (Instant::now(), SystemTime::now());
                    let passed = now.1.duration_since(before.1).unwrap_or_default();
                    let slept = passed.saturating_sub(now.0 - before.0) > Duration::from_secs(20);
                    before = now;
                    if slept {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Where its sound can go.
    pub async fn outputs(&self) -> Result<Vec<MirrorOutput>, Failure> {
        #[derive(Deserialize)]
        struct Sink {
            name: String,
            description: String,
        }
        let sinks: Vec<Sink> = pactl(&["--format=json", "list", "sinks"])
            .await
            .and_then(|text| serde_json::from_str(&text).ok())
            .ok_or_else(|| refused("The program pactl did not list any outputs."))?;
        let output = |sink: Sink| MirrorOutput {
            id: sink.name,
            name: sink.description,
        };
        Ok(sinks.into_iter().map(output).collect())
    }
}

async fn read(from: impl AsyncRead + Unpin, tell: mpsc::Sender<String>) {
    let mut lines = BufReader::new(from).lines();
    // What is no text is skipped, and the pipe is emptied in any case.
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if tell.send(line).await.is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {}
            Err(_) => return,
        }
    }
}

/// Only the process that was started here.
async fn stop(child: &mut Child) {
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok())
        && let Some(pid) = rustix::process::Pid::from_raw(pid)
    {
        // It says goodbye to the network then.
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    if tokio::time::timeout(END, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

async fn pactl(arguments: &[&str]) -> Option<String> {
    let mut command = Command::new("pactl");
    command.args(arguments).env("LC_ALL", "C.UTF-8");
    command.stdin(Stdio::null()).kill_on_drop(true);
    let answer = tokio::time::timeout(Duration::from_secs(5), command.output()).await;
    let answer = answer.ok()?.ok()?;
    answer
        .status
        .success()
        .then(|| String::from_utf8_lossy(&answer.stdout).into_owned())
}

/// Changes the sound of one process, once for each stream and wish.
async fn apply(
    pid: u32,
    sound: &MirrorSound,
    applied: &mut Option<(u32, MirrorSound)>,
) -> Option<()> {
    let streams = pactl(&["--format=json", "list", "sink-inputs"]).await?;
    let stream = stream_of(&streams, pid)?;
    if applied.as_ref() == Some(&(stream, sound.clone())) {
        return Some(());
    }
    let index = stream.to_string();
    let volume = format!("{}%", sound.volume);
    pactl(&["set-sink-input-volume", &index, &volume]).await?;
    let mute = if sound.muted { "1" } else { "0" };
    pactl(&["set-sink-input-mute", &index, mute]).await?;
    let was_moved = applied
        .as_ref()
        .is_some_and(|(_, sound)| sound.output.is_some());
    let usual = was_moved.then_some("@DEFAULT_SINK@");
    if let Some(output) = sound.output.as_deref().or(usual) {
        pactl(&["move-sink-input", &index, output]).await?;
    }
    *applied = Some((stream, sound.clone()));
    Some(())
}

fn stream_of(streams: &str, pid: u32) -> Option<u32> {
    let streams: serde_json::Value = serde_json::from_str(streams).ok()?;
    let pid = pid.to_string();
    let own = streams.as_array()?.iter().find(|stream| {
        let owner = &stream["properties"]["application.process.id"];
        owner.as_str() == Some(pid.as_str())
    })?;
    own["index"].as_u64()?.try_into().ok()
}

fn refused(message: &str) -> Failure {
    Failure {
        code: ErrorCode::BadRequest,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_receiver_is_understood() {
        for (line, said) in [
            (
                "*** CLIENT MUST NOW ENTER PIN = \"0427\" AS AIRPLAY PASSWORD",
                Some(Said::Pin("0427".into())),
            ),
            (
                "connection request from Mara’s (old) iPhone (iPhone15,2) with deviceID = AA:BB",
                Some(Said::Asking("Mara’s (old) iPhone".into())),
            ),
            ("Initialized server socket(s)", Some(Said::Listening)),
            ("Open connections: 0", Some(Said::Gone)),
            ("Open connections: 10", None),
            (
                "Begin streaming to GStreamer video pipeline",
                Some(Said::Streaming),
            ),
            ("public key storage (for persistence) is in /a", None),
        ] {
            assert_eq!(heard(line), said, "{line}");
        }
    }

    #[test]
    fn a_receiver_that_cannot_ask_for_a_code_is_refused() {
        for (text, fits) in [
            ("UxPlay version 1.71; for help, use option \"-h\"", true),
            ("UxPlay version 1.68.3", true),
            ("UxPlay version 1.67; for help", false),
            ("UxPlay version 2.0", true),
            ("something else", false),
        ] {
            assert_eq!(is_new_enough(text), fits, "{text}");
        }
    }

    #[test]
    fn only_the_own_stream_is_changed() {
        let streams = r#"[
            {"index": 7, "properties": {"application.process.id": "41"}},
            {"index": 9, "properties": {"application.process.id": "42"}},
            {"index": 10, "properties": {}}
        ]"#;
        assert_eq!(stream_of(streams, 42), Some(9));
        assert_eq!(stream_of(streams, 4), None);
        assert_eq!(stream_of("nothing", 42), None);
    }
}
