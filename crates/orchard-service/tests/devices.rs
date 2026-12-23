//! Drives the real service socket with simulated devices.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orchard_clipboard::{ClipboardError, Reason};
use orchard_core::device::{Battery, BusEvent, Facts, Link, Reading, Trust};
use orchard_core::extend::{ApiSettings, Delivery, DeliveryState, EventKind, Integrations};
use orchard_core::inspect::Inspected;
use orchard_core::protocol::{Bus, ErrorCode, Reply, Request, Snapshot};
use orchard_core::store::{Settings, Store, Theme};
use orchard_service::applock::AppLock;
use orchard_service::backups::Backups;
use orchard_service::client::{Client, ClientError, Updates};
use orchard_service::exchange::Exchange;
use orchard_service::explorer::{Explorer, Tools};
use orchard_service::exporter::Exporter;
use orchard_service::extend::Extend;
use orchard_service::gallery::Gallery;
use orchard_service::hub::{Hub, Timing};
use orchard_service::importer::Importer;
use orchard_service::inspector::Inspector;
use orchard_service::keeper::Keeper;
use orchard_service::mirror::Mirror;
use orchard_service::pasteboard::Pasteboard;
use orchard_service::rules::Rules;
use orchard_service::server::{self, App, InstanceLock};
use orchard_service::simulation::{Device, SimulatedBus};
use orchard_service::space::Drives;
use std::os::unix::fs::MetadataExt;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const QUICK: Duration = Duration::from_millis(20);

struct Fixture {
    bus: Arc<SimulatedBus>,
    dir: tempfile::TempDir,
    _lock: InstanceLock,
}

impl Fixture {
    async fn start() -> Self {
        Self::with(QUICK, Duration::from_secs(5)).await
    }

    async fn with_steady(steady: Duration) -> Self {
        Self::with(steady, Duration::from_secs(5)).await
    }

    async fn with_prompt_limit(prompt_limit: Duration) -> Self {
        Self::with(QUICK, prompt_limit).await
    }

    async fn with(steady: Duration, prompt_limit: Duration) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bus = Arc::new(SimulatedBus::default());
        let timing = Timing {
            steady,
            attention: QUICK,
            prompt: QUICK,
            prompt_limit,
        };
        let store = Arc::new(Mutex::new(Store::in_memory().unwrap()));
        let hub = Hub::new(bus.clone(), store.clone(), timing, true).unwrap();
        let importer = Importer::new(
            hub.clone(),
            bus.clone(),
            store.clone(),
            dir.path().join("scratch"),
        )
        .unwrap();
        let gallery = Gallery::new(
            store.clone(),
            importer.clone(),
            dir.path().join("pictures"),
            dir.path().join("scratch"),
        );
        let no_display = || Err(ClipboardError::Unavailable(Reason::NoDisplay));
        let file = dir.path().join("clips.db");
        let pasteboard =
            Pasteboard::new(hub.clone(), store.clone(), file, Box::new(no_display)).unwrap();
        let keeper = Keeper::new(hub.clone(), store.clone()).unwrap();
        let exporter = Exporter::new(hub.clone(), store.clone());
        let explorer = Explorer::new(
            hub.clone(),
            bus.clone(),
            store.clone(),
            gallery.clone(),
            Tools::new(dir.path().join("opened"), dir.path().join("mounts")),
        );
        let drives = Drives::new(hub.clone(), store.clone());
        let received = dir.path().join("received");
        let exchange = Exchange::new(
            hub.clone(),
            store.clone(),
            pasteboard.clone(),
            received,
            dir.path().join("outgoing"),
        )
        .unwrap();
        let backups = Backups::new(
            hub.clone(),
            bus.clone(),
            store.clone(),
            dir.path().join("backup-scratch"),
        )
        .unwrap();
        let rules = Rules::new(
            hub.clone(),
            store.clone(),
            importer.clone(),
            keeper.clone(),
            gallery.clone(),
            exporter.clone(),
            backups.clone(),
            Duration::from_millis(20),
        )
        .unwrap();
        let extend = Extend::new(
            hub.clone(),
            store.clone(),
            rules.clone(),
            dir.path().join("extend"),
        )
        .unwrap();
        tokio::spawn(extend.clone().run());
        let app = App {
            extend,
            drives,
            hub: hub.clone(),
            importer,
            gallery,
            pasteboard,
            keeper,
            backups,
            rules,
            exporter,
            explorer,
            exchange,
            mirror: Mirror::new(
                hub.clone(),
                store.clone(),
                dir.path().join("mirror"),
                "no-such-receiver".into(),
                "/nonexistent".into(),
            )
            .unwrap(),
            retry_wireless: Arc::default(),
            lock: AppLock::new(store.clone()),
            inspector: Inspector::new(hub.clone(), bus.clone()),
            autostart: dir.path().join("autostart"),
            units: dir.path().join("units"),
            shared: dir.path().join("share"),
        };
        let lock = InstanceLock::acquire(&dir.path().join("lock"))
            .unwrap()
            .unwrap();
        let listener = server::bind(&dir.path().join("sock"), &lock).unwrap();
        let owner = dir.path().metadata().unwrap().uid();
        tokio::spawn(server::serve(listener, app, owner));
        tokio::spawn(hub.run());
        let fixture = Self {
            bus,
            dir,
            _lock: lock,
        };
        until(&mut fixture.updates().await, |s| s.bus == Bus::Online).await;
        fixture
    }

    async fn client(&self) -> Client {
        Client::connect(&self.dir.path().join("sock"))
            .await
            .unwrap()
    }

    async fn updates(&self) -> Updates {
        self.client().await.subscribe().await.unwrap()
    }
}

