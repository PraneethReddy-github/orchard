//! The few fixed things that a phone may do on this computer while somebody here allows it.
//!
//! No text from a phone gets here, only one of the actions that the gateway knows.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screenshot::Screenshot;
use ashpd::desktop::{CreateSessionOptions, ResponseError, Session};
use ashpd::zbus;
use orchard_core::product;
use orchard_core::protocol::{Acted, ErrorCode, Failure, ScreenQuestion};
use orchard_gateway::{Action, BackendError};
use tokio::sync::oneshot;

use crate::hub::{Hub, lock, now};
use crate::screen;

/// How long somebody has for an answer at the computer. The phone waits about a minute.
const PATIENCE: Duration = Duration::from_secs(45);
const SHORT: Duration = Duration::from_secs(5);
const SHOWN: usize = 20;
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PLAYERS: &str = "org.mpris.MediaPlayer2.";
// Every program that shows slides or pages knows these two keys.
const PAGE_UP: i32 = 0xff55;
const PAGE_DOWN: i32 = 0xff56;

pub struct Controls {
    hub: Arc<Hub>,
    /// Takes the arguments of `wpctl`.
    mixer: PathBuf,
    asking: Mutex<Option<(u32, String, oneshot::Sender<bool>)>>,
    asked: AtomicU32,
    /// Permission to press keys. The desktop shows that it is in use.
    keys: tokio::sync::Mutex<Option<(RemoteDesktop, Session<RemoteDesktop>)>>,
}

/// Takes the question away again.
struct Asked<'a>(&'a Controls, u32);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        lock(&self.0.asking).take_if(|(asked, _, _)| *asked == self.1);
        self.0.show_question();
    }
}

fn refused(message: &'static str) -> BackendError {
    BackendError::Refused(message)
}

