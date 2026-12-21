//! Drives `UsbBus` against an in-process stand-in for usbmuxd and the devices behind it.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use idevice::usbmuxd::RawPacket;
use idevice::usbmuxd::server::{UsbmuxdServerRequest as Request, UsbmuxdServerResponse as Reply};
use orchard_core::device::{BusEvent, DeviceBus, DeviceError, Link, Report, Trust};
use orchard_usb::UsbBus;
use plist::{Dictionary, Value};
use rsa::pkcs1::{EncodeRsaPublicKey, LineEnding};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::timeout;

const LOCKDOWN_PORT: u16 = 62078;
const STEP: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Fake usbmuxd
// ---------------------------------------------------------------------------

/// What one fake device says to lockdown requests.
#[derive(Clone)]
struct Device {
    id: u32,
    udid: String,
    link: Link,
    /// Error name returned to `StartSession`.
    session_error: &'static str,
    /// Error name returned to `Pair`; `None` accepts the pairing.
    pair_error: Option<&'static str>,
}

impl Device {
    fn new(id: u32, udid: &str, link: Link) -> Self {
        Self {
            id,
            udid: udid.to_owned(),
            link,
            session_error: "InvalidHostID",
            pair_error: None,
        }
    }

    fn session_error(mut self, name: &'static str) -> Self {
        self.session_error = name;
        self
    }

    fn pair_error(mut self, name: &'static str) -> Self {
        self.pair_error = Some(name);
        self
    }

    fn properties(&self) -> Dictionary {
        let mut props = dict([("SerialNumber", self.udid.clone().into())]);
        match self.link {
            Link::Usb => props.insert("ConnectionType".into(), "USB".into()),
            Link::Network => {
                // A sockaddr_in: length, family, port, then the address.
                let mut address = vec![0x10, 2, 0, 0, 192, 168, 1, 20];
                address.resize(16, 0);
                props.insert("ConnectionType".into(), "Network".into());
                props.insert("NetworkAddress".into(), Value::Data(address))
            }
            Link::Unknown => props.insert("ConnectionType".into(), "Carrier Pigeon".into()),
        };
        props
    }

    fn entry(&self) -> Dictionary {
        dict([
            ("DeviceID", u64::from(self.id).into()),
            ("Properties", Value::Dictionary(self.properties())),
        ])
    }

    fn attached(&self) -> Dictionary {
        let mut payload = self.entry();
        payload.insert("MessageType".into(), "Attached".into());
        payload
    }
}

#[derive(Default)]
struct State {
    devices: Vec<Device>,
    pair_record: Option<Vec<u8>>,
    device_key_pem: Vec<u8>,
    /// Every mux request type and lockdown request seen, in order.
    log: Vec<String>,
    saved: Vec<(String, Vec<u8>)>,
    /// Answer `ListDevices` with half a packet and hang up.
    cut_device_list: bool,
    /// Answer every request with a header that claims fewer than 16 bytes.
    bad_header: bool,
}

struct Shared {
    state: Mutex<State>,
    events: broadcast::Sender<Vec<u8>>,
    connections: Mutex<Vec<AbortHandle>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("fake state poisoned")
    }
}

struct Fake {
    shared: Arc<Shared>,
    accept: JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.accept.abort();
        self.kick();
    }
}

impl Fake {
    fn bind(path: &Path) -> Self {
        let listener = UnixListener::bind(path).expect("bind fake usbmuxd");
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            events: broadcast::channel(64).0,
            connections: Mutex::default(),
        });
        let serving = shared.clone();
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let task = tokio::spawn(serve(stream, serving.clone()));
                serving
                    .connections
                    .lock()
                    .expect("connections poisoned")
                    .push(task.abort_handle());
            }
        });
        Self { shared, accept }
    }

    fn with(self, devices: impl IntoIterator<Item = Device>) -> Self {
        self.shared.state().devices.extend(devices);
        self
    }

    fn set_pair_record(&self, record: Vec<u8>) {
        self.shared.state().pair_record = Some(record);
    }

    fn attach(&self, device: Device) {
        let mut state = self.shared.state();
        let bytes = encode(Reply::Attached(device.attached()));
        state.devices.push(device);
        let _ = self.shared.events.send(bytes);
    }

    fn detach(&self, id: u32) {
        let mut state = self.shared.state();
        state.devices.retain(|d| d.id != id);
        let _ = self.shared.events.send(encode(Reply::Detached(id.into())));
    }

    /// Hangs up every open connection, like a restarting usbmuxd.
    fn kick(&self) {
        for handle in self.shared.connections.lock().expect("poisoned").drain(..) {
            handle.abort();
        }
    }

    fn log(&self) -> Vec<String> {
        self.shared.state().log.clone()
    }

    fn saved(&self) -> Vec<(String, Vec<u8>)> {
        self.shared.state().saved.clone()
    }
}

