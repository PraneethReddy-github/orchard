//! Runs add-ons. Each run gets an empty world of its own: the programs of this computer, its own
//! folder, and nothing else unless somebody allowed it.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use orchard_core::extend::{Event, Manifest, Permission};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

const MOST_OUTPUT: u64 = 64 * 1024;
const LONGEST_ANSWER: usize = 300;

/// Copies an add-on that was read before to its place. Another version of it goes away.
pub fn install(from: &Path, files: &[PathBuf], id: &str, addons: &Path) -> std::io::Result<()> {
    let private = |path: &Path| {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    };
    private(addons)?;
    let new = addons.join(format!(".new-{}", uuid::Uuid::new_v4()));
    let copy = || {
        for path in files {
            let to = new.join(path);
            private(to.parent().unwrap_or(&new))?;
            std::fs::copy(from.join(path), to)?;
        }
        let place = addons.join(id);
        let old = addons.join(format!(".old-{}", uuid::Uuid::new_v4()));
        let had_one = place.exists();
        if had_one {
            std::fs::rename(&place, &old)?;
        }
        std::fs::rename(&new, &place)?;
        if had_one {
            std::fs::remove_dir_all(&old)?;
        }
        Ok(())
    };
    let result = copy();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&new);
    }
    result
}

pub struct Run<'a> {
    pub manifest: &'a Manifest,
    pub folder: &'a Path,
    /// Its own place, which stays between runs.
    pub data: &'a Path,
    /// The folder that the event is about, if there is one.
    pub archive: Option<&'a Path>,
    pub time: Duration,
}

impl Run<'_> {
    /// Gives it the event and returns the first line that it says.
    pub async fn start(&self, event: &Event) -> Result<String, String> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.data)
            .map_err(|error| format!("It has no place for its data: {error}."))?;
        let mut child = self
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => {
                    "Add-ons need the program bwrap from the package bubblewrap, and for the network pasta from the package passt.".to_owned()
                }
                _ => format!("It could not be started: {error}."),
            })?;
        let (Some(mut input), Some(output), Some(errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("It could not be started.".into());
        };
        let event = serde_json::to_vec(event).map_err(|error| error.to_string())?;
        let work = async {
            let give = async {
                // One that does not read is no failure.
                let _ = input.write_all(&event).await;
                drop(input);
            };
            let ((), said, complained) = tokio::join!(give, heard(output), heard(errors));
            (child.wait().await, said, complained)
        };
        let Ok((status, said, complained)) = timeout(self.time, work).await else {
            return Err("It took too long and was ended.".into());
        };
        let status = status.map_err(|error| error.to_string())?;
        if status.success() {
            return Ok(first_line(&said));
        }
        let reason = first_line(&complained);
        Err(match status.code() {
            Some(code) => format!("It ended with {code}. {reason}"),
            None => format!("It was ended. {reason}"),
        })
    }

    fn command(&self) -> Command {
        let has_network = self.manifest.permissions.contains(&Permission::Network);
        let mut command = Command::new(if has_network { "pasta" } else { "prlimit" });
        if has_network {
            // A network of its own. In that of this computer it would also reach the display and
            // every service that only listens here.
            command.args(["--config-net", "--no-map-gw", "--quiet"]);
            command.args(["-t", "none", "-u", "none", "-T", "none", "-U", "none"]);
            command.args(["--", "prlimit"]);
        }
        // Memory, the largest file and the time on a processor.
        // shortcut: these count for each process. Put it into a control group of systemd if an
        // add-on ever starts many.
        command.args(["--data=2147483648", "--fsize=1073741824", "--cpu=120", "--"]);
        command.args([
            "bwrap",
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
        ]);
        command.args(["--clearenv", "--cap-drop", "ALL"]);
        for folder in ["bin", "sbin", "lib", "lib64"] {
            let at = Path::new("/").join(folder);
            match std::fs::read_link(&at) {
                Ok(target) => drop(command.arg("--symlink").arg(target).arg(&at)),
                Err(_) => drop(command.arg("--ro-bind-try").arg(&at).arg(&at)),
            }
        }
        command.args(["--ro-bind", "/usr", "/usr", "--dev", "/dev"]);
        command.args(["--size", "268435456", "--tmpfs", "/tmp"]);
        let mut seen = vec!["/etc/alternatives", "/etc/ld.so.cache", "/etc/localtime"];
        if has_network {
            command.arg("--share-net");
            seen.extend(["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf"]);
            seen.extend(["/etc/ssl/certs", "/etc/pki"]);
        }
        for path in seen {
            command.args(["--ro-bind-try", path, path]);
        }
        command.arg("--ro-bind").arg(self.folder).arg("/addon");
        command.arg("--bind").arg(self.data).arg("/data");
        if self.manifest.permissions.contains(&Permission::Archive)
            && let Some(archive) = self.archive
        {
            command.arg("--ro-bind").arg(archive).arg("/archive");
        }
        command.args(["--chdir", "/data", "--setenv", "HOME", "/data"]);
        command.args([
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "LANG",
            "C.UTF-8",
        ]);
        command
            .arg("--")
            .arg(format!("/addon/{}", self.manifest.run));
        // The program that starts it sees nothing of this service either.
        command.env_clear().env("PATH", "/usr/bin:/bin");
        command
    }
}

/// Whoever says more than fits gets a closed pipe.
async fn heard(from: impl AsyncRead + Unpin) -> Vec<u8> {
    let mut said = Vec::new();
    let _ = from.take(MOST_OUTPUT).read_to_end(&mut said).await;
    said
}

fn first_line(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    let plain = line.unwrap_or_default().chars().filter(|c| !c.is_control());
    plain.take(LONGEST_ANSWER).collect()
}