async fn until(updates: &mut Updates, wanted: impl Fn(&Snapshot) -> bool) -> Snapshot {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = updates.next().await.unwrap();
            if wanted(&snapshot) {
                return snapshot;
            }
        }
    })
    .await
    .expect("the expected state never arrived")
}

fn device(udid: &str, name: &str, trust: Trust) -> Device {
    Device {
        udid: udid.into(),
        trust,
        facts: Facts {
            name: name.into(),
            product_type: "iPhone17,1".into(),
            os_version: "26.1".into(),
            serial: Reading::Known(format!("serial-{udid}")),
            battery: Battery {
                percent: Reading::Known(0),
                charging: Reading::Known(true),
                health_percent: Reading::Unsupported,
                cycles: Reading::Unavailable,
            },
            capacity_bytes: Reading::Known(256_000_000_000),
            free_bytes: Reading::Known(1),
        },
        answers: Vec::new(),
        delay_ms: 0,
        media: None,
        backup: None,
        inspect: None,
        chunk_delay_ms: 0,
        apps: None,
    }
}

fn trust_of(snapshot: &Snapshot, udid: &str) -> Option<Trust> {
    snapshot
        .connected
        .iter()
        .find(|d| d.udid == udid)
        .map(|d| d.trust)
}

#[tokio::test]
async fn trust_moves_from_untrusted_through_the_prompt_to_ready() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Untrusted);
    phone.answers = vec![Trust::Pending, Trust::Pending, Trust::Trusted];
    f.bus.attach(phone);

    let seen = until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Untrusted)
    })
    .await;
    assert!(seen.connected[0].facts.is_none());

    let udid = "phone-a".to_owned();
    f.client()
        .await
        .call(Request::RequestTrust { udid })
        .await
        .unwrap();
    let ready = until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    assert_eq!(ready.connected[0].facts.as_ref().unwrap().name, "A");
    assert_eq!(ready.remembered[0].udid, "phone-a");
}

#[tokio::test]
async fn a_declined_prompt_stays_visible() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Untrusted);
    phone.answers = vec![Trust::Denied];
    f.bus.attach(phone);
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Untrusted)
    })
    .await;
    let mut client = f.client().await;
    let udid = "phone-a".to_owned();
    client.call(Request::RequestTrust { udid }).await.unwrap();
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Denied)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let Reply::Snapshot(later) = client.call(Request::Snapshot).await.unwrap() else {
        panic!("wrong reply");
    };
    assert_eq!(trust_of(&later, "phone-a"), Some(Trust::Denied));
}