impl Controls {
    pub fn new(hub: Arc<Hub>, mixer: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            hub,
            mixer,
            asking: Mutex::default(),
            asked: AtomicU32::default(),
            keys: tokio::sync::Mutex::default(),
        })
    }

    /// Whoever sits at a locked computer has not seen what a phone does.
    pub async fn check_unlocked(&self) -> Result<(), BackendError> {
        match screen::is_locked().await {
            Some(false) => Ok(()),
            Some(true) => Err(refused("The computer is locked.")),
            None => Err(refused(
                "This desktop does not say whether it is locked, so nothing can be controlled.",
            )),
        }
    }

    /// Everything but pictures of the screen. `may` is asked again after a wait.
    pub async fn act(
        &self,
        action: Action,
        may: &(dyn Fn() -> bool + Sync),
    ) -> Result<&'static str, BackendError> {
        match action {
            Action::Play => play("Play", "Playing.").await,
            Action::Pause => play("Pause", "Paused.").await,
            Action::NextTrack => play("Next", "Next track.").await,
            Action::PreviousTrack => play("Previous", "Previous track.").await,
            Action::Louder => {
                self.mix(&["set-volume", "-l", "1.0"], "5%+", "Louder.")
                    .await
            }
            Action::Quieter => self.mix(&["set-volume"], "5%-", "Quieter.").await,
            Action::Mute => self.mix(&["set-mute"], "toggle", "Sound switched.").await,
            Action::NextSlide => self.press(PAGE_DOWN, may).await.map(|()| "Next slide."),
            Action::PreviousSlide => self.press(PAGE_UP, may).await.map(|()| "Previous slide."),
            Action::Screenshot => Err(BackendError::Failed),
        }
    }

    async fn mix(
        &self,
        first: &[&str],
        last: &str,
        said: &'static str,
    ) -> Result<&'static str, BackendError> {
        let status = tokio::process::Command::new(&self.mixer)
            .args(first)
            .args(["@DEFAULT_AUDIO_SINK@", last])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        match tokio::time::timeout(SHORT, status).await {
            Ok(Ok(status)) if status.success() => Ok(said),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Err(refused(
                "The computer needs PipeWire with the program wpctl for this.",
            )),
            _ => Err(refused("The volume could not be changed.")),
        }
    }

    async fn press(&self, key: i32, may: &(dyn Fn() -> bool + Sync)) -> Result<(), BackendError> {
        // Whatever comes while somebody is asked would be pressed late and all at once.
        let Ok(mut keys) = self.keys.try_lock() else {
            return Err(refused("The computer waits for an answer there."));
        };
        if keys.is_none() {
            *keys = Some(open_keys().await?);
        }
        // Whoever was asked may have taken the permission away meanwhile.
        if !may() {
            close_keys(keys.take()).await;
            return Err(refused("This was not allowed any more."));
        }
        let Some((portal, session)) = &*keys else {
            return Err(BackendError::Failed);
        };
        let press = async {
            for state in [KeyState::Pressed, KeyState::Released] {
                portal
                    .notify_keyboard_keysym(session, key, state, Default::default())
                    .await?;
            }
            Ok::<_, ashpd::Error>(())
        };
        if matches!(tokio::time::timeout(SHORT, press).await, Ok(Ok(()))) {
            return Ok(());
        }
        // Somebody may have ended it with the desktop's own switch.
        close_keys(keys.take()).await;
        Err(refused(
            "The computer does not take keys any more. Try again to ask there.",
        ))
    }

    /// Gives back the permission to press keys.
    pub async fn rest(&self) {
        close_keys(self.keys.lock().await.take()).await;
    }

    /// Asks the person here every time, whatever the desktop itself asks.
    pub async fn screenshot(&self, phone: &str) -> Result<PathBuf, BackendError> {
        let (answer, answered) = oneshot::channel();
        let id = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut asking = lock(&self.asking);
            if asking.is_some() {
                return Err(refused("Another picture is being asked for."));
            }
            *asking = Some((id, phone.to_owned(), answer));
        }
        // Also when the phone hangs up, which ends this function where it waits.
        let asked = Asked(self, id);
        self.show_question();
        let answered = tokio::time::timeout(PATIENCE, answered).await;
        drop(asked);
        match answered {
            Ok(Ok(true)) => {}
            Ok(_) => return Err(refused("This was refused at the computer.")),
            Err(_) => return Err(refused("Nobody answered at the computer.")),
        }
        self.check_unlocked().await?;
        // Orchard's own question must not be in the picture.
        tokio::time::sleep(Duration::from_millis(700)).await;
        register().await;
        let take = async {
            let request = Screenshot::request().interactive(false).modal(false);
            request.send().await?.response()
        };
        let taken = match tokio::time::timeout(PATIENCE, take).await {
            Ok(Ok(taken)) => taken,
            Ok(Err(ashpd::Error::Response(ResponseError::Cancelled))) => {
                return Err(refused("The desktop did not allow the picture."));
            }
            Ok(Err(error)) => {
                tracing::info!(%error, "no picture of the screen");
                return Err(refused("This desktop does not give out pictures."));
            }
            Err(_) => return Err(refused("The desktop did not answer.")),
        };
        path_of(taken.uri().as_str()).ok_or(BackendError::Failed)
    }

    fn show_question(&self) {
        let asking = lock(&self.asking);
        let question = asking.as_ref().map(|(id, phone, _)| ScreenQuestion {
            id: *id,
            phone: phone.clone(),
        });
        self.hub
            .change_handoff(|handoff| handoff.question = question);
    }

    pub fn answer(&self, id: u32, accept: bool) -> Result<(), Failure> {
        let asking = lock(&self.asking).take_if(|(asked, _, _)| *asked == id);
        let is_heard = asking.is_some_and(|(_, _, answer)| answer.send(accept).is_ok());
        self.show_question();
        is_heard.then_some(()).ok_or_else(|| Failure {
            code: ErrorCode::BadRequest,
            message: "The phone stopped waiting. Start again on it.".into(),
        })
    }

    /// This phone may do nothing any more, so its question is answered.
    pub fn refuse(&self, phone: &str) {
        lock(&self.asking).take_if(|(_, asking, _)| asking == phone);
        self.show_question();
    }

    /// For the list of what phones did. It is only kept until the service ends.
    pub fn note(&self, phone: &str, action: Action, done: &Result<String, BackendError>) {
        let problem = match done {
            Ok(_) => None,
            Err(BackendError::Refused(why)) => Some((*why).to_owned()),
            Err(_) => Some("The computer ran into a problem.".into()),
        };
        self.hub.change_handoff(|handoff| {
            let acted = Acted {
                phone: phone.into(),
                action: action.name().into(),
                at: now(),
                problem,
            };
            handoff.actions.insert(0, acted);
            handoff.actions.truncate(SHOWN);
        });
    }
}

