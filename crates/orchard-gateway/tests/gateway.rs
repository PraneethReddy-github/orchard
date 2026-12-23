mod support;

use std::time::{Duration, Instant};

use base64::Engine;
use orchard_gateway::{Config, Error, Gateway, OfferState, Pairing, Scope};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{ALL, Approve, Harness, Memory, Pki, trickle};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn body(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.bytes().await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i.wrapping_mul(31) >> 3) as u8).collect()
}

async fn pair(h: &Harness, code: &str) -> (StatusCode, Value) {
    let request = json!({ "code": code, "name": "Meine Nummer 📱" });
    let response = h
        .client
        .post(h.url("/v1/pair"))
        .header("content-type", "application/json")
        .body(request.to_string())
        .send()
        .await
        .unwrap();
    body(response).await
}

// ---- happy paths ----

#[tokio::test(flavor = "multi_thread")]
async fn hello_names_the_computer_and_the_scopes() {
    let h = Harness::start().await;
    let (device, token) = h.device(&[Scope::ClipboardGet, Scope::FilesSend]);
    let (status, value) = body(h.get("/v1/hello", &token).send().await.unwrap()).await;
    assert_eq!(status, 200);
    assert_eq!(
        value,
        json!({ "computer": "Test-Rechner ✓", "api": 1, "device": device.id, "scopes": ["clipboard_get", "files_send"] })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn clipboard_in_and_out() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let text = "Grüße 日本語 🍎\nzweite Zeile";
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "text/plain; charset=utf-8")
        .body(text)
        .send()
        .await
        .unwrap();
    assert_eq!(
        body(r).await,
        (
            StatusCode::OK,
            json!({ "received": "text", "bytes": text.len() })
        )
    );
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "application/json")
        .body(json!({ "text": text }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "application/json")
        .body(json!({ "url": "https://example.org/ä?x=1" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(body(r).await.1["received"], "url");
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &pattern(5000)].concat();
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "image/png")
        .body(png.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(body(r).await.1["received"], "image");
    let clips = h.backend.state().clips.clone();
    assert_eq!(clips[0], ("text", text.as_bytes().to_vec()));
    assert_eq!(clips[1], ("text", text.as_bytes().to_vec()));
    assert_eq!(
        clips[2],
        ("url", "https://example.org/ä?x=1".as_bytes().to_vec())
    );
    assert_eq!(clips[3], ("image", png.clone()));

    let r = h.get("/v1/clipboard", &token).send().await.unwrap();
    assert_eq!(r.status(), 204);
    h.backend.state().shared = Some(("text/plain".into(), text.as_bytes().to_vec()));
    let r = h.get("/v1/clipboard", &token).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(r.text().await.unwrap(), text);
    h.backend.state().shared = Some(("image/png".into(), png.clone()));
    let r = h.get("/v1/clipboard", &token).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "image/png");
    assert_eq!(r.bytes().await.unwrap().as_ref(), png.as_slice());
}

#[tokio::test(flavor = "multi_thread")]
async fn images_must_match_their_type_and_text_must_be_utf8() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let post = |kind: &'static str, data: Vec<u8>| {
        h.post("/v1/clipboard", &token)
            .header("content-type", kind)
            .body(data)
            .send()
    };
    assert_eq!(
        post("image/jpeg", b"\x89PNG\r\n\x1a\nxx".to_vec())
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        post("text/plain", vec![0xff, 0xfe]).await.unwrap().status(),
        400
    );
    assert_eq!(
        post("text/plain; charset=latin1", vec![0xe9])
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        post("image/gif", b"GIF89a".to_vec())
            .await
            .unwrap()
            .status(),
        415
    );
    assert_eq!(
        post("application/json", br#"{"text":"a","url":"b"}"#.to_vec())
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        post("application/json", b"[1]".to_vec())
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(h.backend.state().clips.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_20_mib_file_goes_through_an_offer() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let data = pattern(20 * 1024 * 1024);
    let offer = json!({ "files": [{ "name": "Urlaub 🏖/IMG_1.MOV", "size": data.len() }, { "name": "kurz.txt", "size": 3 }] });
    let r = h
        .post("/v1/offers", &token)
        .body(offer.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(
        body(r).await,
        (
            StatusCode::OK,
            json!({ "offer": "o0", "state": "accepted" })
        )
    );
    let r = h.get("/v1/offers/o0", &token).send().await.unwrap();
    assert_eq!(
        body(r).await.1,
        json!({ "offer": "o0", "state": "accepted" })
    );

    let r = h
        .put("/v1/offers/o0/files/1", &token)
        .body(data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(body(r).await, (StatusCode::OK, json!({ "state": "done" })));
    let writes = h.backend.state().writes;
    // Repeating a finished file is a success and reads nothing.
    let r = h
        .put("/v1/offers/o0/files/1", &token)
        .body(data.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = h
        .put("/v1/offers/o0/files/2", &token)
        .body("abc")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    {
        let inner = h.backend.state();
        assert_eq!(inner.writes, writes + 1);
        assert_eq!(inner.offers[0].files[0].0, "Urlaub 🏖_IMG_1.MOV");
        assert!(inner.offers[0].received[0].as_deref() == Some(data.as_slice()));
        assert_eq!(
            inner.offers[0].received[1].as_deref(),
            Some(b"abc".as_slice())
        );
    }
    assert_eq!(
        h.put("/v1/offers/o0/files/3", &token)
            .body("x")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        h.get("/v1/offers/zzz", &token)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn offers_can_wait_or_be_declined() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    h.backend.offer_answer(OfferState::Waiting);
    let r = h
        .post("/v1/offers", &token)
        .body(json!({ "files": [{ "name": "a", "size": 1 }] }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(body(r).await.1["state"], "waiting");
    let r = h
        .put("/v1/offers/o0/files/1", &token)
        .body("a")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert!(body(r).await.1["message"].is_string());
    for bad in [
        json!({ "files": [] }),
        json!({ "files": [{ "size": 1 }] }),
        json!({ "names": "" }),
        json!({}),
    ] {
        let r = h
            .post("/v1/offers", &token)
            .body(bad.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn outbox_lists_downloads_and_acknowledges() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let data = pattern(3 * 1024 * 1024);
    let one = h
        .backend
        .put_outbox("Bericht Größe.pdf", "application/pdf", &data);
    let two = h.backend.put_outbox("a.txt", "text/plain", b"hello");
    let r = h.get("/v1/outbox", &token).send().await.unwrap();
    assert_eq!(
        body(r).await.1,
        json!({ "items": [
            { "item": one, "name": "Bericht Größe.pdf", "size": data.len(), "type": "application/pdf" },
            { "item": two, "name": "a.txt", "size": 5, "type": "text/plain" },
        ] })
    );
    let r = h
        .get(&format!("/v1/outbox/{one}"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "application/pdf");
    assert_eq!(
        r.headers()["content-disposition"],
        "attachment; filename=\"Bericht Gr__e.pdf\"; filename*=UTF-8''Bericht%20Gr%C3%B6%C3%9Fe.pdf"
    );
    assert_eq!(r.bytes().await.unwrap().as_ref(), data.as_slice());
    let r = h
        .post(&format!("/v1/outbox/{one}/saved"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(body(r).await, (StatusCode::OK, json!({ "state": "saved" })));
    let r = h
        .request(Method::DELETE, &format!("/v1/outbox/{two}"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(body(r).await.1, json!({ "state": "declined" }));
    let r = h.get("/v1/outbox", &token).send().await.unwrap();
    assert_eq!(body(r).await.1, json!({ "items": [] }));
    assert_eq!(
        h.get(&format!("/v1/outbox/{one}"), &token)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_names_never_reach_a_path_or_a_header() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let names = [
        "../../etc/passwd",
        "evil\u{202E}gpj.exe",
        "..",
        "CON",
        ".hidden",
        "a\u{0}b\r\nSet-Cookie: x=1",
        "x\"; filename=\"y",
    ];
    let files: Vec<Value> = names
        .iter()
        .map(|n| json!({ "name": n, "size": 1 }))
        .collect();
    let r = h
        .post("/v1/offers", &token)
        .body(json!({ "files": files }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    for (name, _) in &h.backend.state().offers[0].files {
        assert!(
            !name.contains(['/', '\\', '\0', '\r', '\n', '\u{202E}']),
            "{name:?}"
        );
        assert!(!name.starts_with('.') && !name.is_empty());
    }
    for (i, name) in names.iter().enumerate() {
        let id = h.backend.put_outbox(name, "application/octet-stream", b"x");
        let r = h
            .get(&format!("/v1/outbox/{id}"), &token)
            .send()
            .await
            .unwrap();
        let disposition = r.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(
            disposition.starts_with("attachment; filename=\""),
            "{i}: {disposition}"
        );
        assert!(
            !disposition.contains(['\r', '\n']) && !disposition.contains("../"),
            "{disposition}"
        );
        assert_eq!(disposition.matches('"').count(), 2, "{disposition}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn html_is_never_served_back() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let id = h
        .backend
        .put_outbox("page.html", "text/html", b"<script>alert(1)</script>");
    let r = h
        .get(&format!("/v1/outbox/{id}"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "application/octet-stream");
    assert_eq!(r.headers()["x-content-type-options"], "nosniff");
}

// ---- tls ----

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_does_not_trust_the_certificate_is_refused() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let stranger = Pki::new().client();
    assert!(
        stranger
            .get(h.url("/v1/hello"))
            .bearer_auth(&token)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_http_gets_nothing_useful() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let mut socket = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let request =
        format!("GET /v1/hello HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), socket.read_to_end(&mut seen)).await;
    let text = String::from_utf8_lossy(&seen);
    assert!(
        !text.contains("HTTP/1.1") && !text.contains("computer"),
        "{text:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn it_does_not_start_without_a_usable_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let pki = Pki::new();
    let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
    let config = |bind: Vec<std::net::SocketAddr>| {
        Config::new(bind, cert.clone(), key.clone(), Pairing::default())
    };
    let loopback = vec!["127.0.0.1:0".parse().unwrap()];
    let start = |config: Config| async { Gateway::start(config, Memory::new()).await.err() };
    assert!(matches!(
        start(config(loopback.clone())).await,
        Some(Error::Certificate(_))
    ));
    std::fs::write(&cert, "not a certificate").unwrap();
    std::fs::write(&key, "not a key").unwrap();
    assert!(matches!(
        start(config(loopback.clone())).await,
        Some(Error::Certificate(_))
    ));
    pki.issue(&cert, &key);
    let other = dir.path().join("other.pem");
    pki.issue(&dir.path().join("c2.pem"), &other);
    std::fs::copy(&other, &key).unwrap();
    assert!(
        matches!(
            start(config(loopback.clone())).await,
            Some(Error::Certificate(_))
        ),
        "key of another certificate"
    );
    pki.issue(&cert, &key);
    assert!(matches!(
        start(config(Vec::new())).await,
        Some(Error::NoAddress)
    ));
    let running = Gateway::start(config(loopback), Memory::new())
        .await
        .unwrap();
    let taken = running.addresses().to_vec();
    assert!(matches!(
        start(config(taken)).await,
        Some(Error::Bind { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_certificate_is_replaced_while_running_and_a_broken_file_is_ignored() {
    let h = Harness::with(|c| c.reload_every = Duration::from_millis(100)).await;
    let (_, token) = h.device(&ALL);
    let second = Pki::new();
    let (cert, key) = (h.dir.path().join("cert.pem"), h.dir.path().join("key.pem"));
    let works = |client: reqwest::Client| {
        let (url, token) = (h.url("/v1/hello"), token.clone());
        async move { client.get(url).bearer_auth(token).send().await.is_ok() }
    };
    assert!(works(h.pki.client()).await);
    assert!(!works(second.client()).await);

    second.issue(&cert, &key);
    let started = Instant::now();
    while !works(second.client()).await {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the new certificate was not picked up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!works(h.pki.client()).await);

    std::fs::write(&cert, "garbage").unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        works(second.client()).await,
        "the old certificate must stay"
    );
}

// ---- pairing ----

#[tokio::test(flavor = "multi_thread")]
async fn pairing_gives_a_working_token_and_stores_only_its_hash() {
    let h = Harness::start().await;
    let code = h.pairing.new_code().unwrap();
    let (status, value) = pair(&h, &code).await;
    assert_eq!(status, 200);
    let token = value["token"].as_str().unwrap();
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token)
        .unwrap();
    assert_eq!(raw.len(), 32);
    assert_eq!(
        h.backend.state().hashes,
        vec![<[u8; 32]>::from(Sha256::digest(token.as_bytes()))]
    );
    let (status, hello) = body(h.get("/v1/hello", token).send().await.unwrap()).await;
    assert_eq!(status, 200);
    assert_eq!(hello["device"], value["device"]);
    assert_eq!(hello["scopes"].as_array().unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_expired_missing_and_reused_codes_all_look_the_same() {
    let h = Harness::start().await;
    let missing = pair(&h, "ABCDEFGH").await;
    assert_eq!(missing.0, 403);

    let code = h.pairing.new_code().unwrap();
    let wrong = pair(
        &h,
        if code.starts_with('A') {
            "BBBBBBBB"
        } else {
            "AAAAAAAA"
        },
    )
    .await;
    assert_eq!(pair(&h, &code).await.0, 200);
    let reused = pair(&h, &code).await;

    let short = Pairing::with_lifetime(Duration::from_millis(50));
    let h2 = Harness::with(|c| c.pairing = short.clone()).await;
    let expired_code = short.new_code().unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let expired = pair(&h2, &expired_code).await;

    for answer in [&wrong, &reused, &expired] {
        assert_eq!(answer, &missing);
    }
    assert!(h2.backend.state().hashes.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_few_wrong_guesses_do_not_void_the_code_and_pairing_needs_json() {
    let h = Harness::start().await;
    let code = h.pairing.new_code().unwrap();
    let wrong = if code.starts_with('A') {
        "BBBBBBBB"
    } else {
        "AAAAAAAA"
    };
    for _ in 0..5 {
        assert_eq!(pair(&h, wrong).await.0, 403);
    }
    // Anything but JSON is refused before the code is looked at, so a web page cannot send it
    // without a preflight request, which gets no answer.
    let request = json!({ "code": code, "name": "x" }).to_string();
    for kind in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
    ] {
        let mut post = h.client.post(h.url("/v1/pair")).body(request.clone());
        if let Some(kind) = kind {
            post = post.header("content-type", kind);
        }
        assert_eq!(post.send().await.unwrap().status(), 415, "{kind:?}");
    }
    assert_eq!(h.backend.state().enrolled, 0);
    assert_eq!(pair(&h, &code).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_code_replaces_the_active_one() {
    let h = Harness::start().await;
    let first = h.pairing.new_code().unwrap();
    let second = h.pairing.new_code().unwrap();
    if first != second {
        assert_eq!(pair(&h, &first).await.0, 403);
    }
    assert_eq!(pair(&h, &second).await.0, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_or_unanswered_request_leaves_nothing_usable() {
    let h = Harness::with(|c| c.limits.pairing_wait = Duration::from_millis(400)).await;
    h.backend.state().approve = Approve::No;
    let code = h.pairing.new_code().unwrap();
    let (status, value) = pair(&h, &code).await;
    assert_eq!(status, 403);
    assert!(value["message"].as_str().unwrap().contains("declined"));

    h.backend.state().approve = Approve::Silence;
    let code = h.pairing.new_code().unwrap();
    let started = Instant::now();
    assert_eq!(pair(&h, &code).await.0, 408);
    assert!(started.elapsed() < Duration::from_secs(3));
    let inner = h.backend.state();
    assert!(inner.enrolled == 0 && inner.devices.is_empty());
}

// ---- authentication ----

#[tokio::test(flavor = "multi_thread")]
async fn missing_wrong_and_revoked_tokens_get_401() {
    let h = Harness::start().await;
    let (device, token) = h.device(&ALL);
    let no_token = h.client.get(h.url("/v1/hello")).send().await.unwrap();
    assert_eq!(no_token.status(), 401);
    assert_eq!(no_token.headers()["www-authenticate"], "Bearer");
    assert!(body(no_token).await.1["message"].is_string());
    assert_eq!(
        h.get("/v1/hello", "wrong").send().await.unwrap().status(),
        401
    );
    let basic = h
        .client
        .get(h.url("/v1/hello"))
        .header("authorization", format!("Basic {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(basic.status(), 401);
    assert_eq!(
        h.get("/v1/hello", &token).send().await.unwrap().status(),
        200
    );
    h.backend.revoke(&device.id);
    for path in ["/v1/hello", "/v1/clipboard", "/v1/outbox"] {
        assert_eq!(h.get(path, &token).send().await.unwrap().status(), 401);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_stops_an_upload_that_is_running() {
    let h = Harness::start().await;
    let (device, token) = h.device(&ALL);
    h.post("/v1/offers", &token)
        .body(json!({ "files": [{ "name": "big", "size": 1000 }] }).to_string())
        .send()
        .await
        .unwrap();
    let (feed, stream) = trickle();
    let request = h.put("/v1/offers/o0/files/1", &token).body(stream).send();
    let upload = tokio::spawn(request);
    feed.send(vec![1; 100]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.backend.revoke(&device.id);
    let outcome = tokio::time::timeout(Duration::from_secs(5), upload)
        .await
        .unwrap()
        .unwrap();
    if let Ok(response) = outcome {
        assert_eq!(response.status(), 401);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let inner = h.backend.state();
    assert_eq!(inner.aborted, 1);
    assert!(inner.offers[0].received[0].is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_stops_a_download_that_is_running() {
    let h = Harness::start().await;
    let (device, token) = h.device(&ALL);
    let (id, mut feed) = h.backend.put_live("big.bin", 1_000_000);
    let mut response = h
        .get(&format!("/v1/outbox/{id}"), &token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    feed.write_all(&[7; 1000]).await.unwrap();
    assert!(response.chunk().await.unwrap().is_some());
    h.backend.revoke(&device.id);
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match response.chunk().await {
                Err(_) | Ok(None) => return,
                Ok(Some(_)) => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the download kept running");
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_attempts_from_one_address_end_in_429() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    for _ in 0..10 {
        assert_eq!(
            h.get("/v1/hello", "nope").send().await.unwrap().status(),
            401
        );
    }
    let r = h.get("/v1/hello", "nope").send().await.unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "60");
    // A neighbour's failures never lock out a phone that is paired.
    assert_eq!(
        h.get("/v1/hello", &token).send().await.unwrap().status(),
        200
    );
    assert_eq!(pair(&h, "ABCDEFGH").await.0, 429);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_scopes_get_403() {
    let h = Harness::start().await;
    let (_, none) = h.device(&[]);
    let (_, only_get) = h.device(&[Scope::ClipboardGet]);
    let calls: [(Method, &str, &str); 8] = [
        (Method::POST, "/v1/clipboard", "x"),
        (Method::GET, "/v1/clipboard", ""),
        (
            Method::POST,
            "/v1/offers",
            r#"{"files":[{"name":"a","size":1}]}"#,
        ),
        (Method::GET, "/v1/offers/o0", ""),
        (Method::PUT, "/v1/offers/o0/files/1", "x"),
        (Method::GET, "/v1/outbox", ""),
        (Method::GET, "/v1/outbox/i1", ""),
        (Method::POST, "/v1/outbox/i1/saved", ""),
    ];
    for (method, path, data) in calls {
        let r = h
            .request(method.clone(), path, &none)
            .header("content-type", "text/plain")
            .body(data)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403, "{method} {path}");
        assert!(body(r).await.1["message"].is_string());
    }
    assert_eq!(
        h.request(Method::DELETE, "/v1/outbox/i1", &none)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        h.get("/v1/hello", &none).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        h.get("/v1/clipboard", &only_get)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        h.post("/v1/clipboard", &only_get)
            .header("content-type", "text/plain")
            .body("x")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
}

// ---- repeated requests ----

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_request_id_delivers_once() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let (_, other) = h.device(&ALL);
    let send = |token: &str, id: &str, text: &str| {
        h.post("/v1/clipboard", token)
            .header("x-request-id", id)
            .header("content-type", "text/plain")
            .body(text.to_owned())
            .send()
    };
    let first = body(send(&token, "abc-1", "one").await.unwrap()).await;
    let again = body(send(&token, "abc-1", "one").await.unwrap()).await;
    assert_eq!(first, again);
    assert_eq!(h.backend.state().clips.len(), 1);
    send(&token, "abc-2", "two").await.unwrap();
    send(&other, "abc-1", "three").await.unwrap();
    send(&token, "", "four").await.unwrap();
    assert_eq!(send(&token, "abc-2", "x").await.unwrap().status(), 200);
    let kinds: Vec<_> = h
        .backend
        .state()
        .clips
        .iter()
        .map(|(_, d)| String::from_utf8(d.clone()).unwrap())
        .collect();
    assert_eq!(kinds, ["one", "two", "three"]);
}

// ---- limits ----

#[tokio::test(flavor = "multi_thread")]
async fn oversized_bodies_are_refused_with_and_without_content_length() {
    let h = Harness::with(|c| {
        c.limits.text = 1024;
        c.limits.json = 512;
        c.limits.image = 4096;
        c.limits.file = 100;
    })
    .await;
    let (_, token) = h.device(&ALL);
    let post = |kind: &'static str| h.post("/v1/clipboard", &token).header("content-type", kind);
    // With Content-Length: refused before reading.
    assert_eq!(
        post("text/plain")
            .body(vec![b'a'; 1025])
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(
        post("text/plain")
            .body(vec![b'a'; 1024])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    // Text in JSON may be as long as plain text.
    for (length, status) in [(600, 200), (1025, 413)] {
        let body = format!(r#"{{"text":"{}"}}"#, "a".repeat(length));
        let r = post("application/json").body(body).send().await.unwrap();
        assert_eq!(r.status(), status);
    }
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0; 5000]].concat();
    assert_eq!(
        post("image/png").body(png).send().await.unwrap().status(),
        413
    );
    // Without it, the stream is cut at the limit.
    for (kind, limit) in [("text/plain", 1024), ("image/png", 4096)] {
        let (feed, stream) = trickle();
        let sending = tokio::spawn(post(kind).body(stream).send());
        for _ in 0..3 {
            let _ = feed.send(vec![b'a'; limit / 2]).await;
        }
        let outcome = tokio::time::timeout(Duration::from_secs(5), sending)
            .await
            .unwrap()
            .unwrap();
        if let Ok(response) = outcome {
            assert_eq!(response.status(), 413);
        }
    }
    let offer = json!({ "files": [{ "name": "a", "size": 101 }] });
    assert_eq!(
        h.post("/v1/offers", &token)
            .body(offer.to_string())
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    let big = json!({ "files": [{ "name": "a".repeat(600), "size": 1 }] });
    assert_eq!(
        h.post("/v1/offers", &token)
            .body(big.to_string())
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(h.backend.state().clips.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn default_limits_match_the_design() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    // First, because a refusal closes the connection, and the client may still try to use it.
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "text/plain")
        .body(vec![b'a'; 1024 * 1024])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "text/plain")
        .body(vec![b'a'; 1024 * 1024 + 1])
        .send()
        .await;
    // Refused before the body is read, so the client may see the connection close instead.
    assert!(r.map_or(true, |r| r.status() == 413));
    let r = h
        .post("/v1/clipboard", &token)
        .header("content-type", "application/json")
        .body(format!(r#"{{"text":"{}"}}"#, "a".repeat(1024 * 1024)))
        .send()
        .await;
    // Refused before the body is read, so the client may see the connection close instead.
    assert!(r.map_or(true, |r| r.status() == 413));
    let r = h
        .get("/v1/hello", &token)
        .header("x-junk", "a".repeat(64 * 1024))
        .send()
        .await;
    assert!(r.map_or(true, |r| r.status() == 431 || r.status() == 400));
}

#[tokio::test(flavor = "multi_thread")]
async fn short_and_long_uploads_are_refused_and_discarded() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    h.post("/v1/offers", &token)
        .body(json!({ "files": [{ "name": "f", "size": 1000 }] }).to_string())
        .send()
        .await
        .unwrap();
    let put = || h.put("/v1/offers/o0/files/1", &token);
    // Declared length differs from the offer.
    assert_eq!(put().body(vec![0; 999]).send().await.unwrap().status(), 400);
    assert_eq!(
        put().body(vec![0; 1001]).send().await.unwrap().status(),
        400
    );
    // Chunked and short.
    let (feed, stream) = trickle();
    feed.send(vec![0; 500]).await.unwrap();
    drop(feed);
    let r = put().body(stream).send().await.unwrap();
    assert_eq!(r.status(), 400);
    // Chunked and too long.
    let (feed, stream) = trickle();
    let sending = tokio::spawn(put().body(stream).send());
    for _ in 0..3 {
        let _ = feed.send(vec![0; 500]).await;
    }
    drop(feed);
    if let Ok(response) = sending.await.unwrap() {
        assert_eq!(response.status(), 413);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let inner = h.backend.state();
        assert!(inner.offers[0].received[0].is_none());
        // Two refused before reading, two cut while reading.
        assert_eq!(inner.aborted, 4);
    }
    // The right size still works afterwards.
    assert_eq!(
        put().body(vec![0; 1000]).send().await.unwrap().status(),
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_upload_is_cut_after_the_idle_time() {
    let h = Harness::with(|c| c.limits.idle = Duration::from_millis(400)).await;
    let (_, token) = h.device(&ALL);
    h.post("/v1/offers", &token)
        .body(json!({ "files": [{ "name": "f", "size": 1000 }] }).to_string())
        .send()
        .await
        .unwrap();
    let (feed, stream) = trickle();
    feed.send(vec![0; 10]).await.unwrap();
    let started = Instant::now();
    let outcome = h
        .put("/v1/offers/o0/files/1", &token)
        .body(stream)
        .send()
        .await;
    if let Ok(response) = outcome {
        assert_eq!(response.status(), 408);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(h.backend.state().aborted, 1);
    drop(feed);
}

#[expect(
    deprecated,
    reason = "the only constructor that picks the ring provider"
)]
fn tls_client(h: &Harness) -> tokio_rustls::TlsConnector {
    support::install_provider();
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(h.pki.ca_pem.as_bytes()) {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(std::sync::Arc::new(config))
}

use rustls::pki_types::pem::PemObject;

#[tokio::test(flavor = "multi_thread")]
async fn slow_clients_are_dropped() {
    let h = Harness::with(|c| {
        c.limits.idle = Duration::from_millis(400);
        c.limits.handshake = Duration::from_millis(400);
    })
    .await;
    // Connects and says nothing: no handshake.
    let mut quiet = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let mut buffer = [0; 16];
    let read = tokio::time::timeout(Duration::from_secs(3), quiet.read(&mut buffer))
        .await
        .expect("handshake timeout");
    assert!(matches!(read, Ok(0) | Err(_)));
    // Handshakes, then sends half a request head and stops.
    let tcp = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let mut tls = tls_client(&h).connect(name, tcp).await.unwrap();
    tls.write_all(b"GET /v1/hello HTTP/1.1\r\nHost: x\r\nAuth")
        .await
        .unwrap();
    let mut rest = Vec::new();
    let end = tokio::time::timeout(Duration::from_secs(3), tls.read_to_end(&mut rest)).await;
    assert!(end.is_ok(), "the half request was kept open");
    // Everyone else is still served.
    let (_, token) = h.device(&ALL);
    assert_eq!(
        h.get("/v1/hello", &token).send().await.unwrap().status(),
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_connections_from_one_address_are_dropped() {
    let h = Harness::with(|c| {
        c.limits.per_address = 3;
        c.limits.handshake = Duration::from_secs(5);
    })
    .await;
    let (_, token) = h.device(&ALL);
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(tokio::net::TcpStream::connect(h.addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut extra = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let mut buffer = [0; 1];
    let read = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut buffer))
        .await
        .expect("refused at once");
    assert!(matches!(read, Ok(0) | Err(_)));
    assert!(
        h.client
            .get(h.url("/v1/hello"))
            .bearer_auth(&token)
            .send()
            .await
            .is_err()
    );
    held.pop();
    let started = Instant::now();
    loop {
        if h.get("/v1/hello", &token).send().await.is_ok() {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the place was not freed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---- stopping ----

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_an_upload_is_bounded_and_discards_the_file() {
    let mut h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    h.post("/v1/offers", &token)
        .body(json!({ "files": [{ "name": "f", "size": 1000 }] }).to_string())
        .send()
        .await
        .unwrap();
    let (feed, stream) = trickle();
    let upload = tokio::spawn(h.put("/v1/offers/o0/files/1", &token).body(stream).send());
    feed.send(vec![0; 100]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let running = h.running.take().unwrap();
    let started = Instant::now();
    let stopping = tokio::spawn(running.stop());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        tokio::net::TcpStream::connect(h.addr).await.is_err(),
        "the listener must close before the upload is drained"
    );
    tokio::time::timeout(Duration::from_secs(6), stopping)
        .await
        .expect("stop is bounded")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let _ = tokio::time::timeout(Duration::from_secs(5), upload)
        .await
        .unwrap();
    // A cancelled task lets go of its file a moment after the stop.
    let started = Instant::now();
    while h.backend.state().aborted == 0 {
        assert!(started.elapsed() < Duration::from_secs(2), "it was kept");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.backend.state().aborted, 1);
    assert!(h.client.get(h.url("/v1/hello")).send().await.is_err());
    drop(feed);
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_stays_pending_while_running_and_stop_still_works() {
    let mut h = Harness::start().await;
    let running = h.running.take().unwrap();
    let waiting = tokio::time::timeout(Duration::from_millis(200), running.closed()).await;
    assert!(waiting.is_err(), "still running");
    // The pattern a caller uses: watch for the end, stop when asked.
    let (ask, asked) = tokio::sync::oneshot::channel::<()>();
    let caller = tokio::spawn(async move {
        tokio::select! {
            () = running.closed() => "ended by itself",
            _ = asked => {
                running.stop().await;
                "stopped"
            }
        }
    });
    ask.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), caller)
            .await
            .unwrap()
            .unwrap(),
        "stopped"
    );
}

// ---- shape of every answer ----

#[tokio::test(flavor = "multi_thread")]
async fn unknown_routes_and_methods_answer_in_json_and_never_in_html() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let (_, unscoped) = h.device(&[]);
    let paths = [
        "/",
        "/v1",
        "/v1/hello",
        "/v1/pair",
        "/v1/clipboard",
        "/v1/offers",
        "/v1/offers/o0",
        "/v1/offers/o0/files/1",
        "/v1/outbox",
        "/v1/outbox/i1",
        "/v1/outbox/i1/saved",
        "/nope",
        "/v1/%FF",
        "/v1/outbox/%FF",
        "/.git/config",
    ];
    let methods = [
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::PATCH,
        Method::HEAD,
        Method::OPTIONS,
    ];
    let mut seen = 0;
    for path in paths {
        for method in &methods {
            for who in [None, Some(&token), Some(&unscoped)] {
                let mut request = h.client.request(method.clone(), h.url(path));
                if let Some(token) = who {
                    request = request.bearer_auth(token);
                }
                let response = request
                    .send()
                    .await
                    .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
                let kind = response
                    .headers()
                    .get("content-type")
                    .map(|v| v.to_str().unwrap().to_owned());
                assert!(
                    !kind.as_deref().unwrap_or("").contains("html"),
                    "{method} {path}"
                );
                let status = response.status();
                let bytes = response.bytes().await.unwrap();
                if status.is_client_error() || status.is_server_error() {
                    if *method != Method::HEAD {
                        let value: Value = serde_json::from_slice(&bytes)
                            .unwrap_or_else(|_| panic!("{method} {path} {status}"));
                        assert!(value["message"].is_string(), "{method} {path}");
                    }
                    assert_eq!(
                        kind.as_deref(),
                        Some("application/json")
                            .filter(|_| *method != Method::HEAD)
                            .or(kind.as_deref())
                    );
                }
                seen += 1;
            }
        }
    }
    assert_eq!(seen, paths.len() * methods.len() * 3);
    assert_eq!(h.get("/nope", &token).send().await.unwrap().status(), 404);
    assert_eq!(
        h.request(Method::DELETE, "/v1/hello", &token)
            .send()
            .await
            .unwrap()
            .status(),
        405
    );
}

// ---- review fixes ----

fn png(extra: usize) -> Vec<u8> {
    [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0; extra]].concat()
}

#[tokio::test(flavor = "multi_thread")]
async fn image_bodies_wait_for_a_buffer_and_the_wait_counts_as_idle() {
    let h = Harness::with(|c| {
        c.limits.image_buffers = 1;
        c.limits.idle = Duration::from_millis(500);
    })
    .await;
    let (_, token) = h.device(&ALL);
    let image = |body| {
        h.post("/v1/clipboard", &token)
            .header("content-type", "image/png")
            .body(body)
            .send()
    };
    let (feed, stream) = trickle();
    let first = tokio::spawn(image(stream));
    feed.send(png(10)).await.unwrap();
    tokio::spawn(async move {
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = feed.send(vec![0; 10]).await;
        }
    });
    // Long enough for a busy computer to give the first image its place.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    let second = image(png(10).into()).await.unwrap();
    assert_eq!(second.status(), 408);
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(first.await.unwrap().unwrap().status(), 200);
    assert_eq!(image(png(10).into()).await.unwrap().status(), 200);
    assert_eq!(h.backend.state().clips.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn request_ids_of_one_device_never_evict_another_devices_and_running_ones_stay() {
    let h = Harness::with(|c| c.limits.per_address = 64).await;
    let (_, a) = h.device(&ALL);
    let (_, b) = h.device(&ALL);
    let (_, c) = h.device(&ALL);
    let send = |token: &str, id: String| {
        h.post("/v1/clipboard", token)
            .header("x-request-id", id)
            .header("content-type", "text/plain")
            .body("x")
            .send()
    };
    assert_eq!(send(&a, "keep".into()).await.unwrap().status(), 200);
    for i in 0..1100 {
        assert_eq!(send(&b, format!("b{i}")).await.unwrap().status(), 200);
    }
    assert_eq!(send(&a, "keep".into()).await.unwrap().status(), 200);
    assert_eq!(
        h.backend.state().clips.len(),
        1101,
        "a's request was delivered twice"
    );

    h.backend.open.send_replace(false);
    let running: Vec<_> = (0..32)
        .map(|i| tokio::spawn(send(&c, format!("c{i}"))))
        .collect();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let full = tokio::time::timeout(Duration::from_secs(2), send(&c, "one-more".into()))
        .await
        .expect("a request over the cap must be answered, not wait")
        .unwrap();
    assert_eq!(full.status(), 429);
    h.backend.open.send_replace(true);
    for request in running {
        assert_eq!(request.await.unwrap().unwrap().status(), 200);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ids_in_paths_are_plain_words() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let long = "a".repeat(65);
    for path in [
        "/v1/offers/..%2F..%2Fetc%2Fpasswd".to_owned(),
        "/v1/offers/a.b".to_owned(),
        "/v1/offers/%C3%A4".to_owned(),
        "/v1/outbox/%2E%2E".to_owned(),
        "/v1/outbox/a%20b".to_owned(),
        format!("/v1/offers/{long}"),
        format!("/v1/outbox/{long}"),
    ] {
        assert_eq!(
            h.get(&path, &token).send().await.unwrap().status(),
            404,
            "{path}"
        );
    }
    for path in [
        "/v1/offers/o0/files/%2B1",
        "/v1/offers/o0/files/1x",
        "/v1/offers/o0/files/-1",
        "/v1/offers/a.b/files/1",
    ] {
        let r = h.put(path, &token).body("x").send().await.unwrap();
        assert_eq!(r.status(), 404, "{path}");
    }
    let r = h
        .post("/v1/outbox/a%2Eb/saved", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
    assert!(
        h.backend.state().seen.is_empty(),
        "{:?}",
        h.backend.state().seen
    );
}

fn vanish_request(token: &str, head: &str, kind: &str, body: &str) -> Vec<u8> {
    format!(
        "{head} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Sends a whole request and closes the connection without waiting for the answer.
async fn send_and_vanish(h: &Harness, request: Vec<u8>) {
    support::install_provider();
    let tcp = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
    let mut tls = tls_client(h).connect(name, tcp).await.unwrap();
    tls.write_all(&request).await.unwrap();
    tls.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_has_started_is_finished_when_the_phone_disconnects() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let offer = json!({ "files": [{ "name": "f", "size": 5 }] }).to_string();
    h.post("/v1/offers", &token)
        .body(offer)
        .send()
        .await
        .unwrap();
    h.backend.state().delay = Duration::from_millis(400);
    let upload = vanish_request(
        &token,
        "PUT /v1/offers/o0/files/1",
        "application/octet-stream",
        "hello",
    );
    send_and_vanish(&h, upload).await;
    let clip = vanish_request(&token, "POST /v1/clipboard", "text/plain", "copied");
    send_and_vanish(&h, clip).await;
    let code = h.pairing.new_code().unwrap();
    let request = json!({ "code": code, "name": "x" }).to_string();
    send_and_vanish(
        &h,
        vanish_request("", "POST /v1/pair", "application/json", &request),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    let inner = h.backend.state();
    assert_eq!(
        inner.offers[0].received[0].as_deref(),
        Some(b"hello".as_slice()),
        "upload"
    );
    assert_eq!(inner.clips.len(), 1, "clipboard");
    assert_eq!(inner.enrolled, 1, "enroll");
    assert_eq!(inner.aborted, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn head_is_refused_everywhere() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let id = h.backend.put_outbox("a", "text/plain", b"x");
    for path in [
        "/v1/clipboard",
        "/v1/hello",
        "/v1/outbox",
        "/v1/offers/o0",
        "/nope",
    ] {
        let r = h
            .client
            .head(h.url(path))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 405, "{path}");
    }
    let r = h
        .client
        .head(h.url(&format!("/v1/outbox/{id}")))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 405);
    let inner = h.backend.state();
    assert_eq!(inner.reads, 0);
    assert!(inner.seen.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_web_links_reach_the_clipboard() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let send = |url: &str| {
        h.post("/v1/clipboard", &token)
            .header("content-type", "application/json")
            .body(json!({ "url": url }).to_string())
            .send()
    };
    for bad in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "ftp://example.org/x",
        "data:text/html,hi",
        "https://",
        "http://a b",
        "//example.org",
        "https:/example.org",
        "",
    ] {
        let r = send(bad).await.unwrap();
        assert_eq!(r.status(), 400, "{bad}");
        assert!(
            body(r).await.1["message"]
                .as_str()
                .unwrap()
                .contains("http")
        );
    }
    for good in ["http://a.example/x", "HTTPS://A.example/ä?q=1#f"] {
        assert_eq!(send(good).await.unwrap().status(), 200, "{good}");
    }
    assert_eq!(h.backend.state().clips.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tiny_header_limit_is_raised_to_what_hyper_needs() {
    let h = Harness::with(|c| c.limits.header = 100).await;
    let (_, token) = h.device(&ALL);
    let r = h.get("/v1/hello", &token).send().await.expect("served");
    assert_eq!(r.status(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backend_is_told_where_a_pairing_request_came_from() {
    let h = Harness::start().await;
    let code = h.pairing.new_code().unwrap();
    assert_eq!(pair(&h, &code).await.0, 200);
    assert_eq!(
        h.backend.state().asked_from,
        vec![std::net::IpAddr::from([127, 0, 0, 1])]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_must_match_its_announced_size() {
    let h = Harness::start().await;
    let (_, token) = h.device(&ALL);
    let fine = h.backend.put_outbox("fine", "text/plain", &[1; 1000]);
    let longer = h.backend.put_outbox("longer", "text/plain", &[1; 1000]);
    let shorter = h.backend.put_outbox("shorter", "text/plain", &[1; 1000]);
    {
        let mut inner = h.backend.state();
        inner.outbox[1].claimed = Some(500);
        inner.outbox[2].claimed = Some(2000);
    }
    let read = |id: String| {
        let request = h.get(&format!("/v1/outbox/{id}"), &token).send();
        async move { request.await?.bytes().await }
    };
    assert_eq!(read(fine).await.unwrap().len(), 1000);
    assert!(
        read(longer).await.is_err(),
        "silently cut to the announced size"
    );
    assert!(read(shorter).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn names_in_an_offer_become_different_and_too_much_is_refused() {
    let h = Harness::with(|c| {
        c.limits.file = u64::MAX;
        c.limits.offer = 100;
    })
    .await;
    let (_, token) = h.device(&ALL);
    let offer = |files: Value| {
        h.post("/v1/offers", &token)
            .body(json!({ "files": files }).to_string())
            .send()
    };
    let named = json!({ "names": "a.TXT\nA.txt\nx\nx\nIMG_1.HEIC.heic\n..\nfile" });
    let answer = h.post("/v1/offers", &token).body(named.to_string()).send();
    assert_eq!(answer.await.unwrap().status(), 200);
    let names: Vec<String> = {
        let state = h.backend.state();
        state.offers[0].files.iter().map(|f| f.0.clone()).collect()
    };
    assert_eq!(
        names,
        [
            "a.TXT",
            "A (2).txt",
            "x",
            "x (2)",
            "IMG_1.HEIC",
            "file",
            "file (2)"
        ]
    );
    let sizes = |a: u64, b: u64| json!([{ "name": "a", "size": a }, { "name": "b", "size": b }]);
    assert_eq!(offer(sizes(u64::MAX, 1)).await.unwrap().status(), 413);
    assert_eq!(offer(sizes(60, 41)).await.unwrap().status(), 413);
    assert_eq!(offer(sizes(60, 40)).await.unwrap().status(), 200);
    assert_eq!(h.backend.state().offers.len(), 2);
}

// ---- notes and actions ----

#[tokio::test(flavor = "multi_thread")]
async fn notes_go_both_ways_and_links_are_checked() {
    let h = Harness::start().await;
    let (_, token) = h.device(&[Scope::Notes]);
    let send = |value: Value| {
        let request = h.post("/v1/notes", &token);
        let request = request.header("content-type", "application/json");
        async move { body(request.body(value.to_string()).send().await.unwrap()).await }
    };
    for (value, status) in [
        (json!({ "text": "Milk" }), 200),
        (json!({ "text": "Call back", "task": true }), 200),
        (json!({ "url": " https://example.org/a " }), 200),
        (json!({ "url": "javascript:alert(1)" }), 400),
        (json!({ "url": "file:///etc/passwd" }), 400),
        (json!({ "url": "https:///nowhere" }), 400),
        (json!({ "url": "https://bank.example@evil.example/" }), 400),
        (
            json!({ "url": "https://bank.example\\@evil.example/" }),
            400,
        ),
        (json!({ "text": " " }), 400),
        (json!({ "text": "a", "url": "https://a.b" }), 400),
        (json!({ "text": "x".repeat(16 * 1024 + 1) }), 413),
    ] {
        assert_eq!(send(value.clone()).await.0, status, "{value}");
    }
    let (_, list) = body(h.get("/v1/notes", &token).send().await.unwrap()).await;
    assert_eq!(
        list["items"][2],
        json!({ "id": "n2", "kind": "link", "text": "https://example.org/a" })
    );
    assert_eq!(
        (&list["count"], &list["items"][1]["kind"]),
        (&json!(3), &json!("task"))
    );
    let done = h.post("/v1/notes/n2/done", &token).send().await.unwrap();
    assert_eq!(done.status(), 200);
    assert_eq!(h.backend.state().seen, ["n2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_needs_its_own_right_and_a_fresh_ticket() {
    let h = Harness::start().await;
    let everything_else = [&ALL[..], &[Scope::Notes, Scope::Status]].concat();
    let (_, other) = h.device(&everything_else);
    let (_, token) = h.device(&[Scope::Control]);
    let (_, second) = h.device(&[Scope::Control]);
    let act = |token: &str, value: Value| {
        let request = h.post("/v1/control", token);
        let request = request.header("content-type", "application/json");
        async move { body(request.body(value.to_string()).send().await.unwrap()).await }
    };
    let ticket = |token: &str| {
        let request = h.get("/v1/control", token);
        async move { body(request.send().await.unwrap()).await }
    };
    // Files, the clipboard and notes do not include it, and it does not include them.
    assert_eq!(ticket(&other).await.0, 403);
    let given = ticket(&token).await.1["ticket"].clone();
    let louder = json!({ "action": "louder", "ticket": given });
    assert_eq!(act(&other, louder.clone()).await.0, 403);
    for path in ["/v1/outbox", "/v1/clipboard", "/v1/notes", "/v1/status"] {
        assert_eq!(
            h.get(path, &token).send().await.unwrap().status(),
            403,
            "{path}"
        );
    }
    // Neither another phone nor a repetition can use it.
    assert_eq!(act(&second, louder.clone()).await.0, 409);
    assert_eq!(act(&token, louder.clone()).await.0, 200);
    assert_eq!(act(&token, louder).await.0, 409);
    for wrong in ["sh -c id", "Louder", "", "next_slide"] {
        let given = ticket(&token).await.1["ticket"].clone();
        let (status, _) = act(&token, json!({ "action": wrong, "ticket": given })).await;
        assert_eq!(status, 400, "{wrong}");
    }
    assert_eq!(act(&token, json!({ "action": "mute" })).await.0, 400);
    assert_eq!(h.backend.state().acted, [orchard_gateway::Action::Louder]);
    let (status, told) = body(h.get("/v1/status", &other).send().await.unwrap()).await;
    assert_eq!(
        (status.as_u16(), &told["text"]),
        (200, &json!("Load: 1\nMemory: 2"))
    );
}
