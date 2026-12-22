//! Reaches real devices through the system's usbmuxd.

mod apps;
mod backup;
mod inspect;
mod media;

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use idevice::diagnostics_relay::DiagnosticsRelayClient;
use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::usbmuxd::errors::UsbmuxdError;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdDevice, UsbmuxdListenEvent};
use idevice::{IdeviceError, IdeviceService};
use orchard_core::backup::BackupError;
use orchard_core::device::{
    Battery, BusEvent, DeviceBus, DeviceError, Facts, Link, Reading, Report, SharingApp, Trust,
    mask,
};
use orchard_core::inspect::InstalledApp;
use orchard_core::product;
use orchard_core::source::{Folder, Source, SourceError};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

pub use apps::AppDocuments;
pub use media::DeviceMedia;

const RECONNECT: Duration = Duration::from_secs(2);
const PROBE: Duration = Duration::from_secs(15);
/// Leaves enough of `PROBE` to delete the record when a device does not answer.
const UNPAIR: Duration = Duration::from_secs(5);
const HEALTH: Duration = Duration::from_secs(5);
/// Pairing generates RSA keys, which is slow on small machines.
const PAIR: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct UsbBus {
    address: UsbmuxdAddr,
}

impl UsbBus {
    pub fn from_env() -> Result<Self, DeviceError> {
        UsbmuxdAddr::from_env_var()
            .map(|address| Self { address })
            .map_err(|e| DeviceError::Bus(format!("USBMUXD_SOCKET_ADDRESS is not valid: {e}")))
    }

    pub fn at_socket(path: impl Into<String>) -> Self {
        Self {
            address: UsbmuxdAddr::UnixSocket(path.into()),
        }
    }

    async fn follow(&self, events: &mpsc::Sender<BusEvent>) -> Result<(), IdeviceError> {
        let mut mux = self.address.connect(0).await?;
        let mut stream = mux.listen().await?;
        // Detach messages carry only the mux id, so remember what each one was.
        let mut known: HashMap<u32, (String, Link)> = HashMap::new();
        if events.send(BusEvent::Online).await.is_err() {
            return Ok(());
        }
        loop {
            let event = tokio::select! {
                () = events.closed() => return Ok(()),
                next = stream.next() => match next {
                    Some(event) => event?,
                    None => return Ok(()),
                },
            };
            let event = match event {
                UsbmuxdListenEvent::Connected(device) => {
                    let link = link(&device.connection_type);
                    known.insert(device.device_id, (device.udid.clone(), link));
                    BusEvent::Attached {
                        udid: device.udid,
                        link,
                    }
                }
                UsbmuxdListenEvent::Disconnected(id) => match known.remove(&id) {
                    Some((udid, link)) => BusEvent::Detached { udid, link },
                    None => continue,
                },
            };
            if events.send(event).await.is_err() {
                return Ok(());
            }
        }
    }

    async fn keep_following(&self, events: mpsc::Sender<BusEvent>) {
        while !events.is_closed() {
            let reason = match self.follow(&events).await {
                Ok(()) => "the USB device service closed the connection".to_owned(),
                Err(error) => describe(&error),
            };
            if events.send(BusEvent::Offline(reason)).await.is_err() {
                return;
            }
            tokio::select! {
                () = events.closed() => return,
                () = sleep(RECONNECT) => {}
            }
        }
    }

    async fn provider(&self, udid: &str) -> Result<UsbmuxdProvider, IdeviceError> {
        let candidates = self.candidates(udid).await?;
        self.first(candidates)
    }

    /// Never over Wi-Fi, also if the cable was pulled a moment ago.
    async fn cable(&self, udid: &str) -> Result<UsbmuxdProvider, IdeviceError> {
        let mut candidates = self.candidates(udid).await?;
        candidates.retain(|d| d.connection_type == Connection::Usb);
        self.first(candidates)
    }

    async fn candidates(&self, udid: &str) -> Result<Vec<UsbmuxdDevice>, IdeviceError> {
        let mut candidates: Vec<UsbmuxdDevice> = self
            .address
            .connect(0)
            .await?
            .get_devices()
            .await?
            .into_iter()
            .filter(|d| d.udid == udid)
            .collect();
        // The same device can be listed twice. The cable is faster and more reliable.
        candidates.sort_by_key(|d| d.connection_type != Connection::Usb);
        Ok(candidates)
    }

