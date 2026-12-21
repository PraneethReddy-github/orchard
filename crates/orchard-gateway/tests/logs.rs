mod support;

use serde_json::json;
use support::{ALL, Harness, LogSink};

#[tokio::test]
async fn logs_name_the_route_but_hold_no_secrets() {
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(sink.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let h = Harness::start().await;
    let (device, token) = h.device(&ALL);
    let secret = "geheimer-Text-4711";
    h.post("/v1/clipboard", &token)
        .header("content-type", "text/plain")
        .body(secret)
        .send()
        .await
        .unwrap();
    h.post("/v1/offers", &token)
        .body(json!({ "files": [{ "name": "Steuer-2024.pdf", "size": 1 }] }).to_string())
        .send()
        .await
        .unwrap();
    h.get("/v1/offers/o0", &token).send().await.unwrap();
    h.get("/v1/hello", "falsches-token-1234")
        .send()
        .await
        .unwrap();
    let code = h.pairing.new_code().unwrap();
    let request = json!({ "code": code, "name": "Meine Nummer 📱" });
    h.client
        .post(h.url("/v1/pair"))
        .body(request.to_string())
        .send()
        .await
        .unwrap();
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("/v1/clipboard") && log.contains("/v1/offers/{offer}"),
        "{log}"
    );
    assert!(log.contains(&device.id), "{log}");
    for forbidden in [
        secret,
        "Steuer",
        &token,
        "falsches-token",
        &code,
        "Meine Nummer",
    ] {
        assert!(!log.contains(forbidden), "{forbidden} in log:\n{log}");
    }
}