#[tokio::test]
async fn refreshing_another_device_does_not_hide_a_refusal() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Untrusted);
    phone.answers = vec![Trust::Denied, Trust::Trusted];
    f.bus.attach(phone);
    let mut client = f.client().await;
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Untrusted)
    })
    .await;
    let ask = || Request::RequestTrust {
        udid: "phone-a".into(),
    };
    assert_eq!(
        client.call(ask()).await.unwrap(),
        Reply::Trust(Trust::Denied)
    );
    client.call(Request::Refresh).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let Reply::Snapshot(now) = client.call(Request::Snapshot).await.unwrap() else {
        panic!("wrong reply");
    };
    assert_eq!(trust_of(&now, "phone-a"), Some(Trust::Denied));
    // Asking again is allowed and starts over.
    assert_eq!(
        client.call(ask()).await.unwrap(),
        Reply::Trust(Trust::Trusted)
    );
}

#[tokio::test]
async fn a_locked_new_device_is_followed_until_it_trusts() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Untrusted);
    phone.answers = vec![Trust::Locked, Trust::Locked, Trust::Pending, Trust::Trusted];
    f.bus.attach(phone);
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Untrusted)
    })
    .await;
    let udid = "phone-a".to_owned();
    f.client()
        .await
        .call(Request::RequestTrust { udid })
        .await
        .unwrap();
    let mut seen = Vec::new();
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Locked)
    })
    .await;
    loop {
        let trust = trust_of(&updates.next().await.unwrap(), "phone-a").unwrap();
        seen.push(trust);
        if trust == Trust::Trusted {
            break;
        }
    }
    assert_eq!(seen, [Trust::Pending, Trust::Trusted]);
}

#[tokio::test]
async fn an_unanswered_prompt_is_eventually_given_up() {
    let f = Fixture::with_prompt_limit(Duration::from_millis(100)).await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Untrusted);
    phone.answers = vec![Trust::Pending];
    f.bus.attach(phone);
    let udid = "phone-a".to_owned();
    until(&mut updates, |s| !s.connected.is_empty()).await;
    f.client()
        .await
        .call(Request::RequestTrust { udid })
        .await
        .unwrap();
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Pending)
    })
    .await;
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Untrusted)
    })
    .await;
    let asked = f.bus.times_asked("phone-a");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.bus.times_asked("phone-a"), asked);
}

#[tokio::test]
async fn a_trusted_device_is_never_paired_again() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    let udid = "phone-a".to_owned();
    let reply = f.client().await.call(Request::RequestTrust { udid }).await;
    assert_eq!(reply.unwrap(), Reply::Trust(Trust::Trusted));
    assert_eq!(f.bus.times_asked("phone-a"), 0);
}

#[tokio::test]
async fn a_device_stays_while_one_of_its_two_connections_remains() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    let udid = || "phone-a".to_owned();
    f.bus.emit(BusEvent::Attached {
        udid: udid(),
        link: Link::Network,
    });
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    f.bus.emit(BusEvent::Detached {
        udid: udid(),
        link: Link::Usb,
    });
    let left = until(&mut updates, |s| {
        s.connected.first().map(|d| d.link) == Some(Link::Network)
    })
    .await;
    assert_eq!(left.connected.len(), 1);
    f.bus.emit(BusEvent::Detached {
        udid: udid(),
        link: Link::Network,
    });
    until(&mut updates, |s| s.connected.is_empty()).await;
}

#[tokio::test]
async fn forgetting_an_absent_device_also_removes_its_pairing() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    until(&mut updates, |s| s.remembered.len() == 1).await;
    f.bus.detach("phone-a");
    until(&mut updates, |s| s.connected.is_empty()).await;
    let udid = "phone-a".to_owned();
    f.client()
        .await
        .call(Request::Forget { udid })
        .await
        .unwrap();
    until(&mut updates, |s| s.remembered.is_empty()).await;
    assert_eq!(f.bus.trust_of("phone-a"), Some(Trust::Untrusted));
}

#[tokio::test]
async fn a_slow_request_does_not_hold_back_updates() {
    let f = Fixture::start().await;
    let mut raw = tokio::net::UnixStream::connect(f.dir.path().join("sock"))
        .await
        .unwrap();
    let mut slow = device("phone-a", "A", Trust::Trusted);
    slow.delay_ms = 1500;
    f.bus.attach(slow);
    raw.write_all(
        b"{\"id\":1,\"method\":\"hello\",\"params\":{\"protocol\":1}}\n{\"id\":2,\"method\":\"subscribe\"}\n{\"id\":3,\"method\":\"forget\",\"params\":{\"udid\":\"phone-a\"}}\n",
    )
    .await
    .unwrap();
    f.bus.attach(device("phone-b", "B", Trust::Locked));
    let mut lines = tokio::io::BufReader::new(raw).lines();
    let arrived = tokio::time::timeout(Duration::from_millis(1000), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            assert!(
                !line.contains("\"id\":3"),
                "the slow request answered first"
            );
            if line.contains("phone-b") {
                return;
            }
        }
    });
    arrived.await.expect("the update was held back");
}