/// The desktop shows this name in its questions. It refuses to hear it twice.
async fn register() {
    if let Ok(id) = product::APP_ID.parse() {
        let _ = ashpd::register_host_app(id).await;
    }
}

type Keys = (RemoteDesktop, Session<RemoteDesktop>);

async fn open_keys() -> Result<Keys, BackendError> {
    register().await;
    let open = async {
        let portal = RemoteDesktop::new().await?;
        let session = portal
            .create_session(CreateSessionOptions::default())
            .await?;
        Ok::<_, ashpd::Error>((portal, session))
    };
    let none = refused("This desktop does not let Orchard press keys.");
    let Ok(Ok((portal, session))) = tokio::time::timeout(SHORT, open).await else {
        return Err(none);
    };
    let ask = async {
        let keyboard = SelectDevicesOptions::default().set_devices(DeviceType::KEYBOARD);
        let request = portal.select_devices(&session, keyboard).await?;
        request.response()?;
        let request = portal.start(&session, None, Default::default()).await?;
        request.response()
    };
    match tokio::time::timeout(PATIENCE, ask).await {
        Ok(Ok(given)) if given.devices().contains(DeviceType::KEYBOARD) => Ok((portal, session)),
        answer => {
            close_keys(Some((portal, session))).await;
            Err(match answer {
                Ok(Ok(_)) | Ok(Err(ashpd::Error::Response(ResponseError::Cancelled))) => {
                    refused("This was refused at the computer.")
                }
                Ok(Err(_)) => none,
                Err(_) => refused("Nobody answered at the computer."),
            })
        }
    }
}

async fn close_keys(keys: Option<Keys>) {
    if let Some((_, session)) = keys {
        let _ = tokio::time::timeout(SHORT, session.close()).await;
    }
}

