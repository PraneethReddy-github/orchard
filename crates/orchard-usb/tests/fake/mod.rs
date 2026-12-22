//! An in-process stand-in for usbmuxd and the devices behind it.
//!
//! Untrusted devices only speak plain lockdown. A trusted device also upgrades its lockdown
//! connection to TLS, answers values, and serves AFC and the diagnostics relay.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use idevice::usbmuxd::RawPacket;
use idevice::usbmuxd::server::{UsbmuxdServerRequest as Request, UsbmuxdServerResponse as Reply};
use orchard_core::device::Link;
use plist::{Dictionary, Value};
use rsa::pkcs1::{EncodeRsaPublicKey, LineEnding};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, broadcast};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::client::danger::HandshakeSignatureValid;
use tokio_rustls::rustls::crypto::{self, CryptoProvider};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime};
use tokio_rustls::rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio_rustls::rustls::{self, DigitallySignedStruct, DistinguishedName, SignatureScheme};

pub const LOCKDOWN_PORT: u16 = 62078;
pub const AFC_PORT: u16 = 50001;
pub const DIAGNOSTICS_PORT: u16 = 50002;
const HOUSE_ARREST_PORT: u16 = 50003;
const APPS_PORT: u16 = 50004;
const BACKUP_PORT: u16 = 50005;
pub const STEP: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

/// What one fake device says to lockdown requests.
#[derive(Clone)]
pub struct Device {
    pub id: u32,
    pub udid: String,
    pub link: Link,
    /// Error name returned to `StartSession`.
    pub session_error: &'static str,
    /// Error name returned to `Pair`; `None` accepts the pairing.
    pub pair_error: Option<&'static str>,
    /// Starts a TLS session, answers values and serves AFC.
    pub trusted: bool,
    /// Root lockdown domain.
    pub root: Dictionary,
    /// `com.apple.mobile.battery`; `None` makes lockdown refuse the domain.
    pub battery: Option<Dictionary>,
    /// `com.apple.disk_usage`; `None` makes lockdown refuse the domain.
    pub disk: Option<Dictionary>,
    /// The power source in the diagnostics relay; `None` refuses to start the service.
    pub diagnostics: Option<Dictionary>,
}

impl Device {
    pub fn new(id: u32, udid: &str, link: Link) -> Self {
        Self {
            id,
            udid: udid.to_owned(),
            link,
            session_error: "InvalidHostID",
            pair_error: None,
            trusted: false,
            root: Dictionary::new(),
            battery: None,
            disk: None,
            diagnostics: None,
        }
    }

    pub fn session_error(mut self, name: &'static str) -> Self {
        self.session_error = name;
        self
    }

    pub fn pair_error(mut self, name: &'static str) -> Self {
        self.pair_error = Some(name);
        self
    }