#[tokio::test]
async fn an_endless_line_closes_only_its_own_connection() {
    let f = Fixture::start().await;
    let mut raw = tokio::net::UnixStream::connect(f.dir.path().join("sock"))
        .await
        .unwrap();
    // The service may hang up before everything is written.
    let _ = raw.write_all(&vec![b'x'; 2 * 1024 * 1024]).await;
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), raw.read_to_end(&mut rest))
        .await
        .expect("the connection stayed open");
    f.client().await.call(Request::Health).await.unwrap();
}

#[tokio::test]
async fn a_locked_device_recovers_once_unlocked() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    f.bus.attach(device("phone-a", "A", Trust::Locked));
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Locked)
    })
    .await;
    f.bus.set_trust("phone-a", Trust::Trusted);
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
}

#[tokio::test]
async fn devices_never_share_state() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    let mut slow = device("phone-a", "A", Trust::Trusted);
    slow.delay_ms = 150;
    f.bus.attach(slow);
    f.bus.attach(device("phone-b", "B", Trust::Locked));
    until(&mut updates, |s| {
        trust_of(s, "phone-b") == Some(Trust::Locked)
    })
    .await;

    // The first attachment is still answering when the phone returns untrusted.
    f.bus.detach("phone-a");
    until(&mut updates, |s| trust_of(s, "phone-a").is_none()).await;
    f.bus.attach(device("phone-a", "A", Trust::Untrusted));
    tokio::time::sleep(Duration::from_millis(250)).await;

    let Reply::Snapshot(now) = f.client().await.call(Request::Snapshot).await.unwrap() else {
        panic!("wrong reply");
    };
    assert_eq!(trust_of(&now, "phone-a"), Some(Trust::Untrusted));
    assert_eq!(trust_of(&now, "phone-b"), Some(Trust::Locked));
    assert!(now.connected.iter().all(|d| d.facts.is_none()));
    assert!(now.remembered.is_empty());
}

#[tokio::test]
async fn a_lost_bus_is_not_reported_as_no_devices() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    f.bus.emit(BusEvent::Offline("stopped".into()));
    let lost = until(&mut updates, |s| s.bus != Bus::Online).await;
    assert!(matches!(lost.bus, Bus::Offline { .. }));
    assert_eq!(lost.remembered.len(), 1);
}

#[tokio::test]
async fn a_client_that_reconnects_sees_the_same_state() {
    let f = Fixture::start().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    let mut first = f.updates().await;
    until(&mut first, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    drop(first);
    let again = f.updates().await.next().await.unwrap();
    assert_eq!(trust_of(&again, "phone-a"), Some(Trust::Trusted));
}

#[tokio::test]
async fn forgetting_finishes_even_if_the_client_leaves() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Trusted);
    phone.delay_ms = 200;
    f.bus.attach(phone);
    until(&mut updates, |s| s.remembered.len() == 1).await;
    let mut client = f.client().await;
    let udid = "phone-a".to_owned();
    // Checks take 200 ms with 20 ms between them, so by now the next one is under way
    // and the request still waits for it when the client leaves.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let cut = Duration::from_millis(50);
    let answer = tokio::time::timeout(cut, client.call(Request::Forget { udid })).await;
    drop(client);
    assert!(answer.is_err(), "answered before the client left");
    until(&mut updates, |s| s.remembered.is_empty()).await;
}

