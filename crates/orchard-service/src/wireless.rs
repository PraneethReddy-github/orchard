//! Gets the connection for phones ready and keeps it so, as long as it is switched on.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use orchard_core::protocol::{WirelessProblem, WirelessState};
use orchard_core::store::{Route, Settings, WirelessSettings};
use orchard_gateway::{Config, Error, Gateway, Running};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::exchange::{Door, Exchange};
use crate::hub::Hub;

const MINUTE: Duration = Duration::from_secs(60);
/// A certificate is asked for again this often. It only changes when it gets old.
const RENEW: Duration = Duration::from_secs(12 * 3600);
/// The first certificate takes a while, because an authority has to look at the name.
const CERTIFICATE: Duration = Duration::from_secs(120);

pub struct Wireless {
    exchange: Arc<Exchange>,
    settings: watch::Receiver<Settings>,
    /// Private place for a certificate from Tailscale.
    folder: PathBuf,
    /// The program, by name or by path.
    tailscale: PathBuf,
    retry: Arc<Notify>,
}

struct Problem(WirelessProblem, Option<String>);

/// A name with its certificate, and where to listen for it.
struct Identity {
    host: String,
    addresses: Vec<IpAddr>,
    certificate: PathBuf,
    key: PathBuf,
}

impl Wireless {
    pub fn new(hub: &Hub, exchange: Arc<Exchange>, folder: PathBuf, tailscale: PathBuf) -> Self {
        Self {
            exchange,
            settings: hub.settings_changes(),
            folder,
            tailscale,
            retry: Arc::default(),
        }
    }

    /// Makes `run` try again at once.
    pub fn retry(&self) -> Arc<Notify> {
        self.retry.clone()
    }

    /// Runs until the service ends.
    pub async fn run(mut self) {
        loop {
            let wanted = self.settings.borrow_and_update().wireless.clone();
            if !wanted.on {
                self.exchange.set_state(WirelessState::Off);
                if self.wait(&wanted).await.is_err() {
                    return;
                }
                continue;
            }
            self.exchange.set_state(WirelessState::Starting);
            let mut settings = self.settings.clone();
            // Getting ready can take minutes, and nothing may listen after it was switched off.
            let opened = tokio::select! {
                changed = settings.wait_for(|s| s.wireless != wanted) => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                opened = self.open(&wanted) => opened,
            };
            let ended = match opened {
                Ok((running, identity)) => {
                    let ended = self.serve(&wanted, &running, &identity).await;
                    running.stop().await;
                    ended
                }
                Err(Problem(reason, detail)) => {
                    tracing::info!(?reason, "phones cannot connect");
                    let state = WirelessState::Problem { reason, detail };
                    self.exchange.set_state(state);
                    self.wait(&wanted).await.map(|_| ())
                }
            };
            if ended.is_err() {
                return;
            }
        }
    }

    /// Returns when something has to start again. An error means that the service ends.
    async fn serve(
        &mut self,
        wanted: &WirelessSettings,
        running: &Running,
        identity: &Identity,
    ) -> Result<(), watch::error::RecvError> {
        let renew = Instant::now() + RENEW;
        loop {
            tokio::select! {
                () = running.closed() => {
                    tracing::error!("the connection for phones ended by itself");
                    return Ok(());
                }
                changed = self.wait(wanted) => if changed? {
                    // The settings or the wish of the person.
                    return Ok(());
                }
            }
            if Instant::now() >= renew {
                return Ok(());
            }
            // Another network means other addresses.
            if matches!(wanted.route, Route::Own { .. })
                && let Ok(now) = addresses_of(&identity.host, wanted.port).await
                && now != identity.addresses
            {
                return Ok(());
            }
        }
    }

    /// Waits for other settings, a wish to try again, or a minute. True unless the time was up.
    /// Also while the connection is off, because what waits for a phone ends then too.
    async fn wait(&mut self, known: &WirelessSettings) -> Result<bool, watch::error::RecvError> {
        let retry = self.retry.clone();
        tokio::select! {
            changed = self.settings.wait_for(|s| s.wireless != *known) => changed.map(|_| true),
            () = retry.notified() => Ok(true),
            () = tokio::time::sleep(MINUTE) => {
                self.exchange.tidy();
                Ok(false)
            }
        }
    }

