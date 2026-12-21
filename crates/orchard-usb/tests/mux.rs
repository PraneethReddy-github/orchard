//! Drives `UsbBus` against an in-process stand-in for usbmuxd and the devices behind it.

mod fake;

use std::collections::HashMap;

use fake::{Device, Fake, STEP, device_key_pem, pair_record, socket_in, start, within};
use orchard_core::device::{BusEvent, DeviceBus, DeviceError, Link, Report, Trust};
use orchard_usb::UsbBus;
use plist::{Dictionary, Value};
use std::path::Path;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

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