#[tokio::test]
async fn trust_revoked_on_the_device_is_asked_for_again() {
    let f = Fixture::with_steady(Duration::from_secs(60)).await;
    let mut updates = f.updates().await;
    let mut phone = device("phone-a", "A", Trust::Trusted);
    phone.answers = vec![Trust::Pending];
    f.bus.attach(phone);
    until(&mut updates, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    f.bus.set_trust("phone-a", Trust::Untrusted);
    let udid = "phone-a".to_owned();
    let reply = f.client().await.call(Request::RequestTrust { udid }).await;
    assert_eq!(reply.unwrap(), Reply::Trust(Trust::Pending));
}

#[tokio::test]
async fn forgetting_removes_the_record() {
    let f = Fixture::start().await;
    let mut updates = f.updates().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    until(&mut updates, |s| s.remembered.len() == 1).await;
    let udid = "phone-a".to_owned();
    f.client()
        .await
        .call(Request::Forget { udid })
        .await
        .unwrap();
    until(&mut updates, |s| {
        s.remembered.is_empty() && trust_of(s, "phone-a") == Some(Trust::Untrusted)
    })
    .await;
}

#[tokio::test]
async fn requests_are_validated() {
    let f = Fixture::start().await;
    let mut client = f.client().await;
    let udid = "nobody".to_owned();
    let error = client.call(Request::RequestTrust { udid }).await;
    assert!(matches!(error, Err(ClientError::Refused(e)) if e.code == ErrorCode::UnknownDevice));
    let settings = Settings {
        theme: Theme::Dark,
        accent_hue: 900,
        ..Settings::default()
    };
    let error = client.call(Request::SaveSettings { settings }).await;
    assert!(matches!(error, Err(ClientError::Refused(e)) if e.code == ErrorCode::BadRequest));
    // The connection is still usable after both refusals.
    client.call(Request::Health).await.unwrap();
}

#[tokio::test]
async fn a_client_must_introduce_itself_with_the_right_version() {
    let f = Fixture::start().await;
    for line in [
        "{\"id\":1,\"method\":\"health\"}\n",
        "{\"id\":1,\"method\":\"hello\",\"params\":{\"protocol\":999}}\n",
    ] {
        let mut raw = tokio::net::UnixStream::connect(f.dir.path().join("sock"))
            .await
            .unwrap();
        raw.write_all(line.as_bytes()).await.unwrap();
        let mut answer = String::new();
        // Reading to the end also proves that the service hung up.
        raw.read_to_string(&mut answer).await.unwrap();
        assert!(answer.contains("incompatible_protocol"), "{answer}");
    }
}

#[tokio::test]
async fn only_one_instance_can_hold_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lock");
    let held = InstanceLock::acquire(&path).unwrap();
    assert!(held.is_some());
    assert!(InstanceLock::acquire(&path).unwrap().is_none());
    drop(held);
    assert!(InstanceLock::acquire(&path).unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_needs_consent_and_saved_files_do_not_tell_whose_they_are() {
    let f = Fixture::start().await;
    let folder = f.dir.path().join("inspect");
    std::fs::create_dir_all(folder.join("crashes/Retired")).unwrap();
    let written = "Dec 23 Mara-Phone sync for mara@example.org\nphone-a at 10.0.0.4\n";
    std::fs::write(folder.join("log.txt"), written).unwrap();
    std::fs::write(
        folder.join("crashes/a.ips"),
        "crash on Mara Phone, serial-phone-a",
    )
    .unwrap();
    std::fs::write(folder.join("crashes/Retired/b.bin"), [0xff, 0xfe]).unwrap();
    let out = f.dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mut phone = device("phone-a", "Mara Phone", Trust::Trusted);
    phone.inspect = Some(folder);
    f.bus.attach(phone);
    until(&mut f.updates().await, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    let mut client = f.client().await;
    let udid = || "phone-a".to_owned();
    let read = |confirmed| Request::ReadLog {
        udid: udid(),
        seconds: 1,
        confirmed,
    };
    let save = |what, plain| Request::SaveInspected {
        udid: udid(),
        what,
        folder: out.to_str().unwrap().into(),
        plain,
    };
    let refused = |answer: Result<Reply, ClientError>| match answer {
        Err(ClientError::Refused(failure)) => failure.code,
        other => panic!("not refused: {other:?}"),
    };
    let path_of = |answer: Result<Reply, ClientError>| match answer.unwrap() {
        Reply::Saved { path, .. } => path,
        other => panic!("wrong reply: {other:?}"),
    };
    assert_eq!(
        refused(client.call(read(false)).await),
        ErrorCode::NeedsConfirmation
    );
    assert_eq!(
        refused(client.call(save(Inspected::Log { id: 1 }, false)).await),
        ErrorCode::BadRequest
    );
    let Reply::Log(page) = client.call(read(true)).await.unwrap() else {
        panic!("wrong reply")
    };
    let log = Inspected::Log { id: page.id };
    assert_eq!((page.total, page.lines.len()), (2, 2));
    let clean = path_of(client.call(save(log.clone(), false)).await);
    assert_eq!(
        std::fs::read_to_string(clean).unwrap(),
        "Dec 23 <device> sync for <email>\n<identifier> at <ip address>\n"
    );
    let plain = path_of(client.call(save(log.clone(), true)).await);
    assert_eq!(std::fs::read_to_string(plain).unwrap(), written);
    client
        .call(Request::ForgetLog { id: page.id })
        .await
        .unwrap();
    assert_eq!(
        refused(client.call(save(log.clone(), false)).await),
        ErrorCode::BadRequest
    );

    let Reply::CrashReports(reports) = client
        .call(Request::CrashReports { udid: udid() })
        .await
        .unwrap()
    else {
        panic!("wrong reply")
    };
    assert_eq!(reports.len(), 2);
    let crashes = |path: &str| Inspected::Crashes {
        paths: vec![path.into()],
    };
    let folder = path_of(client.call(save(crashes("a.ips"), false)).await);
    let text = std::fs::read_to_string(Path::new(&folder).join("a.ips")).unwrap();
    assert_eq!(text, "crash on <device>, <serial number>");
    let both = Inspected::Crashes {
        paths: vec!["a.ips".into(), "Retired/b.bin".into()],
    };
    let Reply::Saved { left_out, .. } = client.call(save(both, false)).await.unwrap() else {
        panic!("wrong reply")
    };
    assert_eq!(left_out.len(), 1);
    assert_eq!(left_out[0].path, "Retired/b.bin");
    // What cannot be cleaned is not passed off as clean, and nothing outside is reached.
    assert_eq!(
        refused(client.call(save(crashes("Retired/b.bin"), false)).await),
        ErrorCode::BadRequest
    );
    assert_eq!(
        refused(client.call(save(crashes("../log.txt"), true)).await),
        ErrorCode::BadRequest
    );
    path_of(client.call(save(crashes("Retired/b.bin"), true)).await);

    let summary = path_of(client.call(save(Inspected::Summary, false)).await);
    let summary = std::fs::read_to_string(summary).unwrap();
    assert!(!summary.contains("Mara") && !summary.contains("serial-phone-a"));
    assert!(summary.contains("iPhone17,1") && !summary.contains("\"phone-a\""));
    let no_picture = client.call(save(Inspected::Screenshot, false)).await;
    assert_eq!(refused(no_picture), ErrorCode::BadRequest);
}

async fn state(client: &mut Client) -> Integrations {
    match client.call(Request::Integrations).await.unwrap() {
        Reply::Integrations(state) => *state,
        other => panic!("wrong reply: {other:?}"),
    }
}

async fn secret(client: &mut Client, request: Request) -> String {
    match client.call(request).await.unwrap() {
        Reply::Secret(secret) => secret.0,
        other => panic!("wrong reply: {other:?}"),
    }
}

async fn delivered(client: &mut Client, target: &str) -> Delivery {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let state = state(client).await;
            let over = |d: &&Delivery| {
                d.target == target
                    && (matches!(d.state, DeliveryState::Done | DeliveryState::Failed)
                        || d.answer.is_some())
            };
            if let Some(found) = state.deliveries.iter().find(over) {
                return found.clone();
            }
            tokio::time::sleep(QUICK).await;
        }
    })
    .await
    .expect("nothing was delivered")
}