fn dict<const N: usize>(entries: [(&str, Value); N]) -> Dictionary {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

fn encode(reply: Reply) -> Vec<u8> {
    reply.into_packet(0).into()
}

async fn read_mux(stream: &mut UnixStream) -> Option<RawPacket> {
    let mut head = [0u8; 16];
    stream.read_exact(&mut head).await.ok()?;
    let size = u32::from_le_bytes(head[..4].try_into().ok()?) as usize;
    let mut packet = head.to_vec();
    packet.resize(size.max(16), 0);
    stream.read_exact(&mut packet[16..]).await.ok()?;
    RawPacket::try_from(packet.as_slice()).ok()
}

async fn serve(mut stream: UnixStream, shared: Arc<Shared>) {
    while let Some(packet) = read_mux(&mut stream).await {
        let tag = packet.tag;
        let name = packet
            .plist
            .get("MessageType")
            .and_then(Value::as_string)
            .unwrap_or("?")
            .to_owned();
        shared.state().log.push(name);
        if shared.state().bad_header {
            // Claims a total size of 4, which cannot even hold the header.
            let _ = stream
                .write_all(&[4, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0])
                .await;
            return;
        }
        let ok = match Request::decode(&packet) {
            Ok(Request::ListDevices) => list(&mut stream, &shared, tag).await,
            Ok(Request::Listen) => return listen(stream, shared, tag).await,
            Ok(Request::ReadBuid) => send(&mut stream, Reply::Buid("TEST-BUID".into()), tag).await,
            Ok(Request::ReadPairRecord { .. }) => {
                let record = shared.state().pair_record.clone();
                let reply = record.map_or(Reply::Result(2), Reply::PairRecord);
                send(&mut stream, reply, tag).await
            }
            Ok(Request::SavePairRecord {
                pair_record_id,
                pair_record_data,
                ..
            }) => {
                shared
                    .state()
                    .saved
                    .push((pair_record_id.unwrap_or_default(), pair_record_data));
                send(&mut stream, Reply::Result(0), tag).await
            }
            Ok(Request::Connect { device_id, port }) => {
                let device = shared
                    .state()
                    .devices
                    .iter()
                    .find(|d| u64::from(d.id) == device_id)
                    .cloned();
                match device {
                    None => send(&mut stream, Reply::Result(2), tag).await,
                    Some(_) if port != LOCKDOWN_PORT => {
                        send(&mut stream, Reply::Result(3), tag).await
                    }
                    Some(device) => {
                        if send(&mut stream, Reply::Result(0), tag).await {
                            lockdown(stream, shared, device).await;
                        }
                        return;
                    }
                }
            }
            Err(_) => send(&mut stream, Reply::Result(1), tag).await,
        };
        if !ok {
            return;
        }
    }
}

async fn send(stream: &mut UnixStream, reply: Reply, tag: u32) -> bool {
    stream
        .write_all(&Vec::from(reply.into_packet(tag)))
        .await
        .is_ok()
}

async fn list(stream: &mut UnixStream, shared: &Shared, tag: u32) -> bool {
    let (devices, cut) = {
        let state = shared.state();
        let entries: Vec<Value> = state
            .devices
            .iter()
            .map(|d| Value::Dictionary(d.entry()))
            .collect();
        (entries, state.cut_device_list)
    };
    if cut {
        let bytes: Vec<u8> = Reply::DeviceList(devices).into_packet(tag).into();
        let _ = stream.write_all(&bytes[..bytes.len() / 2]).await;
        return false;
    }
    send(stream, Reply::DeviceList(devices), tag).await
}

async fn listen(mut stream: UnixStream, shared: Arc<Shared>, tag: u32) {
    // Subscribe and snapshot together so a hotplug cannot fall between them.
    let (mut events, present) = {
        let state = shared.state();
        (shared.events.subscribe(), state.devices.clone())
    };
    if !send(&mut stream, Reply::Result(0), tag).await {
        return;
    }
    for device in present {
        if !send(&mut stream, Reply::Attached(device.attached()), 0).await {
            return;
        }
    }
    while let Ok(bytes) = events.recv().await {
        if stream.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

async fn read_lockdown(stream: &mut UnixStream) -> Option<Dictionary> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await.ok()?;
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body).await.ok()?;
    plist::from_bytes(&body).ok()
}

async fn write_lockdown(stream: &mut UnixStream, message: Dictionary) -> bool {
    let mut body = Vec::new();
    if Value::Dictionary(message).to_writer_xml(&mut body).is_err() {
        return false;
    }
    let mut framed = (body.len() as u32).to_be_bytes().to_vec();
    framed.extend(body);
    stream.write_all(&framed).await.is_ok()
}

async fn lockdown(mut stream: UnixStream, shared: Arc<Shared>, device: Device) {
    while let Some(request) = read_lockdown(&mut stream).await {
        let kind = request
            .get("Request")
            .and_then(Value::as_string)
            .unwrap_or("?")
            .to_owned();
        shared
            .state()
            .log
            .push(format!("lockdown {kind} {}", device.udid));
        let reply = match kind.as_str() {
            "GetValue" => {
                let key = request.get("Key").and_then(Value::as_string);
                let value = match key {
                    Some("ProductVersion") => "17.4".into(),
                    Some("DevicePublicKey") => Value::Data(shared.state().device_key_pem.clone()),
                    Some("WiFiAddress") => "00:11:22:33:44:55".into(),
                    _ => Value::Dictionary(Dictionary::new()),
                };
                dict([("Request", "GetValue".into()), ("Value", value)])
            }
            "StartSession" => dict([
                ("Request", "StartSession".into()),
                ("Error", device.session_error.into()),
            ]),
            "Pair" => match device.pair_error {
                Some(error) => dict([("Request", "Pair".into()), ("Error", error.into())]),
                None => dict([
                    ("Request", "Pair".into()),
                    ("EscrowBag", Value::Data(vec![1, 2, 3])),
                ]),
            },
            _ => dict([("Error", "MalformedCommand".into())]),
        };
        if !write_lockdown(&mut stream, reply).await {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// A pairing record the client can parse. Nothing here matches a real device.
fn pair_record() -> Vec<u8> {
    let cert =
        |name: &str| rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("cert");
    let (host, device) = (cert("host"), cert("device"));
    let pem = |c: &rcgen::CertifiedKey<rcgen::KeyPair>| Value::Data(c.cert.pem().into_bytes());
    let record = dict([
        ("DeviceCertificate", pem(&device)),
        ("HostCertificate", pem(&host)),
        ("RootCertificate", pem(&host)),
        (
            "HostPrivateKey",
            Value::Data(host.signing_key.serialize_pem().into_bytes()),
        ),
        (
            "RootPrivateKey",
            Value::Data(host.signing_key.serialize_pem().into_bytes()),
        ),
        ("SystemBUID", "TEST-BUID".into()),
        ("HostID", "TEST-HOST".into()),
        ("WiFiMACAddress", "00:11:22:33:44:55".into()),
    ]);
    let mut bytes = Vec::new();
    Value::Dictionary(record)
        .to_writer_xml(&mut bytes)
        .expect("serialize pair record");
    bytes
}

/// The device's public key as the real thing sends it. A small key keeps this quick.
fn device_key_pem() -> Vec<u8> {
    let private = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).expect("rsa key");
    rsa::RsaPublicKey::from(&private)
        .to_pkcs1_pem(LineEnding::LF)
        .expect("encode key")
        .into_bytes()
}

fn socket_in(dir: &TempDir) -> String {
    dir.path().join("usbmuxd").to_string_lossy().into_owned()
}

fn start(devices: impl IntoIterator<Item = Device>) -> (TempDir, Fake, UsbBus) {
    let dir = TempDir::new().expect("tempdir");
    let path = socket_in(&dir);
    let fake = Fake::bind(Path::new(&path)).with(devices);
    (dir, fake, UsbBus::at_socket(path))
}

/// Fails the test instead of hanging when `work` takes longer than `secs`.
async fn within<T>(secs: u64, work: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(secs), work)
        .await
        .expect("test step timed out")
}

struct Watch {
    events: mpsc::Receiver<BusEvent>,
    task: JoinHandle<()>,
}

fn watch(bus: &UsbBus) -> Watch {
    let (tx, events) = mpsc::channel(32);
    let bus = bus.clone();
    let task = tokio::spawn(async move { bus.watch(tx).await });
    Watch { events, task }
}

impl Watch {
    async fn next(&mut self) -> BusEvent {
        within(STEP.as_secs(), self.events.recv())
            .await
            .expect("watch ended unexpectedly")
    }

    /// Drops the receiver and waits for `watch()` to return.
    async fn stop(self) {
        drop(self.events);
        within(2, self.task).await.expect("watch task panicked");
    }
}

fn attached(udid: &str, link: Link) -> BusEvent {
    BusEvent::Attached {
        udid: udid.into(),
        link,
    }
}

fn detached(udid: &str, link: Link) -> BusEvent {
    BusEvent::Detached {
        udid: udid.into(),
        link,
    }
}

// ---------------------------------------------------------------------------
// watch()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_announces_online_present_devices_hotplug_and_detach() {
    let (_dir, fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);
    let mut w = watch(&bus);

    assert_eq!(w.next().await, BusEvent::Online);
    assert_eq!(w.next().await, attached("AAAA", Link::Usb));

    fake.attach(Device::new(2, "BBBB", Link::Network));
    assert_eq!(w.next().await, attached("BBBB", Link::Network));

    fake.detach(2);
    assert_eq!(w.next().await, detached("BBBB", Link::Network));
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_keeps_devices_and_links_apart() {
    let (_dir, fake, bus) = start([
        Device::new(1, "AAAA", Link::Usb),
        Device::new(2, "BBBB", Link::Network),
    ]);
    let mut w = watch(&bus);
    assert_eq!(w.next().await, BusEvent::Online);
    assert_eq!(w.next().await, attached("AAAA", Link::Usb));
    assert_eq!(w.next().await, attached("BBBB", Link::Network));

    // The same phone can show up over the cable and over Wi-Fi at once.
    fake.attach(Device::new(3, "AAAA", Link::Network));
    assert_eq!(w.next().await, attached("AAAA", Link::Network));

    // Detaches arrive out of order, and one names a device nobody announced.
    fake.detach(99);
    fake.detach(3);
    assert_eq!(w.next().await, detached("AAAA", Link::Network));
    fake.detach(2);
    assert_eq!(w.next().await, detached("BBBB", Link::Network));
    fake.detach(1);
    assert_eq!(w.next().await, detached("AAAA", Link::Usb));
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_reports_offline_without_a_socket_then_recovers() {
    let dir = TempDir::new().expect("tempdir");
    let path = socket_in(&dir);
    let bus = UsbBus::at_socket(path.clone());
    let mut w = watch(&bus);

    match w.next().await {
        BusEvent::Offline(reason) => assert!(!reason.is_empty(), "offline needs a reason"),
        other => panic!("expected Offline, got {other:?}"),
    }

    let _fake = Fake::bind(Path::new(&path)).with([Device::new(1, "AAAA", Link::Usb)]);
    // The retry delay is two seconds.
    assert_eq!(within(6, w.events.recv()).await, Some(BusEvent::Online));
    assert_eq!(w.next().await, attached("AAAA", Link::Usb));
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_reconnects_after_the_service_restarts() {
    let (_dir, fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);
    let mut w = watch(&bus);
    assert_eq!(w.next().await, BusEvent::Online);
    assert_eq!(w.next().await, attached("AAAA", Link::Usb));

    fake.kick();
    assert!(matches!(w.next().await, BusEvent::Offline(reason) if !reason.is_empty()));
    assert_eq!(within(6, w.events.recv()).await, Some(BusEvent::Online));
    assert_eq!(w.next().await, attached("AAAA", Link::Usb));
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_ends_promptly_when_the_receiver_is_dropped() {
    // While connected and idle.
    let (_dir, _fake, bus) = start([]);
    let mut w = watch(&bus);
    assert_eq!(w.next().await, BusEvent::Online);
    w.stop().await;

    // While waiting to retry.
    let dir = TempDir::new().expect("tempdir");
    let bus = UsbBus::at_socket(socket_in(&dir));
    let mut w = watch(&bus);
    assert!(matches!(w.next().await, BusEvent::Offline(_)));
    w.stop().await;
}

// ---------------------------------------------------------------------------
// probe()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_without_a_pair_record_is_untrusted_and_never_pairs() {
    let (_dir, fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);

    let report = within(10, bus.probe("AAAA")).await.expect("probe");
    assert_eq!(
        report,
        Report {
            trust: Trust::Untrusted,
            facts: None
        }
    );

    let log = fake.log();
    assert!(log.contains(&"ReadPairRecord".to_owned()), "{log:?}");
    assert!(
        !log.iter()
            .any(|entry| entry.contains("Pair ") || entry == "SavePairRecord"),
        "probe must not start pairing: {log:?}"
    );
    assert!(fake.saved().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_maps_session_refusals_to_trust_states() {
    let (_dir, fake, bus) = start([
        Device::new(1, "STALE", Link::Usb).session_error("InvalidHostID"),
        Device::new(2, "LOCKED", Link::Usb).session_error("PasswordProtected"),
        Device::new(3, "ASLEEP", Link::Usb).session_error("DeviceLocked"),
    ]);
    fake.set_pair_record(pair_record());

    let trust = |udid: &'static str| {
        let bus = bus.clone();
        async move { within(10, bus.probe(udid)).await.expect("probe") }
    };
    assert_eq!(
        trust("STALE").await,
        Report {
            trust: Trust::Untrusted,
            facts: None
        }
    );
    assert_eq!(
        trust("LOCKED").await,
        Report {
            trust: Trust::Locked,
            facts: None
        }
    );
    assert_eq!(trust("ASLEEP").await.trust, Trust::Locked);

    let log = fake.log();
    assert!(
        log.contains(&"lockdown StartSession STALE".to_owned()),
        "{log:?}"
    );
    assert!(
        !log.iter().any(|entry| entry.contains("lockdown Pair")),
        "{log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_of_an_unknown_device_is_gone() {
    let (_dir, _fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);
    let result = within(10, bus.probe("NOPE")).await;
    assert!(matches!(result, Err(DeviceError::Gone)), "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_without_a_socket_is_a_bus_error() {
    let dir = TempDir::new().expect("tempdir");
    let bus = UsbBus::at_socket(socket_in(&dir));
    let result = within(10, bus.probe("AAAA")).await;
    assert!(matches!(result, Err(DeviceError::Bus(_))), "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_fails_cleanly_when_the_mux_hangs_up_mid_reply() {
    let (_dir, fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);
    fake.shared.state().cut_device_list = true;
    let result = within(10, bus.probe("AAAA")).await;
    assert!(result.is_err(), "{result:?}");
}

#[ignore = "idevice 0.1.68 usbmuxd/mod.rs read_plist computes `size - 16` unchecked and panics on a header under 16 bytes"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_survives_a_header_that_is_too_small() {
    let (_dir, fake, bus) = start([Device::new(1, "AAAA", Link::Usb)]);
    fake.shared.state().bad_header = true;
    // A panic inside the client shows up as a join error rather than an Err.
    let task = tokio::spawn(async move { bus.probe("AAAA").await });
    let joined = within(10, task).await;
    let outcome = joined.expect("probe panicked on a malformed mux header");
    assert!(outcome.is_err(), "{outcome:?}");
}

// ---------------------------------------------------------------------------
// request_trust()
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn request_trust_reports_each_outcome_and_saves_only_on_success() {
    let (_dir, fake, bus) = start([
        Device::new(1, "WAITING", Link::Usb).pair_error("PairingDialogResponsePending"),
        Device::new(2, "REFUSED", Link::Usb).pair_error("UserDeniedPairing"),
        Device::new(3, "LOCKED", Link::Usb).pair_error("PasswordProtected"),
        Device::new(4, "TRUSTING", Link::Usb),
    ]);
    fake.shared.state().device_key_pem = device_key_pem();

    // Each pairing builds an RSA key, which is slow in a debug build, so run them side by side.
    let expected = [
        ("WAITING", Trust::Pending),
        ("REFUSED", Trust::Denied),
        ("LOCKED", Trust::Locked),
        ("TRUSTING", Trust::Trusted),
    ];
    let jobs: Vec<_> = expected
        .iter()
        .map(|&(udid, _)| {
            let bus = bus.clone();
            tokio::spawn(async move { bus.request_trust(udid).await })
        })
        .collect();
    for ((udid, want), job) in expected.iter().zip(jobs) {
        let got = within(25, job).await.expect("pairing task panicked");
        assert_eq!(got.expect(udid), *want, "{udid}");
    }

    let saved = fake.saved();
    assert_eq!(saved.len(), 1, "exactly one record is stored");
    assert_eq!(saved[0].0, "TRUSTING");
    let stored: Dictionary = plist::from_bytes(&saved[0].1).expect("stored record is a plist");
    let host_ids: HashMap<_, _> = stored.iter().map(|(k, _)| (k.as_str(), ())).collect();
    for key in [
        "HostID",
        "SystemBUID",
        "RootCertificate",
        "DeviceCertificate",
    ] {
        assert!(host_ids.contains_key(key), "stored record lacks {key}");
    }
    assert_eq!(
        stored.get("SystemBUID").and_then(Value::as_string),
        Some("TEST-BUID")
    );
    let log = fake.log();
    assert_eq!(
        log.iter().filter(|e| *e == "SavePairRecord").count(),
        1,
        "{log:?}"
    );
}