    fn first(&self, candidates: Vec<UsbmuxdDevice>) -> Result<UsbmuxdProvider, IdeviceError> {
        let device = candidates
            .into_iter()
            .next()
            .ok_or(IdeviceError::DeviceNotFound)?;
        Ok(device.to_provider(self.address.clone(), product::SLUG))
    }

    async fn read_report(&self, udid: &str) -> Result<Report, IdeviceError> {
        let provider = self.provider(udid).await?;
        let mut lockdown = LockdownClient::connect(&provider).await?;
        let Ok(pairing) = provider.get_pairing_file().await else {
            return Ok(untrusted(Trust::Untrusted));
        };
        if let Err(error) = lockdown.start_session(&pairing).await {
            return trust_from(&error).map(untrusted).ok_or(error);
        }
        let facts = read_facts(&mut lockdown, &provider).await?;
        Ok(Report {
            trust: Trust::Trusted,
            facts: Some(facts),
        })
    }

    async fn pair(&self, udid: &str) -> Result<Trust, IdeviceError> {
        let provider = self.provider(udid).await?;
        let mut mux = self.address.connect(0).await?;
        let buid = mux.get_buid().await?;
        let mut lockdown = LockdownClient::connect(&provider).await?;
        let host = uuid::Uuid::new_v4().to_string().to_uppercase();
        match lockdown.pair_once(host, buid, None).await {
            Ok(record) => {
                mux.save_pair_record(udid, record.serialize()?).await?;
                Ok(Trust::Trusted)
            }
            Err(error) => trust_from(&error).ok_or(error),
        }
    }

    /// Access ends once this computer's record is gone, so that part always happens,
    /// even if the device is absent or has already dropped its side.
    async fn unpair(&self, udid: &str) -> Result<(), IdeviceError> {
        let mut mux = self.address.connect(0).await?;
        let device = match mux.get_pair_record(udid).await {
            Ok(pairing) => timeout(UNPAIR, self.unpair_device(udid, &pairing))
                .await
                .unwrap_or(Err(IdeviceError::Timeout)),
            // usbmuxd answered, and the answer holds no record.
            Err(IdeviceError::UnexpectedResponse(_)) => return Ok(()),
            // Unreadable, which is no reason to keep it.
            Err(error) => Err(error),
        };
        if let Err(error) = device {
            tracing::info!(device = %mask(udid), reason = %describe(&error), "pairing removed on this computer only");
        }
        // The first connection may have timed out in the meantime.
        self.address
            .connect(0)
            .await?
            .delete_pair_record(udid)
            .await
    }

    async fn unpair_device(&self, udid: &str, pairing: &PairingFile) -> Result<(), IdeviceError> {
        let provider = self.provider(udid).await?;
        let mut lockdown = LockdownClient::connect(&provider).await?;
        lockdown.start_session(pairing).await?;
        lockdown.unpair(pairing.host_id.clone()).await
    }
}

#[async_trait]
impl DeviceBus for UsbBus {
    async fn watch(&self, events: mpsc::Sender<BusEvent>) {
        // The event stream cannot move between threads, so it gets one of its own.
        // It ends by itself once the receiver is dropped.
        let bus = self.clone();
        let runtime = Handle::current();
        let watcher =
            tokio::task::spawn_blocking(move || runtime.block_on(bus.keep_following(events)));
        if let Err(error) = watcher.await {
            tracing::error!(%error, "device watcher stopped");
        }
    }

    async fn probe(&self, udid: &str) -> Result<Report, DeviceError> {
        bounded(PROBE, self.read_report(udid)).await
    }

    async fn request_trust(&self, udid: &str) -> Result<Trust, DeviceError> {
        let (bus, udid) = (self.clone(), udid.to_owned());
        to_the_end(async move { bounded(PAIR, bus.pair(&udid)).await }).await
    }

    async fn forget(&self, udid: &str) -> Result<(), DeviceError> {
        let (bus, udid) = (self.clone(), udid.to_owned());
        to_the_end(async move { bounded(PROBE, bus.unpair(&udid)).await }).await
    }

    async fn open_media(&self, udid: &str) -> Result<Box<dyn Source>, SourceError> {
        Ok(Box::new(UsbBus::open_media(self, udid).await?))
    }

    async fn apps(&self, udid: &str) -> Result<Vec<SharingApp>, SourceError> {
        self.sharing_apps(udid).await
    }

