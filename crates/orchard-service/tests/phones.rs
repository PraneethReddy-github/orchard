//! A phone that talks HTTPS to the service, over an in-memory clipboard.
#![cfg(feature = "simulation")]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_clipboard::{Clipboard, Content, Fake};
use orchard_core::protocol::{
    ExchangeState, Exchanged, Rights, Snapshot, Wireless as Shown, WirelessProblem, WirelessState,
};
use orchard_core::protocol::{Grant, NoteKind};
use orchard_core::store::{ClipboardSettings, Route, Settings, Store, WirelessSettings};
use orchard_service::exchange::Exchange;
use orchard_service::hub::{Hub, Timing};
use orchard_service::notes::Notes;
use orchard_service::pasteboard::Pasteboard;
use orchard_service::simulation::SimulatedBus;
use orchard_service::wireless::Wireless;
use rcgen::{CertificateParams, KeyPair};
use reqwest::{Body, Client, Method, Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinSet;

const EVERYTHING: Rights = Rights {
    send_clipboard: true,
    get_clipboard: true,
    send_files: true,
    get_files: true,
    without_asking: false,
    notes: true,
};

struct Desk {
    dir: tempfile::TempDir,
    fake: Fake,
    hub: Arc<Hub>,
    store: Arc<Mutex<Store>>,
    pasteboard: Arc<Pasteboard>,
    exchange: Arc<Exchange>,
    updates: watch::Receiver<Snapshot>,
    tasks: JoinSet<()>,
}

impl Desk {
    /// Everything but the network.
    fn new() -> Self {
        Self::over(tempfile::tempdir().unwrap())
    }

    fn over(dir: tempfile::TempDir) -> Self {
        let store = Store::open(&dir.path().join("orchard.db")).unwrap();
        let store = Arc::new(Mutex::new(store));
        let bus = Arc::new(SimulatedBus::default());
        let hub = Hub::new(bus, store.clone(), Timing::default(), true).unwrap();
        let fake = Fake::new();
        let screen = fake.clone();
        let open = move || Ok(Arc::new(screen.clone()) as Arc<dyn Clipboard>);
        let file = dir.path().join("clips.db");
        let pasteboard = Pasteboard::new(hub.clone(), store.clone(), file, Box::new(open)).unwrap();
        let exchange = Exchange::new(
            hub.clone(),
            store.clone(),
            pasteboard.clone(),
            dir.path().join("received"),
            dir.path().join("outgoing"),
        )
        .unwrap();
        let mut tasks = JoinSet::new();
        tasks.spawn(pasteboard.clone().run());
        let updates = hub.subscribe();
        Self {
            dir,
            fake,
            hub,
            store,
            pasteboard,
            exchange,
            updates,
            tasks,
        }
    }

    fn save(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.store.lock().unwrap().settings().unwrap();
        change(&mut settings);
        self.hub.save_settings(&settings).unwrap();
        self.pasteboard.configure().unwrap();
    }

    fn listen(&mut self, tailscale: &Path) {
        let folder = self.dir.path().join("certificate");
        let (hub, exchange) = (&self.hub, self.exchange.clone());
        let wireless = Wireless::new(hub, exchange, folder, tailscale.into());
        self.tasks.spawn(wireless.run());
    }

    /// Switches the connection on with a certificate of its own.
    async fn open(&mut self) -> Phone {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec!["localhost".into()]).unwrap();
        let certificate = params.self_signed(&key).unwrap();
        let files = ["test.crt", "test.key"].map(|name| self.dir.path().join(name));
        std::fs::write(&files[0], certificate.pem()).unwrap();
        std::fs::write(&files[1], key.serialize_pem()).unwrap();
        let [certificate_file, key_file] = files.map(|f| f.to_str().unwrap().to_owned());
        self.save(|settings| {
            settings.wireless = WirelessSettings {
                on: true,
                route: Route::Own {
                    host: "localhost".into(),
                    certificate: certificate_file,
                    key: key_file,
                },
                port: free_port(),
                folder: None,
            };
        });
        self.listen(Path::new("/nonexistent"));
        let shown = self
            .until(|w| matches!(w.state, WirelessState::On { .. }))
            .await;
        let WirelessState::On { address, untrusted } = shown.state else {
            unreachable!()
        };
        // Nobody but this test knows the certificate, and the person has to learn that.
        assert!(untrusted.is_some());
        let root = reqwest::Certificate::from_pem(certificate.pem().as_bytes()).unwrap();
        #[expect(deprecated, reason = "the ring provider only has this constructor")]
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder().tls_certs_only([root]).build().unwrap();
        Phone {
            client,
            address,
            token: String::new(),
        }
    }

    async fn until(&mut self, wanted: impl Fn(&Shown) -> bool) -> Shown {
        let found = self.updates.wait_for(|s| wanted(&s.wireless));
        let is_found = tokio::time::timeout(Duration::from_secs(10), found)
            .await
            .is_ok();
        let shown = self.updates.borrow().wireless.clone();
        assert!(is_found, "the expected state never arrived, only {shown:?}");
        shown
    }

    async fn pair(&mut self, phone: &mut Phone, rights: Rights) -> String {
        let (code, _) = self.exchange.pairing_code().unwrap();
        let body = json!({ "code": code, "name": "Mara’s iPhone" });
        let asking = tokio::spawn(phone.request(Method::POST, "pair", Some(body)));
        let shown = self.until(|w| w.request.is_some()).await;
        let request = shown.request.unwrap();
        assert_eq!(request.name, "Mara’s iPhone");
        assert!(request.from == "127.0.0.1" || request.from == "::1");
        self.exchange
            .answer_phone(request.request, Some(rights), None)
            .unwrap();
        let answer = asking.await.unwrap().text().await.unwrap();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        phone.token = answer["token"].as_str().unwrap().into();
        self.until(|w| w.request.is_none() && w.phones.len() == 1)
            .await;
        answer["device"].as_str().unwrap().into()
    }

    fn received(&self) -> Vec<(String, Vec<u8>)> {
        let Ok(folder) = std::fs::read_dir(self.dir.path().join("received")) else {
            return Vec::new();
        };
        let mut files: Vec<_> = folder
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                (name, std::fs::read(path).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    fn write(&self, name: &str, content: &[u8]) -> String {
        let path = self.dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().into()
    }

    fn exchanged(&self) -> Vec<Exchanged> {
        self.updates.borrow().wireless.exchanges.clone()
    }
}

struct Phone {
    client: Client,
    address: String,
    token: String,
}

impl Phone {
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> impl Future<Output = Response> + Send + use<> {
        let mut request = self
            .client
            .request(method, format!("{}/v1/{path}", self.address))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        async move { request.send().await.unwrap() }
    }

    async fn json(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let answer = self.request(method, path, body).await;
        let status = answer.status();
        let text = answer.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn upload(&self, offer: &str, index: usize, content: &[u8]) -> (StatusCode, Value) {
        let answer = self
            .client
            .put(format!(
                "{}/v1/offers/{offer}/files/{}",
                self.address,
                index + 1
            ))
            .bearer_auth(&self.token)
            .body(Body::from(content.to_vec()))
            .send()
            .await
            .unwrap();
        (
            answer.status(),
            serde_json::from_str(&answer.text().await.unwrap()).unwrap(),
        )
    }

    async fn paste(&self, kind: &str, content: impl Into<Body>) -> StatusCode {
        let request = self
            .client
            .post(format!("{}/v1/clipboard", self.address))
            .bearer_auth(&self.token)
            .header("content-type", kind)
            .body(content);
        request.send().await.unwrap().status()
    }
}

/// Below the ports that the system gives to connections, because one of those could take it
/// before the service listens. The process number keeps test programs apart.
fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let step = std::process::id() * 50 + NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 10_000 + u16::try_from(step % 20_000).unwrap();
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

fn text_of(fake: &Fake) -> Option<String> {
    match fake.read(1 << 20).unwrap()?.content {
        Content::Text(text) | Content::Link(text) => Some(text),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_listens_before_it_is_switched_on_and_after_it_is_switched_off() {
    let mut desk = Desk::new();
    assert!(desk.exchange.pairing_code().is_err());
    let phone = desk.open().await;
    let (_, port) = phone.address.rsplit_once(':').unwrap();
    let port: u16 = port.parse().unwrap();
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    desk.save(|settings| settings.wireless.on = false);
    desk.until(|w| w.state == WirelessState::Off).await;
    // Programs that other tests start right now share the socket until they run. Nobody accepts
    // connections on it any more, and it is gone in a moment.
    let started = std::time::Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(started.elapsed() < Duration::from_secs(1), "still open");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_is_paired_only_with_an_answer_and_removed_at_once() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    assert_eq!(phone.json(Method::GET, "hello", None).await.0, 401);

    // A refusal at the computer.
    let (code, _) = desk.exchange.pairing_code().unwrap();
    let body = json!({ "code": code, "name": "Stranger" });
    let asking = tokio::spawn(phone.request(Method::POST, "pair", Some(body)));
    let shown = desk.until(|w| w.request.is_some()).await;
    let request = shown.request.unwrap().request;
    desk.exchange.answer_phone(request, None, None).unwrap();
    assert_eq!(asking.await.unwrap().status(), 403);
    assert!(
        desk.exchange
            .answer_phone(request, Some(EVERYTHING), None)
            .is_err()
    );

    let rights = Rights {
        get_files: false,
        ..EVERYTHING
    };
    let id = desk.pair(&mut phone, rights).await;
    let (status, hello) = phone.json(Method::GET, "hello", None).await;
    assert_eq!(
        (status, hello["device"].as_str()),
        (StatusCode::OK, Some(&*id))
    );
    assert_eq!(phone.json(Method::GET, "outbox", None).await.0, 403);

    // The store knows the phone after a restart, but not its token.
    let stored = desk.store.lock().unwrap().phones().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].0.rights, rights);
    let file = std::fs::read(desk.dir.path().join("orchard.db-wal")).unwrap();
    assert!(
        !file
            .windows(phone.token.len())
            .any(|w| w == phone.token.as_bytes())
    );

    desk.exchange.remove_phone(&id).unwrap();
    assert_eq!(phone.json(Method::GET, "hello", None).await.0, 401);
    // Noting when it was seen must not bring it back.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(desk.store.lock().unwrap().phones().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clipboard_goes_both_ways_but_only_when_it_is_shared() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    desk.pair(&mut phone, EVERYTHING).await;

    let text = "Grüße 🚆\nsecond line";
    assert_eq!(phone.paste("text/plain", text).await, 200);
    assert_eq!(text_of(&desk.fake).as_deref(), Some(text));
    // There is no history, so nothing is kept.
    assert_eq!(desk.pasteboard.page("", 0, 10).unwrap(), []);

    let copied = Content::Text("from the desktop".into());
    desk.fake.copy_external(&copied, false).unwrap();
    let get = || phone.request(Method::GET, "clipboard", None);
    assert_eq!(get().await.status(), 409);
    desk.exchange.share_clipboard(Some(5)).unwrap();
    assert_eq!(get().await.text().await.unwrap(), "from the desktop");

    // Secrets and private mode win over sharing.
    let secret = Content::Text("hunter2".into());
    desk.fake.copy_external(&secret, true).unwrap();
    let answer = get().await;
    assert_eq!(answer.status(), 409);
    assert!(!answer.text().await.unwrap().contains("hunter2"));
    desk.fake.copy_external(&copied, false).unwrap();
    desk.pasteboard.set_private(true, None).unwrap();
    assert_eq!(get().await.status(), 409);
    desk.pasteboard.set_private(false, None).unwrap();
    desk.exchange.share_clipboard(None).unwrap();
    assert_eq!(get().await.status(), 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_entry_is_shared_without_the_rest() {
    let mut desk = Desk::new();
    desk.save(|settings| {
        settings.clipboard = ClipboardSettings {
            history: true,
            ..ClipboardSettings::default()
        };
    });
    let mut phone = desk.open().await;
    desk.pair(&mut phone, EVERYTHING).await;
    assert_eq!(phone.paste("text/plain", "first").await, 200);
    let kept = desk.pasteboard.page("", 0, 10).unwrap();
    assert_eq!(kept[0].origin.as_deref(), Some("Mara’s iPhone"));
    desk.pasteboard.add_text("second".into()).unwrap();
    desk.exchange.share_clip(kept[0].id).unwrap();
    let shared = desk.until(|w| w.shared.is_some()).await.shared.unwrap();
    assert!(shared.once);
    let got = phone.request(Method::GET, "clipboard", None).await;
    assert_eq!(got.text().await.unwrap(), "first");
    // It ends soon after it was fetched.
    let later = desk
        .until(|w| w.shared.is_some_and(|s| s.until < shared.until))
        .await;
    assert!(later.shared.unwrap().until <= shared.until - 5 * 60_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_from_a_phone_arrive_whole_after_an_answer_and_never_replace_others() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let files = json!({ "files": [
        { "name": "../../photo.jpg", "size": 5 },
        { "name": "notes.txt", "size": 3 },
    ] });
    let (_, offered) = phone
        .json(Method::POST, "offers", Some(files.clone()))
        .await;
    assert_eq!(offered["state"], "waiting");
    let offer = offered["offer"].as_str().unwrap().to_owned();
    assert_eq!(phone.upload(&offer, 0, b"hello").await.0, 409);
    assert!(desk.received().is_empty());

    desk.exchange.answer_offer(&offer, true).unwrap();
    let (_, state) = phone
        .json(Method::GET, &format!("offers/{offer}"), None)
        .await;
    assert_eq!(state["state"], "accepted");
    // A wrong size leaves nothing behind.
    assert_eq!(phone.upload(&offer, 0, b"hell").await.0, 400);
    assert!(desk.received().is_empty());
    assert_eq!(phone.upload(&offer, 0, b"hello").await.0, 200);
    // Once more, as after a lost answer.
    assert_eq!(phone.upload(&offer, 0, b"hello").await.0, 200);
    let name = desk.received()[0].0.clone();
    assert!(!name.contains('/') && name.ends_with("photo.jpg"), "{name}");
    assert_eq!(desk.received().len(), 1);
    assert_eq!(phone.upload(&offer, 1, b"abc").await.0, 200);
    assert_eq!(phone.upload(&offer, 2, b"abc").await.0, 404);
    let done = desk
        .until(|w| w.exchanges[0].state == ExchangeState::Done)
        .await;
    assert_eq!(
        (done.exchanges[0].done_files, done.exchanges[0].done_bytes),
        (2, 8)
    );

    // From now on without a question, and with the same names again.
    let rights = Rights {
        without_asking: true,
        ..EVERYTHING
    };
    desk.exchange.change_phone(&id, "Mara", rights).unwrap();
    let (_, offered) = phone.json(Method::POST, "offers", Some(files)).await;
    assert_eq!(offered["state"], "accepted");
    let offer = offered["offer"].as_str().unwrap();
    assert_eq!(phone.upload(offer, 1, b"xyz").await.0, 200);
    let received = desk.received();
    assert!(received.contains(&("notes.txt".into(), b"abc".into())));
    assert!(received.contains(&("notes (2).txt".into(), b"xyz".into())));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exchange_survives_a_restart() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let files = json!({ "files": [{ "name": "a", "size": 1 }, { "name": "b", "size": 1 }] });
    let (_, offered) = phone.json(Method::POST, "offers", Some(files)).await;
    let offer = offered["offer"].as_str().unwrap().to_owned();
    desk.exchange.answer_offer(&offer, true).unwrap();
    assert_eq!(phone.upload(&offer, 0, b"1").await.0, 200);
    let path = desk.write("later.pdf", b"pdf");
    desk.exchange.send_files(&id, &[path]).unwrap();

    let token = phone.token.clone();
    let Desk { dir, mut tasks, .. } = desk;
    tasks.shutdown().await;
    let mut desk = Desk::over(dir);
    let mut phone = desk.open().await;
    phone.token = token;
    assert_eq!(phone.upload(&offer, 1, b"2").await.0, 200);
    let (_, outbox) = phone.json(Method::GET, "outbox", None).await;
    assert_eq!(outbox["items"][0]["name"], "later.pdf");
    assert_eq!(desk.received().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_goes_to_the_phone_as_one_file_that_is_removed_afterwards() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let folder = desk.dir.path().join("Trip");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("plan.txt"), b"left, then right").unwrap();
    let folder = folder.to_str().unwrap().to_owned();
    let packed = || {
        let files = std::fs::read_dir(desk.dir.path().join("outgoing")).unwrap();
        files.count()
    };

    // One of several that cannot be sent leaves nothing behind.
    let both = [folder.clone(), "/nonexistent".into()];
    assert!(desk.exchange.send_files(&id, &both).is_err());
    assert!(desk.exchange.send_files(&id, &["/".into()]).is_err());
    let own = desk.dir.path().to_str().unwrap().to_owned();
    let refused = desk.exchange.send_files(&id, &[own]).unwrap_err();
    assert!(refused.message.contains("Orchard's own data"));

    desk.exchange
        .send_files(&id, std::slice::from_ref(&folder))
        .unwrap();
    assert_eq!(packed(), 1);
    let (_, outbox) = phone.json(Method::GET, "outbox", None).await;
    assert_eq!(outbox["items"][0]["name"], "Trip.zip");
    let path = format!("outbox/{}", outbox["items"][0]["item"].as_str().unwrap());
    let got = phone.request(Method::GET, &path, None).await;
    let content = got.bytes().await.unwrap();
    assert!(content.starts_with(b"PK"));
    assert!(content.windows(16).any(|part| part == b"left, then right"));
    let saved = format!("{path}/saved");
    assert_eq!(phone.json(Method::POST, &saved, None).await.0, 200);
    assert_eq!(packed(), 0);
    assert_eq!(phone.json(Method::POST, &saved, None).await.0, 200);

    // The same when it is taken back, or the phone loses its access.
    desk.exchange
        .send_files(&id, std::slice::from_ref(&folder))
        .unwrap();
    let last = desk.exchanged()[0].id.clone();
    desk.exchange.remove_exchange(&last).unwrap();
    assert_eq!(packed(), 0);
    desk.exchange.send_files(&id, &[folder]).unwrap();
    desk.exchange.remove_phone(&id).unwrap();
    assert_eq!(packed(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_counts_as_saved_only_when_the_phone_says_so() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let content = vec![7u8; 300_000];
    let paths = [
        desk.write("Ticket ü.pdf", &content),
        desk.write("changing.txt", b"before"),
        desk.write("unwanted.txt", b"no"),
    ];
    assert!(desk.exchange.send_files("nobody", &paths).is_err());
    desk.exchange.send_files(&id, &paths).unwrap();
    let (_, outbox) = phone.json(Method::GET, "outbox", None).await;
    let item = |index: usize| outbox["items"][index]["item"].as_str().unwrap().to_owned();
    assert_eq!(outbox["items"][0]["name"], "Ticket ü.pdf");
    let saved = format!("outbox/{}/saved", item(0));
    assert_eq!(phone.json(Method::POST, &saved, None).await.0, 409);
    let path = format!("outbox/{}", item(0));
    let got = phone.request(Method::GET, &path, None).await;
    assert_eq!(got.bytes().await.unwrap(), content);
    assert_eq!(desk.exchanged()[0].done_files, 0);
    assert_eq!(phone.json(Method::POST, &saved, None).await.0, 200);
    assert_eq!(phone.json(Method::POST, &saved, None).await.0, 200);
    assert_eq!(
        desk.until(|w| w.exchanges[0].done_files == 1)
            .await
            .exchanges
            .len(),
        1
    );

    // Another content than the one that was chosen is never sent.
    desk.write("changing.txt", b"after it was sent");
    let path = format!("outbox/{}", item(1));
    let (status, answer) = phone.json(Method::GET, &path, None).await;
    assert_eq!(status, 409);
    assert!(answer["message"].as_str().unwrap().contains("changed"));

    // And it does not keep the phone from the others.
    let (_, listed) = phone.json(Method::GET, "outbox", None).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    let path = format!("outbox/{}", item(2));
    assert_eq!(phone.json(Method::DELETE, &path, None).await.0, 200);
    let exchange = desk.exchanged()[0].id.clone();
    desk.exchange.remove_exchange(&exchange).unwrap();
    let (_, outbox) = phone.json(Method::GET, "outbox", None).await;
    assert_eq!(outbox["items"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn shortcuts_can_tell_answers_from_errors_and_may_not_know_sizes() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let clipboard = "clipboard?as=json";
    let (_, answer) = phone.json(Method::GET, clipboard, None).await;
    assert!(answer["message"].as_str().is_some() && answer["text"].is_null());
    desk.fake
        .copy_external(&Content::Text("{\"message\":1}".into()), false)
        .unwrap();
    desk.exchange.share_clipboard(Some(5)).unwrap();
    let (_, answer) = phone.json(Method::GET, clipboard, None).await;
    assert_eq!(answer, json!({ "text": "{\"message\":1}" }));

    // A file that is gone breaks the connection instead of answering with a text.
    let path = desk.write("gone.txt", b"gone");
    desk.exchange
        .send_files(&id, std::slice::from_ref(&path))
        .unwrap();
    let (_, outbox) = phone.json(Method::GET, "outbox", None).await;
    std::fs::remove_file(path).unwrap();
    let (_, later) = phone.json(Method::GET, "outbox", None).await;
    assert_eq!(later["items"], json!([]));
    let item = outbox["items"][0]["item"].as_str().unwrap();
    let path = format!("outbox/{item}?as=file");
    let request = phone
        .client
        .get(format!("{}/v1/{path}", phone.address))
        .bearer_auth(&phone.token);
    let arrived = match request.send().await {
        Ok(answer) => answer.bytes().await.is_ok(),
        Err(_) => false,
    };
    assert!(!arrived);

    let files = json!({ "files": [{ "name": "a.jpg", "size": "1.2 MB" }, { "name": "b.jpg" }] });
    let (_, offered) = phone.json(Method::POST, "offers", Some(files)).await;
    let offer = offered["offer"].as_str().unwrap();
    desk.exchange.answer_offer(offer, true).unwrap();
    assert_eq!(phone.upload(offer, 0, b"hello").await.0, 200);
    assert_eq!(phone.upload(offer, 1, b"you").await.0, 200);
    let done = desk
        .until(|w| w.exchanges[0].state == ExchangeState::Done)
        .await;
    assert_eq!(
        (done.exchanges[0].bytes, done.exchanges[0].done_bytes),
        (8, 8)
    );
    assert_eq!(desk.received()[1], ("b.jpg".into(), b"you".into()));
}

fn program(dir: &Path, script: &str) -> PathBuf {
    let path = dir.join("tailscale");
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_route_is_named_instead_of_going_without_protection() {
    let status = |domains: &str| {
        format!(
            r#"echo '{{"BackendState":"Running","CertDomains":{domains},"Self":{{"TailscaleIPs":["127.0.0.1"]}}}}'"#
        )
    };
    let refusing = format!(
        "[ $1 = status ] && {} && exit; echo 'Access denied: cert access denied' >&2; exit 1",
        status(r#"["desk.example.ts.net"]"#)
    );
    let cases = [
        ("", WirelessProblem::NoTailscale),
        (
            r#"echo '{"BackendState":"Stopped"}'"#,
            WirelessProblem::TailscaleOff,
        ),
        (&status("null"), WirelessProblem::TailscaleNoCertificates),
        (&refusing, WirelessProblem::TailscaleNotAllowed),
    ];
    for (script, wanted) in cases {
        let mut desk = Desk::new();
        desk.save(|settings| settings.wireless.on = true);
        let path = match script {
            "" => desk.dir.path().join("nothing"),
            script => program(desk.dir.path(), script),
        };
        desk.listen(&path);
        let shown = desk
            .until(|w| matches!(w.state, WirelessState::Problem { .. }))
            .await;
        let WirelessState::Problem { reason, .. } = shown.state else {
            unreachable!()
        };
        assert_eq!(reason, wanted);
        assert!(desk.exchange.pairing_code().is_err());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_from_tailscale_is_used() {
    let mut desk = Desk::new();
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec!["desk.example.ts.net".into()]).unwrap();
    desk.write("crt", params.self_signed(&key).unwrap().pem().as_bytes());
    desk.write("key", key.serialize_pem().as_bytes());
    let dir = desk.dir.path().display();
    let script = format!(
        r#"case $1 in
status) echo '{{"BackendState":"Running","CertDomains":["desk.example.ts.net"],"Self":{{"TailscaleIPs":["127.0.0.1"]}}}}';;
cert) cp {dir}/crt "${{2#--cert-file=}}"; cp {dir}/key "${{3#--key-file=}}"; [ "$4" = desk.example.ts.net ];;
esac"#
    );
    let path = program(desk.dir.path(), &script);
    let port = free_port();
    desk.save(|settings| {
        settings.wireless.on = true;
        settings.wireless.port = port;
    });
    desk.listen(&path);
    let shown = desk
        .until(|w| matches!(w.state, WirelessState::On { .. }))
        .await;
    let WirelessState::On { address, untrusted } = shown.state else {
        unreachable!()
    };
    assert_eq!(address, format!("https://desk.example.ts.net:{port}"));
    assert!(untrusted.is_some());
}

/// A body that waits for its second half.
fn halves(first: &'static [u8]) -> (tokio::sync::oneshot::Sender<&'static [u8]>, Body) {
    let (send, rest) = tokio::sync::oneshot::channel::<&'static [u8]>();
    let first = futures::stream::once(async move { Ok::<_, std::io::Error>(first) });
    let rest = futures::stream::once(async move { Ok(rest.await.unwrap_or_default()) });
    let body = futures::StreamExt::chain(first, rest);
    (send, Body::wrap_stream(body))
}

#[tokio::test(flavor = "multi_thread")]
async fn what_ends_at_the_computer_ends_for_requests_that_are_on_their_way() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let files = json!({ "files": [{ "name": "a.bin", "size": 4 }] });
    let (_, offered) = phone.json(Method::POST, "offers", Some(files)).await;
    let offer = offered["offer"].as_str().unwrap().to_owned();
    desk.exchange.answer_offer(&offer, true).unwrap();
    // Progress is told only twice a second.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (rest, body) = halves(b"ab");
    let upload = phone
        .client
        .put(format!("{}/v1/offers/{offer}/files/1", phone.address))
        .bearer_auth(&phone.token)
        .body(body);
    let upload = tokio::spawn(upload.send());
    desk.until(|w| w.exchanges[0].done_bytes == 2).await;
    desk.exchange.remove_exchange(&offer).unwrap();
    let _ = rest.send(b"cd");
    assert!(!upload.await.unwrap().is_ok_and(|a| a.status().is_success()));
    assert!(desk.received().is_empty());

    let (rest, body) = halves(b"after ");
    let paste = phone
        .client
        .post(format!("{}/v1/clipboard", phone.address))
        .bearer_auth(&phone.token)
        .header("content-type", "text/plain")
        .body(body);
    let paste = tokio::spawn(paste.send());
    tokio::time::sleep(Duration::from_millis(300)).await;
    desk.exchange.remove_phone(&id).unwrap();
    let _ = rest.send(b"removal");
    let _ = paste.await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(text_of(&desk.fake), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn rights_are_kept_and_empty_files_can_be_saved() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let nothing = Rights {
        send_clipboard: false,
        get_clipboard: false,
        send_files: false,
        get_files: false,
        without_asking: false,
        notes: false,
    };
    let id = desk.pair(&mut phone, nothing).await;
    assert_eq!(phone.paste("text/plain", "no").await, 403);
    let empty = [desk.write("empty.txt", b"")];
    assert!(desk.exchange.send_files(&id, &empty).is_err());

    let rights = Rights {
        without_asking: true,
        ..EVERYTHING
    };
    desk.exchange.change_phone(&id, "Mara", rights).unwrap();
    desk.exchange.send_files(&id, &empty).unwrap();
    let (_, outbox) = phone.json(Method::GET, "outbox", None).await;
    let path = format!("outbox/{}", outbox["items"][0]["item"].as_str().unwrap());
    let got = phone.request(Method::GET, &path, None).await;
    assert!(got.bytes().await.unwrap().is_empty());
    let saved = format!("{path}/saved");
    assert_eq!(phone.json(Method::POST, &saved, None).await.0, 200);

    // A trusted phone cannot fill the list, either.
    let files = json!({ "files": [{ "name": "a", "size": 1 }] });
    let mut answers = Vec::new();
    for _ in 0..33 {
        let (status, _) = phone
            .json(Method::POST, "offers", Some(files.clone()))
            .await;
        answers.push(status);
    }
    assert!(answers[..32].iter().all(StatusCode::is_success));
    assert_eq!(answers[32], 409);
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_off_does_not_wait_for_a_slow_start() {
    let mut desk = Desk::new();
    let script = program(desk.dir.path(), "sleep 20");
    desk.save(|settings| settings.wireless.on = true);
    desk.listen(&script);
    desk.until(|w| w.state == WirelessState::Starting).await;
    let before = std::time::Instant::now();
    desk.save(|settings| settings.wireless.on = false);
    desk.until(|w| w.state == WirelessState::Off).await;
    assert!(before.elapsed() < Duration::from_secs(5));
}

#[test]
fn unfinished_files_of_an_earlier_run_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("received");
    std::fs::create_dir(&folder).unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(7200);
    for (name, is_old) in [
        (".orchard-part-old", true),
        (".orchard-part-new", false),
        ("photo.jpg", true),
    ] {
        let file = std::fs::File::create(folder.join(name)).unwrap();
        if is_old {
            file.set_modified(old).unwrap();
        }
    }
    let store = Arc::new(Mutex::new(
        Store::open(&dir.path().join("orchard.db")).unwrap(),
    ));
    let bus = Arc::new(SimulatedBus::default());
    let hub = Hub::new(bus, store.clone(), Timing::default(), true).unwrap();
    let open = || Ok(Arc::new(Fake::new()) as Arc<dyn Clipboard>);
    let clips = dir.path().join("clips.db");
    let pasteboard = Pasteboard::new(hub.clone(), store.clone(), clips, Box::new(open)).unwrap();
    Exchange::new(
        hub,
        store,
        pasteboard,
        folder.clone(),
        dir.path().join("outgoing"),
    )
    .unwrap();
    let left = |name: &str| folder.join(name).exists();
    assert!(!left(".orchard-part-old") && left(".orchard-part-new") && left("photo.jpg"));
}

#[tokio::test(flavor = "multi_thread")]
async fn notes_wait_until_somebody_is_done_with_them() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let link = json!({ "url": "https://example.org/recipe" });
    let (status, _) = phone.json(Method::POST, "notes", Some(link)).await;
    assert_eq!(status, 200);
    let long = "Buy ".repeat(200);
    let exchange = &desk.exchange;
    exchange.send_note(&id, NoteKind::Task, &long).unwrap();
    assert!(
        exchange
            .send_note(&id, NoteKind::Link, "file:///a")
            .is_err()
    );
    assert!(exchange.send_note("someone", NoteKind::Text, "a").is_err());

    let notes = desk.hub.snapshot().handoff.notes;
    assert_eq!((notes[0].incoming, notes[1].incoming), (false, true));
    assert!(notes[0].text.len() < 310);
    assert_eq!(
        exchange.notes.text(&notes[1].id).unwrap(),
        ("https://example.org/recipe".into(), true)
    );

    // Fetched twice, because the first answer could have been lost.
    for _ in 0..2 {
        let (_, list) = phone.json(Method::GET, "notes", None).await;
        assert_eq!(list["count"], 1);
        assert_eq!(list["items"][0]["text"], long.trim());
        assert_eq!(list["items"][0]["kind"], "task");
    }
    let done = |id: &str| format!("notes/{id}/done");
    // Not what the phone itself sent.
    let (status, _) = phone.json(Method::POST, &done(&notes[1].id), None).await;
    assert_eq!(status, 404);
    for _ in 0..2 {
        let (status, _) = phone.json(Method::POST, &done(&notes[0].id), None).await;
        assert_eq!(status, 200);
    }
    let (_, list) = phone.json(Method::GET, "notes", None).await;
    assert_eq!(list["count"], 0);

    // The rest is still there after a restart, and goes with the phone.
    let again = Notes::new(desk.hub.clone(), desk.store.clone()).unwrap();
    assert!(again.text(&notes[1].id).unwrap().1);
    let rights = Rights {
        notes: false,
        ..EVERYTHING
    };
    desk.exchange.change_phone(&id, "Mara", rights).unwrap();
    let text = json!({ "text": "late" });
    let (status, _) = phone.json(Method::POST, "notes", Some(text)).await;
    assert_eq!(status, 403);
    desk.exchange.remove_phone(&id).unwrap();
    assert!(desk.hub.snapshot().handoff.notes.is_empty());
    assert!(desk.store.lock().unwrap().notes().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn control_is_given_for_a_while_and_only_here() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    for path in ["control", "status"] {
        assert_eq!(phone.json(Method::GET, path, None).await.0, 403, "{path}");
    }
    let exchange = desk.exchange.clone();
    exchange
        .allow_control(&id, Grant::Summary, Some(60))
        .unwrap();
    let (status, told) = phone.json(Method::GET, "status", None).await;
    assert_eq!(status, 200);
    assert!(told["text"].as_str().unwrap().contains("Memory: "));
    assert_eq!(phone.json(Method::GET, "control", None).await.0, 403);

    exchange
        .allow_control(&id, Grant::Actions, Some(100_000))
        .unwrap();
    let until = desk.hub.snapshot().wireless.phones[0].control.unwrap();
    let hours = (until - chrono::Utc::now().timestamp_millis()) / 3_600_000;
    assert!(hours <= 8, "{hours}");
    // A change of its other rights leaves it alone.
    exchange.change_phone(&id, "Mara", EVERYTHING).unwrap();
    let (_, given) = phone.json(Method::GET, "control", None).await;
    let play = json!({ "action": "play", "ticket": given["ticket"] });
    let (status, said) = phone.json(Method::POST, "control", Some(play)).await;
    // Nobody can say here whether the screen is locked, so nothing happens, visibly.
    assert_eq!(status, 409, "{said}");
    assert!(said["message"].as_str().unwrap().contains("locked"));
    let acted = desk.hub.snapshot().handoff.actions;
    assert_eq!((acted[0].action.as_str(), acted.len()), ("play", 1));
    assert!(acted[0].problem.is_some());

    let (_, given) = phone.json(Method::GET, "control", None).await;
    exchange.allow_control(&id, Grant::Actions, None).unwrap();
    let play = json!({ "action": "play", "ticket": given["ticket"] });
    assert_eq!(phone.json(Method::POST, "control", Some(play)).await.0, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_known_phone_gets_a_new_key_and_the_old_one_ends() {
    let mut desk = Desk::new();
    let mut phone = desk.open().await;
    let id = desk.pair(&mut phone, EVERYTHING).await;
    let old = phone.token.clone();
    let (code, _) = desk.exchange.pairing_code().unwrap();
    let body = json!({ "code": code, "name": "Another name" });
    let asking = tokio::spawn(phone.request(Method::POST, "pair", Some(body)));
    let shown = desk.until(|w| w.request.is_some()).await;
    let request = shown.request.unwrap().request;
    let nobody = Some("nobody".to_owned());
    let refused = desk
        .exchange
        .answer_phone(request, Some(EVERYTHING), nobody);
    assert!(refused.is_err());
    desk.exchange
        .answer_phone(request, Some(EVERYTHING), Some(id.clone()))
        .unwrap();
    let answer = asking.await.unwrap().text().await.unwrap();
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["device"], id.as_str());
    assert_eq!(phone.json(Method::GET, "hello", None).await.0, 401);
    phone.token = answer["token"].as_str().unwrap().into();
    assert_ne!(phone.token, old);
    assert_eq!(phone.json(Method::GET, "hello", None).await.0, 200);
    let stored = desk.store.lock().unwrap().phones().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].0.name, "Mara’s iPhone");
}