/// Tells the player that plays, or else one that is paused, or else any.
async fn play(method: &str, said: &'static str) -> Result<&'static str, BackendError> {
    let tell = async {
        let bus = zbus::Connection::session().await?;
        let names = zbus::fdo::DBusProxy::new(&bus).await?.list_names().await?;
        let mut best: Option<(u8, zbus::Proxy<'_>)> = None;
        for name in names.iter().filter(|name| name.starts_with(PLAYERS)) {
            let path = "/org/mpris/MediaPlayer2";
            let player = zbus::Proxy::new(&bus, name.to_string(), path, PLAYER).await?;
            let rank = match player.get_property::<String>("PlaybackStatus").await {
                Ok(status) if status == "Playing" => 2,
                Ok(status) if status == "Paused" => 1,
                Ok(_) => 0,
                Err(_) => continue,
            };
            if best.as_ref().is_none_or(|(other, _)| rank > *other) {
                best = Some((rank, player));
            }
        }
        match best {
            Some((_, player)) => player.call_method(method, &()).await.map(|_| true),
            None => Ok(false),
        }
    };
    match tokio::time::timeout(SHORT, tell).await {
        Ok(Ok(true)) => Ok(said),
        Ok(Ok(false)) => Err(refused("Nothing plays music or videos on the computer.")),
        _ => Err(refused("The player did not do that.")),
    }
}

/// Of a `file:` address of this computer.
fn path_of(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = uri.strip_prefix("file://")?;
    let mut bytes = rest.bytes();
    let mut path = Vec::new();
    while let Some(byte) = bytes.next() {
        path.push(if byte == b'%' {
            let digits = [bytes.next()?, bytes.next()?];
            u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?
        } else {
            byte
        });
    }
    let path = PathBuf::from(std::ffi::OsString::from_vec(path));
    path.is_absolute().then_some(path)
}

/// A few lines about this computer that name no program, file or person.
pub fn summary(proc: &Path, power: &Path, home: &Path) -> Vec<String> {
    let read = |path: PathBuf| std::fs::read_to_string(path).ok();
    let mut lines = Vec::new();
    if let Some(load) = read(proc.join("loadavg"))
        && let Some(load) = load.split(' ').next()
    {
        let count = std::thread::available_parallelism().map_or(1, usize::from);
        lines.push(format!("Load: {load} on {count} processors"));
    }
    if let Some(memory) = read(proc.join("meminfo")) {
        let kilobytes = |name: &str| -> Option<f64> {
            let line = memory.lines().find_map(|line| line.strip_prefix(name))?;
            line.trim().trim_end_matches(" kB").parse().ok()
        };
        if let (Some(all), Some(free)) = (kilobytes("MemTotal:"), kilobytes("MemAvailable:")) {
            let used = (all - free) / 1e6;
            lines.push(format!("Memory: {used:.1} of {:.1} GB used", all / 1e6));
        }
    }
    if let Ok(disk) = rustix::fs::statvfs(home) {
        let gigabytes = |blocks: u64| blocks as f64 * disk.f_frsize as f64 / 1e9;
        let (free, all) = (gigabytes(disk.f_bavail), gigabytes(disk.f_blocks));
        lines.push(format!("Home folder: {free:.0} of {all:.0} GB free"));
    }
    let supplies = std::fs::read_dir(power).into_iter().flatten().flatten();
    let mut batteries: Vec<_> = supplies.map(|entry| entry.path()).collect();
    batteries.sort();
    // A wireless mouse has a battery, too.
    let battery = batteries.into_iter().find(|path| {
        let is = |name: &str, what: &str| read(path.join(name)).is_some_and(|t| t.trim() == what);
        is("type", "Battery") && !is("scope", "Device")
    });
    if let Some(battery) = battery
        && let Some(charge) = read(battery.join("capacity"))
    {
        let state = read(battery.join("status")).unwrap_or_default();
        let state = state.trim().to_lowercase();
        lines.push(format!("Battery: {} %, {state}", charge.trim()));
    }
    if let Some(up) = read(proc.join("uptime"))
        && let Some(seconds) = up.split('.').next().and_then(|s| s.parse::<u64>().ok())
    {
        let (days, hours) = (seconds / 86_400, seconds / 3600 % 24);
        lines.push(format!(
            "Running for: {days} d {hours} h {} min",
            seconds / 60 % 60
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_file_of_this_computer_has_a_path() {
        let path = path_of("file:///home/a/Screen%20shot%C3%A9.png").unwrap();
        assert_eq!(path, Path::new("/home/a/Screen shoté.png"));
        for bad in [
            "https://a/b",
            "file://host/b",
            "file:///a%2",
            "file:///a%zz",
        ] {
            assert_eq!(path_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_summary_is_read_from_the_system() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("loadavg", "0.52 0.58 0.59 1/1000 12345\n");
        write("uptime", "93784.12 1000.00\n");
        write(
            "meminfo",
            "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:   10000000 kB\n",
        );
        write("power/AC/type", "Mains\n");
        write("power/BAT0/type", "Battery\n");
        write("power/BAT0/capacity", "81\n");
        write("power/BAT0/status", "Charging\n");
        write("power/A/type", "Battery\n");
        write("power/A/scope", "Device\n");
        let lines = summary(dir.path(), &dir.path().join("power"), dir.path());
        assert!(lines[0].starts_with("Load: 0.52 on "), "{lines:?}");
        assert_eq!(lines[1], "Memory: 6.0 of 16.0 GB used");
        assert!(lines[2].starts_with("Home folder: "), "{lines:?}");
        assert_eq!(lines[3], "Battery: 81 %, charging");
        assert_eq!(lines[4], "Running for: 1 d 2 h 3 min");
        // A computer that says nothing is no failure.
        let nothing = dir.path().join("none");
        assert_eq!(summary(&nothing, &nothing, &nothing), [""; 0]);
    }
}