    async fn open_app(&self, udid: &str, app: &str) -> Result<Box<dyn Folder>, SourceError> {
        Ok(Box::new(self.open_documents(udid, app).await?))
    }

    async fn installed_apps(&self, udid: &str) -> Result<Vec<InstalledApp>, SourceError> {
        self.all_apps(udid).await
    }

    async fn developer_mode(&self, udid: &str) -> Result<Option<bool>, SourceError> {
        self.is_for_developers(udid).await
    }

    async fn open_crash_reports(&self, udid: &str) -> Result<Box<dyn Source>, SourceError> {
        Ok(Box::new(self.open_reports(udid).await?))
    }

    async fn read_log(
        &self,
        udid: &str,
        time: Duration,
        sink: &mut (dyn FnMut(String) -> ControlFlow<()> + Send),
    ) -> Result<(), SourceError> {
        self.follow_log(udid, time, sink).await
    }

    async fn screenshot(&self, udid: &str) -> Result<Option<Vec<u8>>, SourceError> {
        self.picture_of_screen(udid).await
    }

    async fn encrypts_backups(&self, udid: &str) -> Result<bool, SourceError> {
        self.will_encrypt(udid).await
    }

    async fn protect_backups(
        &self,
        udid: &str,
        password: &str,
        on: bool,
        scratch: &Path,
    ) -> Result<(), BackupError> {
        UsbBus::protect_backups(self, udid, password, on, scratch).await
    }

    async fn back_up(
        &self,
        udid: &str,
        into: &Path,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError> {
        self.receive_backup(udid, into, progress, stop).await
    }

    async fn restore(
        &self,
        udid: &str,
        from: &Path,
        source: &str,
        password: Option<&str>,
        progress: &(dyn Fn(u64, Option<f64>) + Send + Sync),
        stop: &AtomicBool,
    ) -> Result<(), BackupError> {
        self.send_backup(udid, from, source, password, progress, stop)
            .await
    }
}

/// Finishes even if the caller goes away. Stopping between two steps would leave the
/// device and this computer disagreeing about their pairing.
async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, DeviceError>> + Send + 'static,
) -> Result<T, DeviceError> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|error| Err(DeviceError::Protocol(error.to_string())))
}

async fn bounded<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, IdeviceError>>,
) -> Result<T, DeviceError> {
    match timeout(limit, work).await {
        Ok(result) => result.map_err(|e| classify(&e)),
        Err(_) => Err(DeviceError::Timeout),
    }
}

fn link(connection: &Connection) -> Link {
    match connection {
        Connection::Usb => Link::Usb,
        Connection::Network(_) => Link::Network,
        Connection::Unknown(_) => Link::Unknown,
    }
}

fn untrusted(trust: Trust) -> Report {
    Report { trust, facts: None }
}

/// Lockdown refusals that describe the trust relationship rather than a fault.
fn trust_from(error: &IdeviceError) -> Option<Trust> {
    match error {
        IdeviceError::InvalidHostID => Some(Trust::Untrusted),
        IdeviceError::PairingDialogResponsePending => Some(Trust::Pending),
        IdeviceError::UserDeniedPairing => Some(Trust::Denied),
        IdeviceError::PasswordProtected | IdeviceError::DeviceLocked => Some(Trust::Locked),
        _ => None,
    }
}

fn classify(error: &IdeviceError) -> DeviceError {
    match error {
        IdeviceError::DeviceNotFound
        | IdeviceError::Usbmuxd(UsbmuxdError::BadDevice | UsbmuxdError::ConnectionRefused) => {
            DeviceError::Gone
        }
        IdeviceError::Socket(io) => match io.kind() {
            std::io::ErrorKind::NotFound
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::PermissionDenied => DeviceError::Bus(io.to_string()),
            _ => DeviceError::Gone,
        },
        IdeviceError::Timeout => DeviceError::Timeout,
        other => DeviceError::Protocol(describe(other)),
    }
}

fn describe(error: &IdeviceError) -> String {
    match error {
        IdeviceError::Socket(io) => io.to_string(),
        other => other.to_string(),
    }
}

