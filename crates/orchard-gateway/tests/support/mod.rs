#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use orchard_gateway::{
    Action, Backend, BackendError, Bytes, Clip, Config, Device, Download, Gateway, ImageFormat,
    NoteKind, OfferFile, OfferState, OutNote, OutboxItem, Pairing, Running, Scope, Sink, TokenHash,
    Upload,
};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use sha2::{Digest, Sha256};
use tokio::io::DuplexStream;
use tokio::sync::{mpsc, watch};

pub const ALL: [Scope; 4] = [
    Scope::ClipboardSend,
    Scope::ClipboardGet,
    Scope::FilesSend,
    Scope::FilesGet,
];

#[derive(Clone, Copy, Default)]
pub enum Approve {
    #[default]
    Yes,
    No,
    Silence,
}

pub struct Offered {
    pub id: String,
    pub device: String,
    pub files: Vec<(String, u64)>,
    pub received: Vec<Option<Vec<u8>>>,
    pub state: OfferState,
}

pub struct Out {
    pub id: String,
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
    pub live: Option<DuplexStream>,
    /// What the item announces as its size, when that should differ from the data.
    pub claimed: Option<u64>,
    pub state: &'static str,
}

#[derive(Default)]
pub struct Inner {
    pub devices: HashMap<TokenHash, Device>,
    pub hashes: Vec<[u8; 32]>,
    pub next: u32,
    pub approve: Approve,
    pub enrolled: usize,
    /// Kind and bytes of everything delivered to the clipboard.
    pub clips: Vec<(&'static str, Vec<u8>)>,
    pub shared: Option<(String, Vec<u8>)>,
    pub offers: Vec<Offered>,
    pub offer_state: Option<OfferState>,
    pub outbox: Vec<Out>,
    pub aborted: usize,
    pub writes: usize,
    pub reads: usize,
    /// Ids that reached the backend from a path.
    pub seen: Vec<String>,
    /// Slows finishing, clipboard delivery and enrolling.
    pub delay: Duration,
    pub asked_from: Vec<std::net::IpAddr>,
    pub notes: Vec<(NoteKind, String)>,
    pub acted: Vec<Action>,
}

pub struct Memory {
    pub inner: Arc<Mutex<Inner>>,
    revoked: watch::Sender<Vec<String>>,
    /// Clipboard delivery waits while this is false.
    pub open: watch::Sender<bool>,
}

impl Memory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::default(),
            revoked: watch::channel(Vec::new()).0,
            open: watch::channel(true).0,
        })
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    pub fn add_device(&self, scopes: &[Scope]) -> (Device, String) {
        let mut inner = self.state();
        inner.next += 1;
        let token = format!("test-token-{}", inner.next);
        let device = Device {
            id: format!("d{}", inner.next),
            name: "Test phone".into(),
            scopes: scopes.to_vec(),
        };
        let hash = TokenHash::from_bytes(Sha256::digest(token.as_bytes()).into());
        inner.devices.insert(hash, device.clone());
        (device, token)
    }

    pub fn revoke(&self, device: &str) {
        self.state().devices.retain(|_, d| d.id != device);
        self.revoked.send_modify(|ids| ids.push(device.to_owned()));
    }

    pub fn offer_answer(&self, state: OfferState) {
        self.state().offer_state = Some(state);
    }

    pub fn put_outbox(&self, name: &str, content_type: &str, data: &[u8]) -> String {
        let mut inner = self.state();
        let id = format!("i{}", inner.outbox.len() + 1);
        inner.outbox.push(Out {
            id: id.clone(),
            name: name.into(),
            content_type: content_type.into(),
            data: data.to_vec(),
            live: None,
            claimed: None,
            state: "pending",
        });
        id
    }

    /// An item whose bytes the test feeds by hand.
    pub fn put_live(&self, name: &str, size: usize) -> (String, DuplexStream) {
        let (mine, theirs) = tokio::io::duplex(64 * 1024);
        let id = self.put_outbox(name, "application/octet-stream", &vec![0; size]);
        self.state().outbox.last_mut().unwrap().live = Some(theirs);
        (id, mine)
    }
}

struct Part {
    memory: Arc<Mutex<Inner>>,
    offer: usize,
    index: usize,
    buffer: Vec<u8>,
    done: bool,
}

#[async_trait]
impl Sink for Part {
    async fn write(&mut self, chunk: Bytes) -> Result<(), BackendError> {
        self.buffer.extend_from_slice(&chunk);
        self.memory.lock().unwrap().writes += 1;
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<(), BackendError> {
        let delay = self.memory.lock().unwrap().delay;
        tokio::time::sleep(delay).await;
        self.done = true;
        let data = std::mem::take(&mut self.buffer);
        self.memory.lock().unwrap().offers[self.offer].received[self.index] = Some(data);
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if !self.done {
            self.memory.lock().unwrap().aborted += 1;
        }
    }
}

#[async_trait]
impl Backend for Memory {
    fn computer_name(&self) -> String {
        "Test-Rechner ✓".into()
    }

    async fn device(&self, token: &TokenHash) -> Option<Device> {
        self.state().devices.get(token).cloned()
    }