    async fn open(&self, wanted: &WirelessSettings) -> Result<(Running, Identity), Problem> {
        let identity = match &wanted.route {
            Route::Tailscale => self.ask_tailscale().await?,
            Route::Own {
                host,
                certificate,
                key,
            } => Identity {
                host: host.clone(),
                addresses: addresses_of(host, wanted.port).await?,
                certificate: certificate.into(),
                key: key.into(),
            },
        };
        let bind = identity
            .addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, wanted.port))
            .collect();
        let config = Config::new(
            bind,
            identity.certificate.clone(),
            identity.key.clone(),
            self.exchange.pairing.clone(),
        );
        let door = Arc::new(Door(self.exchange.clone()));
        let running = Gateway::start(config, door).await.map_err(|error| {
            let detail = Some(error.to_string());
            match error {
                Error::Certificate(_) => Problem(WirelessProblem::Certificate, detail),
                Error::Bind { source, .. } if source.kind() == std::io::ErrorKind::AddrInUse => {
                    Problem(WirelessProblem::PortTaken, None)
                }
                _ => Problem(WirelessProblem::Other, detail),
            }
        })?;
        let untrusted = match running.addresses().first() {
            Some(address) => is_trusted(&identity.host, *address).await.err(),
            None => None,
        };
        self.exchange.set_state(WirelessState::On {
            address: format!("https://{}:{}", identity.host, wanted.port),
            untrusted,
        });
        Ok((running, identity))
    }

    /// Its names are reachable for the devices of its owner only, and get certificates that every
    /// phone trusts.
    async fn ask_tailscale(&self) -> Result<Identity, Problem> {
        let status = self.tailscale(&["status", "--json"], MINUTE / 4).await?;
        if !status.status.success() {
            return Err(Problem(WirelessProblem::TailscaleOff, said(&status)));
        }
        let status: Status = serde_json::from_slice(&status.stdout)
            .map_err(|error| Problem(WirelessProblem::Other, Some(error.to_string())))?;
        if status.backend_state != "Running" {
            return Err(Problem(WirelessProblem::TailscaleOff, None));
        }
        let Some(host) = status.cert_domains.into_iter().flatten().next() else {
            return Err(Problem(WirelessProblem::TailscaleNoCertificates, None));
        };
        std::fs::create_dir_all(&self.folder)
            .map_err(|error| Problem(WirelessProblem::Other, Some(error.to_string())))?;
        let (certificate, key) = (self.folder.join("phone.crt"), self.folder.join("phone.key"));
        let answer = {
            let certificate = format!("--cert-file={}", certificate.display());
            let key = format!("--key-file={}", key.display());
            self.tailscale(&["cert", &certificate, &key, &host], CERTIFICATE)
                .await?
        };
        if !answer.status.success() {
            let detail = said(&answer);
            let denied = |text: &String| text.to_lowercase().contains("access denied");
            let reason = if detail.as_ref().is_some_and(denied) {
                WirelessProblem::TailscaleNotAllowed
            } else {
                WirelessProblem::Certificate
            };
            return Err(Problem(reason, detail));
        }
        Ok(Identity {
            host,
            addresses: status.node.addresses.unwrap_or_default(),
            certificate,
            key,
        })
    }

    async fn tailscale(
        &self,
        arguments: &[&str],
        time: Duration,
    ) -> Result<std::process::Output, Problem> {
        let output = Command::new(&self.tailscale)
            .args(arguments)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        match timeout(time, output).await {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(Problem(WirelessProblem::NoTailscale, None))
            }
            Ok(Err(error)) => Err(Problem(WirelessProblem::Other, Some(error.to_string()))),
            Err(_) => Err(Problem(
                WirelessProblem::Other,
                Some("Tailscale did not answer in time.".into()),
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    #[serde(default)]
    backend_state: String,
    #[serde(default)]
    cert_domains: Option<Vec<String>>,
    #[serde(rename = "Self", default)]
    node: Node,
}

#[derive(Deserialize, Default)]
struct Node {
    #[serde(rename = "TailscaleIPs", default)]
    addresses: Option<Vec<IpAddr>>,
}

/// What a program had to say about its failure, in one short line.
fn said(output: &std::process::Output) -> Option<String> {
    let text = String::from_utf8_lossy(&output.stderr);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.chars().take(300).collect())
}

/// The addresses of this computer that a name leads to.
async fn addresses_of(host: &str, port: u16) -> Result<Vec<IpAddr>, Problem> {
    let found = timeout(MINUTE / 4, tokio::net::lookup_host((host, port))).await;
    let mut own: Vec<IpAddr> = match found {
        Ok(Ok(found)) => found.map(|address| address.ip()).collect(),
        _ => Vec::new(),
    };
    // Only an address of this computer can be bound, and a phone cannot reach a loopback address.
    own.retain(|ip| !ip.is_unspecified() && !ip.is_multicast());
    own.retain(|ip| std::net::UdpSocket::bind((*ip, 0)).is_ok());
    if !cfg!(feature = "simulation") {
        own.retain(|ip| !ip.is_loopback());
    }
    own.sort();
    own.dedup();
    if own.is_empty() {
        return Err(Problem(WirelessProblem::Name, None));
    }
    Ok(own)
}

/// Trusts the public authorities and nobody else.
pub(crate) fn known_authorities() -> Result<ClientConfig, String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[expect(deprecated, reason = "the ring provider only has this constructor")]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Connects like a phone would, with the authorities that phones know. The error says why a
/// phone would refuse.
async fn is_trusted(host: &str, address: SocketAddr) -> Result<(), String> {
    let config = known_authorities()?;
    let name = ServerName::try_from(host.to_owned()).map_err(|error| error.to_string())?;
    let connect = async {
        let stream = tokio::net::TcpStream::connect(address).await?;
        TlsConnector::from(Arc::new(config))
            .connect(name, stream)
            .await
    };
    match timeout(MINUTE / 6, connect).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("no answer in time".into()),
    }
}