async fn read_facts(
    lockdown: &mut LockdownClient,
    provider: &UsbmuxdProvider,
) -> Result<Facts, IdeviceError> {
    let root = lockdown.get_value(None, None).await?;
    let root = root.as_dictionary().ok_or_else(|| {
        IdeviceError::UnexpectedResponse("device values are not a dictionary".into())
    })?;
    let text = |key: &str| root.get(key).and_then(|v| v.as_string()).map(str::to_owned);

    let power = lockdown
        .get_value(None, Some("com.apple.mobile.battery"))
        .await;
    let disk = lockdown.get_value(None, Some("com.apple.disk_usage")).await;
    let gauge = match timeout(HEALTH, read_gauge(provider)).await {
        Ok(Ok(gauge)) => Ok(gauge),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(IdeviceError::Timeout),
    };

    Ok(Facts {
        name: text("DeviceName").unwrap_or_default(),
        product_type: text("ProductType").unwrap_or_default(),
        os_version: text("ProductVersion").unwrap_or_default(),
        serial: text("SerialNumber").map_or(Reading::Unsupported, Reading::Known),
        battery: Battery {
            percent: read(&power, |d| {
                unsigned(d, "BatteryCurrentCapacity")?.try_into().ok()
            }),
            charging: read(&power, |d| d.get("BatteryIsCharging")?.as_boolean()),
            health_percent: read(&gauge, health),
            cycles: read(&gauge, |d| unsigned(d, "CycleCount")?.try_into().ok()),
        },
        capacity_bytes: read(&disk, |d| unsigned(d, "TotalDiskCapacity")),
        free_bytes: read(&disk, |d| unsigned(d, "TotalDataAvailable")),
    })
}

async fn read_gauge(provider: &UsbmuxdProvider) -> Result<plist::Value, IdeviceError> {
    let mut relay = DiagnosticsRelayClient::connect(provider).await?;
    let gauge = relay
        .ioregistry(None, None, Some("IOPMPowerSource"))
        .await?;
    // The answer is already in hand, so a failed goodbye changes nothing.
    let _ = relay.goodbye().await;
    Ok(plist::Value::Dictionary(gauge.unwrap_or_default()))
}

fn read<T>(
    source: &Result<plist::Value, IdeviceError>,
    pick: impl Fn(&plist::Dictionary) -> Option<T>,
) -> Reading<T> {
    match source {
        Ok(value) => value
            .as_dictionary()
            .and_then(pick)
            .map_or(Reading::Unsupported, Reading::Known),
        Err(_) => Reading::Unavailable,
    }
}

fn unsigned(values: &plist::Dictionary, key: &str) -> Option<u64> {
    values.get(key)?.as_unsigned_integer()
}

/// Estimated from charge capacities. iOS may show a slightly different figure.
fn health(gauge: &plist::Dictionary) -> Option<u8> {
    let design = unsigned(gauge, "DesignCapacity").filter(|d| *d > 0)?;
    let now = unsigned(gauge, "NominalChargeCapacity")
        .or_else(|| unsigned(gauge, "AppleRawMaxCapacity"))?;
    // Older devices report a percentage here instead of a charge.
    if now <= 100 && design > 1000 {
        return None;
    }
    u8::try_from((now * 100 / design).min(100)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gauge(entries: &[(&str, u64)]) -> plist::Dictionary {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), plist::Value::from(*v)))
            .collect()
    }

    #[test]
    fn health_is_only_reported_when_it_can_be_derived() {
        assert_eq!(
            health(&gauge(&[
                ("DesignCapacity", 3000),
                ("NominalChargeCapacity", 2700)
            ])),
            Some(90)
        );
        assert_eq!(health(&gauge(&[("DesignCapacity", 0)])), None);
        assert_eq!(
            health(&gauge(&[
                ("DesignCapacity", 3000),
                ("AppleRawMaxCapacity", 100)
            ])),
            None
        );
    }

    #[test]
    fn missing_and_unread_values_stay_distinct() {
        let answered = Ok(plist::Value::Dictionary(gauge(&[])));
        assert_eq!(read(&answered, |d| unsigned(d, "x")), Reading::Unsupported);
        let failed = Err(IdeviceError::Timeout);
        assert_eq!(read(&failed, |d| unsigned(d, "x")), Reading::Unavailable);
    }

    #[test]
    fn refusals_map_to_trust_states() {
        assert_eq!(
            trust_from(&IdeviceError::PasswordProtected),
            Some(Trust::Locked)
        );
        assert_eq!(
            trust_from(&IdeviceError::UserDeniedPairing),
            Some(Trust::Denied)
        );
        assert_eq!(trust_from(&IdeviceError::Timeout), None);
    }
}