    async fn revoked(&self, device: &str) {
        let mut ids = self.revoked.subscribe();
        loop {
            if ids.borrow_and_update().iter().any(|id| id == device) {
                return;
            }
            if ids.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    async fn approve_pairing(
        &self,
        _name: &str,
        from: std::net::IpAddr,
    ) -> Result<Option<Vec<Scope>>, BackendError> {
        self.state().asked_from.push(from);
        let approve = self.state().approve;
        match approve {
            Approve::Yes => Ok(Some(ALL.to_vec())),
            Approve::No => Ok(None),
            Approve::Silence => std::future::pending().await,
        }
    }

    async fn enroll(
        &self,
        name: &str,
        token: &TokenHash,
        scopes: &[Scope],
    ) -> Result<Device, BackendError> {
        let delay = self.state().delay;
        tokio::time::sleep(delay).await;
        let mut inner = self.state();
        inner.next += 1;
        inner.enrolled += 1;
        inner.hashes.push(*token.as_bytes());
        let device = Device {
            id: format!("d{}", inner.next),
            name: name.into(),
            scopes: scopes.to_vec(),
        };
        inner.devices.insert(token.clone(), device.clone());
        Ok(device)
    }

    async fn clipboard_in(&self, _: &Device, clip: Clip) -> Result<(), BackendError> {
        let entry = match clip {
            Clip::Text(t) => ("text", t.into_bytes()),
            Clip::Url(u) => ("url", u.into_bytes()),
            Clip::Image { data, .. } => ("image", data.to_vec()),
        };
        let (delay, mut open) = (self.state().delay, self.open.subscribe());
        let _ = open.wait_for(|open| *open).await;
        tokio::time::sleep(delay).await;
        self.state().clips.push(entry);
        Ok(())
    }

    async fn clipboard_out(&self, _: &Device) -> Result<Option<Clip>, BackendError> {
        self.state().reads += 1;
        Ok(self
            .state()
            .shared
            .clone()
            .map(|(kind, data)| match kind.as_str() {
                "image/png" => Clip::Image {
                    format: ImageFormat::Png,
                    data: data.into(),
                },
                _ => Clip::Text(String::from_utf8(data).unwrap()),
            }))
    }

    async fn offer(
        &self,
        device: &Device,
        files: Vec<OfferFile>,
    ) -> Result<(String, OfferState), BackendError> {
        let mut inner = self.state();
        let state = inner.offer_state.unwrap_or(OfferState::Accepted);
        let id = format!("o{}", inner.offers.len());
        inner.offers.push(Offered {
            id: id.clone(),
            device: device.id.clone(),
            received: files.iter().map(|_| None).collect(),
            files: files
                .into_iter()
                .map(|f| (f.name, f.size.unwrap_or(0)))
                .collect(),
            state,
        });
        Ok((id, state))
    }

    async fn offer_state(&self, device: &Device, offer: &str) -> Result<OfferState, BackendError> {
        let mut inner = self.state();
        inner.seen.push(offer.into());
        let found = inner
            .offers
            .iter()
            .find(|o| o.id == offer && o.device == device.id);
        found.map(|o| o.state).ok_or(BackendError::NotFound)
    }

    async fn upload(
        &self,
        device: &Device,
        offer: &str,
        index: usize,
        _: Option<u64>,
    ) -> Result<Upload, BackendError> {
        let mut inner = self.state();
        inner.seen.push(offer.into());
        let at = inner
            .offers
            .iter()
            .position(|o| o.id == offer && o.device == device.id)
            .ok_or(BackendError::NotFound)?;
        let o = &inner.offers[at];
        if o.state != OfferState::Accepted {
            return Err(BackendError::Refused("The offer is not accepted."));
        }
        let size = o.files.get(index).ok_or(BackendError::NotFound)?.1;
        if o.received[index].is_some() {
            return Ok(Upload::Finished);
        }
        Ok(Upload::Receive {
            size: Some(size),
            sink: Box::new(Part {
                memory: self.inner.clone(),
                offer: at,
                index,
                buffer: Vec::new(),
                done: false,
            }),
        })
    }

    async fn note_in(&self, _: &Device, kind: NoteKind, text: String) -> Result<(), BackendError> {
        self.state().notes.push((kind, text));
        Ok(())
    }

    async fn notes_out(&self, _: &Device) -> Result<Vec<OutNote>, BackendError> {
        let note = |(at, (kind, text)): (usize, &(NoteKind, String))| OutNote {
            id: format!("n{at}"),
            kind: *kind,
            text: text.clone(),
        };
        Ok(self.state().notes.iter().enumerate().map(note).collect())
    }

    async fn note_taken(&self, _: &Device, note: &str) -> Result<(), BackendError> {
        self.state().seen.push(note.into());
        Ok(())
    }

    async fn control(&self, _: &Device, action: Action) -> Result<String, BackendError> {
        self.state().acted.push(action);
        Ok("Done.".into())
    }

    async fn resources(&self, _: &Device) -> Result<Vec<String>, BackendError> {
        Ok(vec!["Load: 1".into(), "Memory: 2".into()])
    }

    async fn outbox(&self, _: &Device) -> Result<Vec<OutboxItem>, BackendError> {
        let inner = self.state();
        Ok(inner
            .outbox
            .iter()
            .filter(|o| o.state == "pending")
            .map(|o| OutboxItem {
                id: o.id.clone(),
                name: o.name.clone(),
                size: o.claimed.unwrap_or(o.data.len() as u64),
                content_type: o.content_type.clone(),
            })
            .collect())
    }

    async fn download(&self, _: &Device, item: &str) -> Result<Download, BackendError> {
        let mut inner = self.state();
        inner.seen.push(item.into());
        let o = inner
            .outbox
            .iter_mut()
            .find(|o| o.id == item && o.state == "pending")
            .ok_or(BackendError::NotFound)?;
        let body: Box<dyn tokio::io::AsyncRead + Send + Unpin> = match o.live.take() {
            Some(live) => Box::new(live),
            None => Box::new(std::io::Cursor::new(o.data.clone())),
        };
        Ok(Download {
            name: o.name.clone(),
            size: o.claimed.unwrap_or(o.data.len() as u64),
            content_type: o.content_type.clone(),
            body,
        })
    }

    async fn saved(&self, _: &Device, item: &str) -> Result<(), BackendError> {
        self.mark(item, "saved")
    }

    async fn decline(&self, _: &Device, item: &str) -> Result<(), BackendError> {
        self.mark(item, "declined")
    }
}

impl Memory {
    fn mark(&self, item: &str, state: &'static str) -> Result<(), BackendError> {
        let mut inner = self.state();
        inner.seen.push(item.into());
        let o = inner
            .outbox
            .iter_mut()
            .find(|o| o.id == item)
            .ok_or(BackendError::NotFound)?;
        o.state = state;
        Ok(())
    }
}

pub struct Pki {
    pub ca_pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Pki {
    pub fn new() -> Self {
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        params
            .distinguished_name
            .push(DnType::CommonName, "Test CA");
        let key = KeyPair::generate().unwrap();
        let ca_pem = params.self_signed(&key).unwrap().pem();
        Self {
            ca_pem,
            issuer: Issuer::new(params, key),
        }
    }

    /// A certificate for 127.0.0.1, written as PEM files.
    pub fn issue(&self, certificate: &Path, key: &Path) {
        let params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
        let pair = KeyPair::generate().unwrap();
        let cert = params.signed_by(&pair, &self.issuer).unwrap();
        std::fs::write(certificate, cert.pem()).unwrap();
        std::fs::write(key, pair.serialize_pem()).unwrap();
    }

    pub fn client(&self) -> reqwest::Client {
        install_provider();
        let ca = reqwest::Certificate::from_pem(self.ca_pem.as_bytes()).unwrap();
        reqwest::Client::builder()
            .tls_certs_only([ca])
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap()
    }
}

pub struct Harness {
    pub running: Option<Running>,
    pub addr: SocketAddr,
    pub backend: Arc<Memory>,
    pub pairing: Pairing,
    pub pki: Pki,
    pub dir: tempfile::TempDir,
    pub client: reqwest::Client,
}

impl Harness {
    pub async fn start() -> Self {
        Self::with(|_| {}).await
    }

    pub async fn with(edit: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pki = Pki::new();
        pki.issue(&dir.path().join("cert.pem"), &dir.path().join("key.pem"));
        let pairing = Pairing::default();
        let mut config = Config::new(
            vec!["127.0.0.1:0".parse().unwrap()],
            dir.path().join("cert.pem"),
            dir.path().join("key.pem"),
            pairing.clone(),
        );
        edit(&mut config);
        let backend = Memory::new();
        let running = Gateway::start(config, backend.clone()).await.unwrap();
        Self {
            addr: running.addresses()[0],
            running: Some(running),
            backend,
            pairing,
            client: pki.client(),
            pki,
            dir,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("https://{}{path}", self.addr)
    }

    pub fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
    ) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.url(path))
            .bearer_auth(token)
    }

    pub fn get(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, path, token)
    }

    pub fn post(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path, token)
    }

    pub fn put(&self, path: &str, token: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::PUT, path, token)
    }

    pub fn device(&self, scopes: &[Scope]) -> (Device, String) {
        self.backend.add_device(scopes)
    }
}

/// A body the test feeds chunk by chunk.
pub fn trickle() -> (mpsc::Sender<Vec<u8>>, reqwest::Body) {
    let (sender, receiver) = mpsc::channel::<Vec<u8>>(4);
    let stream = futures::stream::unfold(receiver, |mut rx| async {
        rx.recv()
            .await
            .map(|chunk| (Ok::<_, std::io::Error>(chunk), rx))
    });
    (sender, reqwest::Body::wrap_stream(stream))
}

/// reqwest without a bundled provider needs one installed. A second install is harmless.
#[expect(deprecated, reason = "the ring provider only has this constructor")]
pub fn install_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Collects what `tracing` writes.
#[derive(Clone, Default)]
pub struct LogSink(pub std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogSink {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}