/// One request over a plain connection, as another program would send it.
async fn ask(port: u16, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_only_get_answers_with_a_token() {
    let f = Fixture::start().await;
    f.bus.attach(device("phone-a", "A", Trust::Trusted));
    until(&mut f.updates().await, |s| {
        trust_of(s, "phone-a") == Some(Trust::Trusted)
    })
    .await;
    let mut client = f.client().await;
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
    );
    let settings = |on| Request::SetApi {
        settings: ApiSettings { on, port },
    };
    client.call(settings(true)).await.unwrap();
    let token = |can_act| Request::AddToken {
        name: "script".into(),
        can_act,
    };
    let reader = secret(&mut client, token(false)).await;
    let actor = secret(&mut client, token(true)).await;
    assert_ne!(reader, actor);
    tokio::time::timeout(Duration::from_secs(5), async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            tokio::time::sleep(QUICK).await;
        }
    })
    .await
    .unwrap();

    let line = |what: &str, host: &str, token: &str, more: &str| {
        format!(
            "{what} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\nConnection: close\r\n{more}\r\n"
        )
    };
    let here = format!("127.0.0.1:{port}");
    let answer = ask(port, &line("GET /v1/devices", &here, &reader, "")).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains("iPhone17,1") && !answer.contains("serial-phone-a"));
    for (request, status) in [
        (line("GET /v1/devices", &here, "guess", ""), 401),
        (line("GET /v1/devices", "example.org", &reader, ""), 403),
        (
            line(
                "GET /v1/devices",
                &here,
                &reader,
                "Origin: http://a.org\r\n",
            ),
            403,
        ),
        (line("POST /v1/rules/x/run", &here, &reader, ""), 403),
        (line("POST /v1/rules/x/run", &here, &actor, ""), 409),
        (line("GET /v1/clipboard", &here, &actor, ""), 404),
        (line("DELETE /v1/devices", &here, &actor, ""), 405),
    ] {
        let answer = ask(port, &request).await;
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{request}{answer}"
        );
    }
    // Gone at once after it was taken back or switched off.
    let id = state(&mut client).await.tokens[0].id.clone();
    client.call(Request::RemoveToken { id }).await.unwrap();
    let answer = ask(port, &line("GET /v1/devices", &here, &reader, "")).await;
    assert!(answer.starts_with("HTTP/1.1 401"));
    client.call(settings(false)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            tokio::time::sleep(QUICK).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_gets_signed_news_and_is_tried_again() {
    let f = Fixture::start().await;
    let mut client = f.client().await;
    let receiver = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", receiver.local_addr().unwrap());
    let refused = client
        .call(Request::AddHook {
            url: "http://example.org/".into(),
            events: vec![EventKind::ImportFinished],
        })
        .await;
    assert!(refused.is_err());
    let add = Request::AddHook {
        url,
        events: vec![EventKind::ImportFinished],
    };
    let key = secret(&mut client, add).await;
    let id = state(&mut client).await.hooks[0].id.clone();
    let target = format!("hook:{id}");
    let test = Request::TestIntegration {
        target: target.clone(),
    };
    let mut texts = Vec::new();
    for status in ["204 No Content", "500 Oh"] {
        client.call(test.clone()).await.unwrap();
        let (mut stream, _) = receiver.accept().await.unwrap();
        let mut text = String::new();
        let mut buffer = [0; 4096];
        while !text.contains("}") {
            let count = stream.read(&mut buffer).await.unwrap();
            text.push_str(std::str::from_utf8(&buffer[..count]).unwrap());
        }
        let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
        stream.write_all(answer.as_bytes()).await.unwrap();
        texts.push(text);
        let wanted = match status.starts_with("204") {
            true => DeliveryState::Done,
            false => DeliveryState::Waiting,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while state(&mut client).await.deliveries[0].state != wanted {
                tokio::time::sleep(QUICK).await;
            }
        })
        .await
        .unwrap();
    }
    assert!(texts[0].contains("orchard-signature: ") && texts[0].contains(r#""kind":"test""#));
    assert!(!texts[0].contains(&key));
    let last = &state(&mut client).await.deliveries[0];
    assert_eq!(
        last.answer.as_deref(),
        Some("The receiver answered with 500.")
    );
    client.call(Request::RemoveHook { id }).await.unwrap();
    assert!(state(&mut client).await.deliveries.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_addon_only_gets_what_it_was_allowed() {
    let f = Fixture::start().await;
    let mut client = f.client().await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let display = {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("orchard-test-{port}");
        let address = std::os::unix::net::SocketAddr::from_abstract_name(name).unwrap();
        std::os::unix::net::UnixListener::bind_addr(&address).unwrap()
    };
    let from = f.dir.path().join("from");
    std::fs::create_dir(&from).unwrap();
    let write = |permissions: &str| {
        let manifest = format!(
            r#"{{"api":1,"id":"look","name":"Look","version":"1","run":"look.py","events":["import_finished"],"permissions":[{permissions}]}}"#
        );
        std::fs::write(from.join("addon.json"), manifest).unwrap();
    };
    let program = format!(
        r#"#!/usr/bin/env python3
import json, os, socket, sys
event = json.load(sys.stdin)
def can(work):
    try:
        work()
        return "yes"
    except OSError:
        return "no"
open("/data/runs", "a").write("x")
print(
    event["kind"],
    "network", "yes" if len(socket.if_nameindex()) > 1 else "no",
    "this computer", can(lambda: socket.create_connection(("127.0.0.1", {port}), 2)),
    "display", can(lambda: socket.socket(socket.AF_UNIX).connect("\\0orchard-test-{port}")),
    "home", can(lambda: os.listdir("{home}")),
    "change", can(lambda: open("/addon/new", "w")),
    "secrets", ",".join(sorted(k for k in os.environ if k not in ("HOME", "PATH", "LANG", "PWD", "LC_CTYPE", "SHLVL", "_"))) or "none",
)
"#,
        home = f.dir.path().display(),
    );
    std::fs::write(from.join("look.py"), program).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(from.join("look.py"), mode).unwrap();
    let add = Request::AddAddon {
        path: from.to_str().unwrap().into(),
    };
    let target = "addon:look".to_owned();
    let test = Request::TestIntegration {
        target: target.clone(),
    };
    for (permissions, network) in [("", "no"), (r#""network""#, "yes")] {
        write(permissions);
        client.call(add.clone()).await.unwrap();
        let addon = state(&mut client).await.addons.remove(0);
        // Also after an update that wants more, it waits for the person.
        assert!(!addon.allowed);
        assert!(client.call(test.clone()).await.is_err());
        let allow = |digest: &str| Request::AllowAddon {
            id: "look".into(),
            digest: Some(digest.into()),
        };
        assert!(client.call(allow("other")).await.is_err());
        client.call(allow(&addon.digest)).await.unwrap();
        client.call(test.clone()).await.unwrap();
        let done = delivered(&mut client, &target).await;
        let answer = done.answer.unwrap();
        // The container has no program for a network of its own, and then nothing may run.
        if network == "yes"
            && std::process::Command::new("pasta")
                .arg("--version")
                .output()
                .is_err()
        {
            assert!(answer.contains("passt"), "{answer}");
            return;
        }
        assert_eq!(
            answer,
            format!(
                "test network {network} this computer no display no home no change no secrets none"
            ),
        );
        // So that the next round waits for its own.
        while state(&mut client).await.deliveries[0].state != DeliveryState::Done {
            tokio::time::sleep(QUICK).await;
        }
        let block = Request::RemoveAddon { id: "look".into() };
        let kept = f.dir.path().join("extend/addon-data/look/runs");
        assert_eq!(std::fs::read(&kept).unwrap(), b"x");
        client.call(block).await.unwrap();
        assert!(!kept.exists());
    }
    drop((display, listener));
}

/// A service that greets like one of an older version, and then like one of a newer one.
#[tokio::test]
async fn a_service_of_an_older_version_is_asked_to_end() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("socket");
    let end = orchard_service::client::end_older_version;
    assert!(!end(&socket).await.unwrap());
    let serve = |version: &str| {
        format!(
            r#"import socket,sys
s=socket.socket(socket.AF_UNIX); s.bind({:?}); s.listen(); print("up", flush=True)
c,_=s.accept(); c.recv(999)
c.sendall(b'{{"type":"ok","id":1,"reply":{{"kind":"hello","data":{{"protocol":1,"version":"{version}"}}}}}}\n')
c.recv(9); s.accept()"#,
            socket
        )
    };
    for (version, is_old) in [("0.0.1", true), ("999.0.0", false)] {
        let _ = std::fs::remove_file(&socket);
        let script = serve(version);
        let mut other = tokio::process::Command::new("python3")
            .args(["-c", &script])
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut out = BufReader::new(other.stdout.take().unwrap());
        out.read_line(&mut line).await.unwrap();
        assert_eq!(end(&socket).await.unwrap(), is_old);
        if is_old {
            assert!(!other.wait().await.unwrap().success());
        }
    }
}