    /// A paired phone that answers everything.
    pub fn trusted(mut self) -> Self {
        self.trusted = true;
        self.root = dict([
            ("DeviceName", "Test Phone".into()),
            ("ProductType", "iPhone15,2".into()),
            ("ProductVersion", "17.4".into()),
            ("SerialNumber", "SER-123".into()),
            ("UniqueDeviceID", self.udid.clone().into()),
        ]);
        self.battery = Some(dict([
            ("BatteryCurrentCapacity", 83u64.into()),
            ("BatteryIsCharging", true.into()),
        ]));
        self.disk = Some(dict([
            ("TotalDiskCapacity", 128_000_000_000u64.into()),
            ("TotalDataAvailable", 64_000_000_000u64.into()),
        ]));
        self.diagnostics = Some(dict([
            ("DesignCapacity", 3000u64.into()),
            ("NominalChargeCapacity", 2700u64.into()),
            ("CycleCount", 412u64.into()),
        ]));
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

// ---------------------------------------------------------------------------
// AFC state
// ---------------------------------------------------------------------------

pub enum Node {
    File {
        data: Arc<Vec<u8>>,
        mtime_ns: i64,
    },
    Dir {
        mtime_ns: i64,
    },
    Link {
        target: String,
    },
    /// Every request for it is refused with a permission error.
    Locked,
}

/// Hangs up on the reader after handing out `left` more bytes of file data.
pub struct Cut {
    pub left: u64,
    /// Sends half of the next reply before hanging up.
    pub half_reply: bool,
}

struct Handle {
    session: usize,
    path: String,
    pos: u64,
}

#[derive(Default)]
pub struct Afc {
    /// Absolute path to node. The root exists without an entry.
    pub tree: BTreeMap<String, Node>,
    /// Every opcode received, in order, exactly as numbered on the wire.
    pub ops: Vec<u64>,
    /// Path and mode of every `FileOpen`.
    pub opens: Vec<(String, u64)>,
    /// Offset of every `FileSeek`.
    pub seeks: Vec<u64>,
    pub ignore_seeks: bool,
    /// Number of explicit `FileClose` requests.
    pub closed: usize,
    pub cut: Option<Cut>,
    pub sessions: usize,
    /// Largest file that can be written.
    pub room: usize,
    handles: HashMap<u64, Handle>,
    next_fd: u64,
}

const MAGIC: u64 = 0x4141_504c_3641_4643;
const OP_STATUS: u64 = 1;
const OP_DATA: u64 = 2;
const OP_READ_DIR: u64 = 3;
const OP_GET_FILE_INFO: u64 = 0x0a;
const OP_FILE_OPEN: u64 = 0x0d;
const OP_FILE_OPEN_RES: u64 = 0x0e;
const OP_MAKE_DIR: u64 = 0x09;
const OP_READ: u64 = 0x0f;
const OP_WRITE: u64 = 0x10;
const OP_RENAME: u64 = 0x18;
const OP_SET_FILE_TIME: u64 = 0x1e;
const OP_REMOVE_ALL: u64 = 0x22;
const OP_FILE_SEEK: u64 = 0x11;
const OP_FILE_TELL: u64 = 0x12;
const OP_FILE_TELL_RESULT: u64 = 0x13;
const OP_FILE_CLOSE: u64 = 0x14;

const E_NOT_FOUND: u64 = 8;
const E_IS_DIR: u64 = 9;
const E_DENIED: u64 = 10;
const E_INVALID: u64 = 7;
const E_UNSUPPORTED: u64 = 15;
const E_NO_SPACE: u64 = 18;

enum Answer {
    Send(Vec<u8>),
    /// Drops the connection, after writing these bytes if any.
    Hangup(Vec<u8>),
}

fn afc_packet(number: u64, op: u64, head: &[u8], body: &[u8]) -> Vec<u8> {
    let head_len = 40 + head.len() as u64;
    let mut out = Vec::with_capacity(40 + head.len() + body.len());
    for word in [MAGIC, head_len + body.len() as u64, head_len, number, op] {
        out.extend(word.to_le_bytes());
    }
    out.extend(head);
    out.extend(body);
    out
}

fn status(number: u64, code: u64) -> Answer {
    Answer::Send(afc_packet(number, OP_STATUS, &code.to_le_bytes(), &[]))
}

fn c_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_end_matches('\0')
        .to_owned()
}

fn word(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn pairs(entries: &[(&str, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in entries {
        out.extend(key.as_bytes());
        out.push(0);
        out.extend(value.as_bytes());
        out.push(0);
    }
    out
}

impl Afc {
    /// Handles that were opened and not closed on a live connection.
    pub fn open_files(&self) -> usize {
        self.handles.len()
    }

    /// What only the documents of an app allow. Like a device, this replaces and accepts
    /// without a warning.
    fn change(&mut self, number: u64, op: u64, head: &[u8], body: &[u8]) -> Option<Answer> {
        const DOCUMENTS: &str = "/Documents/";
        let done = match op {
            OP_WRITE => {
                let path = self.handles.get(&word(head, 0)?)?.path.clone();
                let Some(Node::File { data, .. }) = self.tree.get_mut(&path) else {
                    return Some(status(number, E_NOT_FOUND));
                };
                if data.len() + body.len() > self.room {
                    E_NO_SPACE
                } else {
                    Arc::make_mut(data).extend_from_slice(body);
                    0
                }
            }
            OP_MAKE_DIR => {
                let path = c_string(head);
                if !path.starts_with(DOCUMENTS) {
                    return Some(status(number, E_DENIED));
                }
                self.tree.entry(path).or_insert(Node::Dir { mtime_ns: 0 });
                0
            }
            OP_RENAME => {
                let text = c_string(head);
                let (from, to) = text.split_once('\0')?;
                if !from.starts_with(DOCUMENTS) || !to.starts_with(DOCUMENTS) {
                    return Some(status(number, E_DENIED));
                }
                match self.tree.remove(from) {
                    Some(node) => {
                        self.tree.insert(to.to_owned(), node);
                        0
                    }
                    None => E_NOT_FOUND,
                }
            }
            OP_SET_FILE_TIME => {
                let at = i64::try_from(word(head, 0)?).ok()?;
                match self.tree.get_mut(&c_string(head.get(8..)?)) {
                    Some(Node::File { mtime_ns, .. }) => {
                        *mtime_ns = at;
                        0
                    }
                    _ => E_NOT_FOUND,
                }
            }
            OP_REMOVE_ALL => {
                let path = c_string(head);
                if !path.starts_with(DOCUMENTS) {
                    return Some(status(number, E_DENIED));
                }
                let below = format!("{path}/");
                self.tree
                    .retain(|at, _| *at != path && !at.starts_with(&below));
                0
            }
            _ => return None,
        };
        Some(status(number, done))
    }

    fn handle(
        &mut self,
        session: usize,
        documents: bool,
        (number, op, head, body): (u64, u64, &[u8], &[u8]),
    ) -> Answer {
        self.ops.push(op);
        if documents && let Some(answer) = self.change(number, op, head, body) {
            return answer;
        }
        match op {
            OP_READ_DIR => self.read_dir(number, &c_string(head)),
            OP_GET_FILE_INFO => self.info(number, &c_string(head)),
            OP_FILE_OPEN => self.open(session, documents, number, head),
            OP_FILE_SEEK => {
                let (Some(fd), Some(whence), Some(offset)) =
                    (word(head, 0), word(head, 8), word(head, 16))
                else {
                    return status(number, E_INVALID);
                };
                self.seeks.push(offset);
                match self.handles.get_mut(&fd) {
                    Some(handle) if whence == 0 => {
                        if !self.ignore_seeks {
                            handle.pos = offset;
                        }
                        status(number, 0)
                    }
                    _ => status(number, E_INVALID),
                }
            }
            OP_FILE_TELL => match word(head, 0).and_then(|fd| self.handles.get(&fd)) {
                Some(handle) => Answer::Send(afc_packet(
                    number,
                    OP_FILE_TELL_RESULT,
                    &handle.pos.to_le_bytes(),
                    &[],
                )),
                None => status(number, E_INVALID),
            },
            OP_READ => self.read(number, head),
            OP_FILE_CLOSE => match word(head, 0).and_then(|fd| self.handles.remove(&fd)) {
                Some(_) => {
                    self.closed += 1;
                    status(number, 0)
                }
                None => status(number, E_INVALID),
            },
            _ => status(number, E_UNSUPPORTED),
        }
    }

    fn lookup(&self, path: &str) -> Result<Option<&Node>, u64> {
        if path == "/" {
            return Ok(None);
        }
        match self.tree.get(path) {
            Some(Node::Locked) => Err(E_DENIED),
            Some(node) => Ok(Some(node)),
            None => Err(E_NOT_FOUND),
        }
    }

    fn read_dir(&self, number: u64, path: &str) -> Answer {
        match self.lookup(path) {
            Err(code) => status(number, code),
            Ok(None | Some(Node::Dir { .. })) => {
                let prefix = format!("{}/", path.trim_end_matches('/'));
                // The real service lists the two special entries too.
                let mut names = vec![".".to_owned(), "..".to_owned()];
                names.extend(self.tree.keys().filter_map(|key| {
                    let rest = key.strip_prefix(&prefix)?;
                    (!rest.contains('/')).then(|| rest.to_owned())
                }));
                let mut body = Vec::new();
                for name in names {
                    body.extend(name.as_bytes());
                    body.push(0);
                }
                Answer::Send(afc_packet(number, OP_DATA, &[], &body))
            }
            Ok(Some(_)) => status(number, E_INVALID),
        }
    }

    fn info(&self, number: u64, path: &str) -> Answer {
        let (kind, size, mtime, target) = match self.lookup(path) {
            Err(code) => return status(number, code),
            Ok(None) => ("S_IFDIR", 64, 0, None),
            Ok(Some(Node::Dir { mtime_ns })) => ("S_IFDIR", 64, *mtime_ns, None),
            Ok(Some(Node::File { data, mtime_ns })) => {
                ("S_IFREG", data.len() as u64, *mtime_ns, None)
            }
            Ok(Some(Node::Link { target })) => ("S_IFLNK", 0, 0, Some(target.clone())),
            Ok(Some(Node::Locked)) => return status(number, E_DENIED),
        };
        let mut entries = vec![
            ("st_size", size.to_string()),
            ("st_blocks", size.div_ceil(512).to_string()),
            ("st_nlink", "1".to_owned()),
            ("st_ifmt", kind.to_owned()),
            ("st_mtime", mtime.to_string()),
            ("st_birthtime", mtime.to_string()),
        ];
        if let Some(target) = target {
            entries.push(("st_link_target", target));
        }
        Answer::Send(afc_packet(number, OP_DATA, &[], &pairs(&entries)))
    }

    fn open(&mut self, session: usize, documents: bool, number: u64, head: &[u8]) -> Answer {
        let (Some(mode), Some(path)) = (word(head, 0), head.get(8..)) else {
            return status(number, E_INVALID);
        };
        let path = c_string(path);
        self.opens.push((path.clone(), mode));
        // Mode 3 is for writing only, and starts with an empty file.
        if documents && mode == 3 && path.starts_with("/Documents/") {
            let data = Arc::default();
            self.tree
                .insert(path.clone(), Node::File { data, mtime_ns: 1 });
        }
        match self.lookup(&path) {
            Err(code) => status(number, code),
            Ok(Some(Node::File { .. })) => {
                self.next_fd += 1;
                let fd = self.next_fd;
                self.handles.insert(
                    fd,
                    Handle {
                        session,
                        path,
                        pos: 0,
                    },
                );
                Answer::Send(afc_packet(number, OP_FILE_OPEN_RES, &fd.to_le_bytes(), &[]))
            }
            Ok(_) => status(number, E_IS_DIR),
        }
    }

    fn read(&mut self, number: u64, head: &[u8]) -> Answer {
        let (Some(fd), Some(want)) = (word(head, 0), word(head, 8)) else {
            return status(number, E_INVALID);
        };
        let Some(handle) = self.handles.get_mut(&fd) else {
            return status(number, E_INVALID);
        };
        let Some(Node::File { data, .. }) = self.tree.get(&handle.path) else {
            return status(number, E_NOT_FOUND);
        };
        let start = usize::try_from(handle.pos)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let mut count = usize::try_from(want)
            .unwrap_or(usize::MAX)
            .min(data.len() - start);
        if count == 0 {
            return status(number, 0);
        }
        let mut hangup = None;
        if let Some(cut) = &mut self.cut {
            if cut.left == 0 {
                hangup = Some(cut.half_reply);
            } else {
                count = count.min(usize::try_from(cut.left).unwrap_or(usize::MAX));
                cut.left -= count as u64;
            }
        }
        let reply = afc_packet(number, OP_DATA, &[], &data[start..start + count]);
        match hangup {
            Some(half) => {
                self.cut = None;
                Answer::Hangup(if half {
                    reply[..reply.len() / 2].to_vec()
                } else {
                    Vec::new()
                })
            }
            None => {
                handle.pos += count as u64;
                Answer::Send(reply)
            }
        }
    }
}

async fn read_afc(stream: &mut UnixStream) -> Option<(u64, u64, Vec<u8>, Vec<u8>)> {
    let mut header = [0u8; 40];
    stream.read_exact(&mut header).await.ok()?;
    let (total, head_len) = (word(&header, 8)?, word(&header, 16)?);
    if word(&header, 0)? != MAGIC || head_len < 40 || total < head_len {
        return None;
    }
    let mut head = vec![0u8; usize::try_from(head_len - 40).ok()?];
    stream.read_exact(&mut head).await.ok()?;
    let mut body = vec![0u8; usize::try_from(total - head_len).ok()?];
    stream.read_exact(&mut body).await.ok()?;
    Some((word(&header, 24)?, word(&header, 32)?, head, body))
}

async fn afc(mut stream: UnixStream, shared: Arc<Shared>, documents: bool) {
    let session = {
        let mut state = shared.state();
        state.afc.sessions += 1;
        state.afc.sessions
    };
    while let Some((number, op, head, body)) = read_afc(&mut stream).await {
        let request = (number, op, &head[..], &body[..]);
        let answer = shared.state().afc.handle(session, documents, request);
        match answer {
            Answer::Send(bytes) => {
                if stream.write_all(&bytes).await.is_err() {
                    break;
                }
            }
            Answer::Hangup(bytes) => {
                let _ = stream.write_all(&bytes).await;
                break;
            }
        }
    }
    // A real device frees what a vanished client left open.
    shared
        .state()
        .afc
        .handles
        .retain(|_, handle| handle.session != session);
}

// ---------------------------------------------------------------------------
// Fake usbmuxd
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct State {
    pub devices: Vec<Device>,
    pub pair_records: HashMap<String, Vec<u8>>,
    pub device_key_pem: Vec<u8>,
    /// Every mux request type and lockdown request seen, in order.
    pub log: Vec<String>,
    pub saved: Vec<(String, Vec<u8>)>,
    /// Udids whose pair record the host asked usbmuxd to delete.
    pub deleted: Vec<String>,
    /// Udid and host id of every lockdown `Unpair`.
    pub unpaired: Vec<(String, String)>,
    /// Answer `ListDevices` with half a packet and hang up.
    pub cut_device_list: bool,
    /// Answer every request with a header that claims fewer than 16 bytes.
    pub bad_header: bool,
    /// How long `Pair` and `Unpair` wait before answering.
    pub reply_delay: Duration,
    pub afc: Afc,
    pub backup: Backup,
    pub restored: Option<Restored>,
}

/// What the phone does when it is asked for a backup.
#[derive(Clone, Default)]
pub struct Backup {
    /// Messages of the protocol that the computer has to answer, for example to move something.
    pub orders: Vec<Value>,
    /// Paths below the folder with all backups, and contents.
    pub files: Vec<(String, Vec<u8>)>,
    /// Hangs up in the middle of the last file.
    pub cut: bool,
    /// Never says anything after the files.
    pub hang: bool,
    pub error: Option<(i64, &'static str)>,
    /// Paths that it asks for when it is restored.
    pub wanted: Vec<String>,
}

/// What a restore gave to the phone.
#[derive(Default)]
pub struct Restored {
    pub source: String,
    pub options: Dictionary,
    /// Absent if the computer did not have it.
    pub files: Vec<(String, Option<Vec<u8>>)>,
}

pub struct Shared {
    pub state: Mutex<State>,
    pub events: broadcast::Sender<Vec<u8>>,
    pub connections: Mutex<Vec<AbortHandle>>,
    /// Signalled when a `Pair` or `Unpair` request arrives.
    pub seen: Notify,
    /// Certificates that TLS clients presented, newest last.
    pub client_certs: Arc<Mutex<Vec<Vec<u8>>>>,
    tls: Arc<rustls::ServerConfig>,
}

impl Shared {
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("fake state poisoned")
    }
}

pub struct Fake {
    pub shared: Arc<Shared>,
    accept: JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.accept.abort();
        self.kick();
    }
}

/// Takes any client certificate, but still checks that the client owns its key.
#[derive(Debug)]
struct AnyClient {
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for AnyClient {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.seen
            .lock()
            .expect("client certs poisoned")
            .push(end_entity.as_ref().to_vec());
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[allow(deprecated)] // the replacement provider adds nothing a test needs
fn tls_config(seen: Arc<Mutex<Vec<Vec<u8>>>>) -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(crypto::ring::default_provider());
    let device = rcgen::generate_simple_self_signed(vec!["Device".to_owned()]).expect("cert");
    let key = PrivatePkcs8KeyDer::from(device.signing_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_client_cert_verifier(Arc::new(AnyClient { seen, provider }))
        .with_single_cert(vec![device.cert.der().clone()], key.into())
        .expect("server certificate");
    Arc::new(config)
}

impl Fake {
    pub fn bind(path: &Path) -> Self {
        let listener = UnixListener::bind(path).expect("bind fake usbmuxd");
        let client_certs = Arc::default();
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            events: broadcast::channel(64).0,
            connections: Mutex::default(),
            seen: Notify::new(),
            tls: tls_config(Arc::clone(&client_certs)),
            client_certs,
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

    pub fn with(self, devices: impl IntoIterator<Item = Device>) -> Self {
        self.shared.state().devices.extend(devices);
        self
    }

    /// Stores one record for every device present now.
    pub fn set_pair_record(&self, record: Vec<u8>) {
        let mut state = self.shared.state();
        let udids: Vec<_> = state.devices.iter().map(|d| d.udid.clone()).collect();
        for udid in udids {
            state.pair_records.insert(udid, record.clone());
        }
    }

    pub fn set_pair_record_for(&self, udid: &str, record: Vec<u8>) {
        self.shared
            .state()
            .pair_records
            .insert(udid.to_owned(), record);
    }

    pub fn attach(&self, device: Device) {
        let mut state = self.shared.state();
        let bytes = encode(Reply::Attached(device.attached()));
        state.devices.push(device);
        let _ = self.shared.events.send(bytes);
    }

    pub fn detach(&self, id: u32) {
        let mut state = self.shared.state();
        state.devices.retain(|d| d.id != id);
        let _ = self.shared.events.send(encode(Reply::Detached(id.into())));
    }

    /// Hangs up every open connection, like a restarting usbmuxd.
    pub fn kick(&self) {
        for handle in self.shared.connections.lock().expect("poisoned").drain(..) {
            handle.abort();
        }
    }

    pub fn log(&self) -> Vec<String> {
        self.shared.state().log.clone()
    }

    pub fn saved(&self) -> Vec<(String, Vec<u8>)> {
        self.shared.state().saved.clone()
    }

    pub fn deleted(&self) -> Vec<String> {
        self.shared.state().deleted.clone()
    }

    pub fn has_pair_record(&self, udid: &str) -> bool {
        self.shared.state().pair_records.contains_key(udid)
    }

    /// Adds a file to the AFC tree, with its folders. The path has no leading slash.
    pub fn file(&self, path: &str, data: Vec<u8>, mtime_ns: i64) {
        let data = Arc::new(data);
        self.node(path, Node::File { data, mtime_ns });
    }

    pub fn node(&self, path: &str, node: Node) {
        let mut state = self.shared.state();
        let mut folder = String::new();
        let parts: Vec<_> = path.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            folder = format!("{folder}/{part}");
            state
                .afc
                .tree
                .entry(folder.clone())
                .or_insert(Node::Dir { mtime_ns: 0 });
        }
        state.afc.tree.insert(format!("/{path}"), node);
    }

    pub fn afc_ops(&self) -> Vec<u64> {
        self.shared.state().afc.ops.clone()
    }

    pub fn cut_afc(&self, after_bytes: u64, half_reply: bool) {
        self.shared.state().afc.cut = Some(Cut {
            left: after_bytes,
            half_reply,
        });
    }
}

pub fn dict<const N: usize>(entries: [(&str, Value); N]) -> Dictionary {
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
        shared.state().log.push(name.clone());
        if shared.state().bad_header {
            // Claims a total size of 4, which cannot even hold the header.
            let _ = stream
                .write_all(&[4, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0])
                .await;
            return;
        }
        if name == "DeletePairRecord" {
            // The client library has no server-side decoding for this one.
            let id = packet
                .plist
                .get("PairRecordID")
                .and_then(Value::as_string)
                .unwrap_or_default()
                .to_owned();
            let code = {
                let mut state = shared.state();
                if state.pair_records.remove(&id).is_some() {
                    state.deleted.push(id);
                    0
                } else {
                    2
                }
            };
            if !send(&mut stream, Reply::Result(code), tag).await {
                return;
            }
            continue;
        }
        let ok = match Request::decode(&packet) {
            Ok(Request::ListDevices) => list(&mut stream, &shared, tag).await,
            Ok(Request::Listen) => return listen(stream, shared, tag).await,
            Ok(Request::ReadBuid) => send(&mut stream, Reply::Buid("TEST-BUID".into()), tag).await,
            Ok(Request::ReadPairRecord { pair_record_id }) => {
                let record = shared.state().pair_records.get(&pair_record_id).cloned();
                let reply = record.map_or(Reply::Result(2), Reply::PairRecord);
                send(&mut stream, reply, tag).await
            }
            Ok(Request::SavePairRecord {
                pair_record_id,
                pair_record_data,
                ..
            }) => {
                let id = pair_record_id.unwrap_or_default();
                {
                    let mut state = shared.state();
                    state.saved.push((id.clone(), pair_record_data.clone()));
                    state.pair_records.insert(id, pair_record_data);
                }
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
                    Some(device) if !serves(&device, port) => {
                        send(&mut stream, Reply::Result(3), tag).await
                    }
                    Some(device) => {
                        if send(&mut stream, Reply::Result(0), tag).await {
                            match port {
                                AFC_PORT => afc(stream, shared, false).await,
                                HOUSE_ARREST_PORT => house_arrest(stream, shared).await,
                                APPS_PORT => list_apps(stream).await,
                                BACKUP_PORT => {
                                    let _ = backup(stream, &shared).await;
                                }
                                DIAGNOSTICS_PORT => diagnostics(stream, &shared, &device).await,
                                _ => lockdown(stream, shared, device).await,
                            }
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

/// Which ports a device listens on.
fn serves(device: &Device, port: u16) -> bool {
    match port {
        LOCKDOWN_PORT => true,
        AFC_PORT | HOUSE_ARREST_PORT | APPS_PORT | BACKUP_PORT => device.trusted,
        DIAGNOSTICS_PORT => device.trusted && device.diagnostics.is_some(),
        _ => false,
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

// ---------------------------------------------------------------------------
// Lockdown and the services behind it
// ---------------------------------------------------------------------------

async fn read_lockdown<S: AsyncRead + Unpin>(stream: &mut S) -> Option<Dictionary> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await.ok()?;
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body).await.ok()?;
    plist::from_bytes(&body).ok()
}

async fn write_lockdown<S: AsyncWrite + Unpin>(stream: &mut S, message: Dictionary) -> bool {
    let mut body = Vec::new();
    if Value::Dictionary(message).to_writer_xml(&mut body).is_err() {
        return false;
    }
    let mut framed = (body.len() as u32).to_be_bytes().to_vec();
    framed.extend(body);
    stream.write_all(&framed).await.is_ok() && stream.flush().await.is_ok()
}

enum Next {
    Done,
    /// The device just agreed to a TLS session.
    Upgrade,
}

async fn lockdown(mut stream: UnixStream, shared: Arc<Shared>, device: Device) {
    if let Next::Upgrade = converse(&mut stream, &shared, &device, false).await {
        let acceptor = TlsAcceptor::from(shared.tls.clone());
        if let Ok(mut secure) = acceptor.accept(stream).await {
            converse(&mut secure, &shared, &device, true).await;
        }
    }
}

fn refusal(request: &str, error: &str) -> Dictionary {
    dict([("Request", request.into()), ("Error", error.into())])
}

fn trusted_value(request: &Dictionary, device: &Device) -> Dictionary {
    let text = |key: &str| request.get(key).and_then(Value::as_string);
    let value = match (text("Domain"), text("Key")) {
        (None, None) => Some(Value::Dictionary(device.root.clone())),
        (None, Some(key)) => device.root.get(key).cloned(),
        (Some("com.apple.mobile.battery"), _) => device.battery.clone().map(Value::Dictionary),
        (Some("com.apple.disk_usage"), _) => device.disk.clone().map(Value::Dictionary),
        _ => None,
    };
    match value {
        Some(value) => dict([("Request", "GetValue".into()), ("Value", value)]),
        None => refusal("GetValue", "MissingValue"),
    }
}

async fn converse<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    shared: &Shared,
    device: &Device,
    secure: bool,
) -> Next {
    while let Some(request) = read_lockdown(stream).await {
        let kind = request
            .get("Request")
            .and_then(Value::as_string)
            .unwrap_or("?")
            .to_owned();
        shared
            .state()
            .log
            .push(format!("lockdown {kind} {}", device.udid));
        let mut upgrade = false;
        let reply = match kind.as_str() {
            "GetValue" if device.trusted => trusted_value(&request, device),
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
            "StartSession" if device.trusted && secure => refusal("StartSession", "SessionActive"),
            "StartSession" if device.trusted => {
                upgrade = true;
                dict([
                    ("Request", "StartSession".into()),
                    ("EnableSessionSSL", true.into()),
                    ("SessionID", format!("SESSION-{}", device.udid).into()),
                ])
            }
            "StartSession" => dict([
                ("Request", "StartSession".into()),
                ("Error", device.session_error.into()),
            ]),
            "StopSession" => dict([("Request", "StopSession".into())]),
            "StartService" if device.trusted => start_service(&request, device),
            "Unpair" => {
                let host = request
                    .get("PairRecord")
                    .and_then(Value::as_dictionary)
                    .and_then(|record| record.get("HostID"))
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_owned();
                let delay = {
                    let mut state = shared.state();
                    state.unpaired.push((device.udid.clone(), host));
                    state.reply_delay
                };
                shared.seen.notify_one();
                sleep(delay).await;
                dict([("Request", "Unpair".into())])
            }
            "Pair" => {
                let delay = shared.state().reply_delay;
                shared.seen.notify_one();
                sleep(delay).await;
                match device.pair_error {
                    Some(error) => dict([("Request", "Pair".into()), ("Error", error.into())]),
                    None => dict([
                        ("Request", "Pair".into()),
                        ("EscrowBag", Value::Data(vec![1, 2, 3])),
                    ]),
                }
            }
            _ => dict([("Error", "MalformedCommand".into())]),
        };
        if !write_lockdown(stream, reply).await {
            return Next::Done;
        }
        if upgrade {
            return Next::Upgrade;
        }
    }
    Next::Done
}

fn start_service(request: &Dictionary, device: &Device) -> Dictionary {
    let service = request
        .get("Service")
        .and_then(Value::as_string)
        .unwrap_or_default();
    let port = match service {
        "com.apple.afc" => AFC_PORT,
        "com.apple.mobile.house_arrest" => HOUSE_ARREST_PORT,
        "com.apple.mobile.installation_proxy" => APPS_PORT,
        "com.apple.mobilebackup2" => BACKUP_PORT,
        "com.apple.mobile.diagnostics_relay" if device.diagnostics.is_some() => DIAGNOSTICS_PORT,
        _ => return refusal("StartService", "InvalidService"),
    };
    dict([
        ("Request", "StartService".into()),
        ("Service", service.into()),
        ("Port", u64::from(port).into()),
        ("EnableServiceSSL", false.into()),
    ])
}

/// Turns into a file session once an app was chosen that shares its documents.
async fn house_arrest(mut stream: UnixStream, shared: Arc<Shared>) {
    let Some(request) = read_lockdown(&mut stream).await else {
        return;
    };
    let text = |key: &str| request.get(key).and_then(Value::as_string);
    let shares =
        text("Command") == Some("VendDocuments") && text("Identifier") == Some("org.example.notes");
    let reply = if shares {
        dict([("Status", "Complete".into())])
    } else {
        dict([("Error", "InstallationLookupFailed".into())])
    };
    if write_lockdown(&mut stream, reply).await && shares {
        shared.state().afc.room = 3 << 20;
        afc(stream, shared, true).await;
    }
}

async fn read_message(stream: &mut UnixStream) -> Option<Value> {
    let size = stream.read_u32().await.ok()?;
    let mut body = vec![0; size as usize];
    stream.read_exact(&mut body).await.ok()?;
    plist::from_bytes(&body).ok()
}

async fn write_message(stream: &mut UnixStream, message: Vec<Value>) -> Option<()> {
    let mut body = Vec::new();
    plist::to_writer_binary(&mut body, &Value::Array(message)).ok()?;
    stream
        .write_u32(u32::try_from(body.len()).ok()?)
        .await
        .ok()?;
    stream.write_all(&body).await.ok()
}

/// Sends a backup the way a phone does: in its own order, and with all decisions its own.
async fn backup(mut stream: UnixStream, shared: &Shared) -> Option<()> {
    let plan = shared.state().backup.clone();
    let stream = &mut stream;
    let hello = vec![
        "DLMessageVersionExchange".into(),
        400u64.into(),
        0u64.into(),
    ];
    write_message(stream, hello).await?;
    read_message(stream).await?;
    write_message(stream, vec!["DLMessageDeviceReady".into()]).await?;
    read_message(stream).await?;
    let version = dict([
        ("MessageName", "Response".into()),
        ("ErrorCode", 0u64.into()),
        ("ProtocolVersion", Value::Real(2.1)),
    ]);
    let answer = vec!["DLMessageProcessMessage".into(), version.into()];
    write_message(stream, answer).await?;
    let request = read_message(stream).await?;
    let request = request.as_array()?.get(1)?.as_dictionary()?;
    let name = request.get("MessageName")?.as_string()?;
    shared.state().log.push(format!("backup {name}"));
    for order in plan.orders.clone() {
        write_message(stream, order.into_array()?).await?;
        let status = read_message(stream).await?;
        let code = status.as_array()?.get(1)?.as_signed_integer()?;
        shared.state().log.push(format!("backup status {code}"));
    }
    if name == "Restore" {
        let text = |key| Some(request.get(key)?.as_string()?.to_owned());
        let mut restored = Restored {
            source: text("SourceIdentifier")?,
            options: request.get("Options")?.as_dictionary()?.clone(),
            files: Vec::new(),
        };
        let wanted = plan
            .wanted
            .iter()
            .map(|path| path.as_str().into())
            .collect();
        let order = vec![
            "DLMessageDownloadFiles".into(),
            Value::Array(wanted),
            Value::Dictionary(Dictionary::new()),
            Value::Real(90.0),
        ];
        write_message(stream, order).await?;
        loop {
            let length = stream.read_u32().await.ok()?;
            if length == 0 {
                break;
            }
            let mut path = vec![0; length as usize];
            stream.read_exact(&mut path).await.ok()?;
            let (mut content, mut is_there) = (Vec::new(), true);
            loop {
                let length = stream.read_u32().await.ok()?;
                let mut part = vec![0; length as usize];
                stream.read_exact(&mut part).await.ok()?;
                match part[0] {
                    0x0c => content.extend_from_slice(&part[1..]),
                    0 => break,
                    _ => {
                        is_there = false;
                        break;
                    }
                }
            }
            let path = String::from_utf8(path).ok()?;
            restored.files.push((path, is_there.then_some(content)));
        }
        read_message(stream).await?;
        shared.state().restored = Some(restored);
        return finish(stream, &plan).await;
    }
    let total: usize = plan.files.iter().map(|(_, content)| content.len()).sum();
    let upload = vec![
        "DLMessageUploadFiles".into(),
        Value::Array(Vec::new()),
        Value::Real(80.0),
        (total as u64).into(),
    ];
    write_message(stream, upload).await?;
    let last = plan.files.len();
    for (number, (path, content)) in plan.files.iter().enumerate() {
        for text in ["/var/somewhere", path] {
            stream.write_u32(text.len() as u32).await.ok()?;
            stream.write_all(text.as_bytes()).await.ok()?;
        }
        for part in content.chunks(64 * 1024) {
            stream.write_u32(part.len() as u32 + 1).await.ok()?;
            stream.write_u8(0x0c).await.ok()?;
            if plan.cut && number + 1 == last {
                stream.write_all(&part[..part.len() / 2]).await.ok()?;
                return None;
            }
            stream.write_all(part).await.ok()?;
        }
        stream.write_u32(1).await.ok()?;
        stream.write_u8(0).await.ok()?;
    }
    stream.write_u32(0).await.ok()?;
    read_message(stream).await?;
    finish(stream, &plan).await
}

async fn finish(stream: &mut UnixStream, plan: &Backup) -> Option<()> {
    if plan.hang {
        std::future::pending::<()>().await;
    }
    let (code, text) = plan.error.unwrap_or((0, ""));
    let end = dict([
        ("MessageName", "Response".into()),
        ("ErrorCode", Value::Integer(code.into())),
        ("ErrorDescription", text.into()),
    ]);
    write_message(stream, vec!["DLMessageProcessMessage".into(), end.into()]).await?;
    // The computer hangs up.
    while read_message(stream).await.is_some() {}
    Some(())
}

async fn list_apps(mut stream: UnixStream) {
    if read_lockdown(&mut stream).await.is_none() {
        return;
    }
    let app = |name: &str, shares: Option<Value>| {
        let mut facts = dict([("CFBundleDisplayName", name.into())]);
        if let Some(shares) = shares {
            facts.insert("UIFileSharingEnabled".into(), shares);
        }
        Value::Dictionary(facts)
    };
    let found = dict([
        ("org.example.notes", app("notes", Some(true.into()))),
        ("org.example.old", app("Ärende", Some("YES".into()))),
        ("org.example.unnamed", app("", Some(true.into()))),
        ("org.example.no", app("No", Some(false.into()))),
        ("org.example.silent", app("Silent", None)),
    ]);
    write_lockdown(
        &mut stream,
        dict([("LookupResult", Value::Dictionary(found))]),
    )
    .await;
}

async fn diagnostics(mut stream: UnixStream, shared: &Shared, device: &Device) {
    while let Some(request) = read_lockdown(&mut stream).await {
        let kind = request
            .get("Request")
            .and_then(Value::as_string)
            .unwrap_or("?")
            .to_owned();
        shared
            .state()
            .log
            .push(format!("diagnostics {kind} {}", device.udid));
        let gauge = device.diagnostics.clone().unwrap_or_default();
        let reply = match kind.as_str() {
            "IORegistry" => dict([
                ("Status", "Success".into()),
                (
                    "Diagnostics",
                    Value::Dictionary(dict([("IORegistry", Value::Dictionary(gauge))])),
                ),
            ]),
            "Goodbye" => dict([("Status", "Success".into())]),
            _ => dict([("Status", "UnknownRequest".into())]),
        };
        if !write_lockdown(&mut stream, reply).await || kind == "Goodbye" {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// A pair record, and the host certificate in it as the client will present it.
pub struct Record {
    pub bytes: Vec<u8>,
    pub host_certificate: Vec<u8>,
}

/// A pairing record the client can parse. Nothing here matches a real device.
pub fn record(host_id: &str) -> Record {
    let cert =
        |name: &str| rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("cert");
    let (host, device) = (cert("host"), cert("device"));
    let pem = |c: &rcgen::CertifiedKey<rcgen::KeyPair>| Value::Data(c.cert.pem().into_bytes());
    let entries = dict([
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
        ("HostID", host_id.into()),
        ("WiFiMACAddress", "00:11:22:33:44:55".into()),
    ]);
    let mut bytes = Vec::new();
    Value::Dictionary(entries)
        .to_writer_xml(&mut bytes)
        .expect("serialize pair record");
    Record {
        bytes,
        host_certificate: host.cert.der().as_ref().to_vec(),
    }
}

pub fn pair_record() -> Vec<u8> {
    record("TEST-HOST").bytes
}

/// The device's public key as the real thing sends it. A small key keeps this quick.
pub fn device_key_pem() -> Vec<u8> {
    let private = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).expect("rsa key");
    rsa::RsaPublicKey::from(&private)
        .to_pkcs1_pem(LineEnding::LF)
        .expect("encode key")
        .into_bytes()
}

pub fn socket_in(dir: &TempDir) -> String {
    dir.path().join("usbmuxd").to_string_lossy().into_owned()
}

pub fn start(devices: impl IntoIterator<Item = Device>) -> (TempDir, Fake, orchard_usb::UsbBus) {
    let dir = TempDir::new().expect("tempdir");
    let path = socket_in(&dir);
    let fake = Fake::bind(Path::new(&path)).with(devices);
    (dir, fake, orchard_usb::UsbBus::at_socket(path))
}

/// Fails the test instead of hanging when `work` takes longer than `secs`.
pub async fn within<T>(secs: u64, work: impl std::future::Future<Output = T>) -> T {
    timeout(Duration::from_secs(secs), work)
        .await
        .expect("test step timed out")
}

/// Bytes that differ from place to place, so a misplaced chunk cannot go unnoticed.
pub fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend(state.to_le_bytes());
    }
    out.truncate(len);
    out
}
