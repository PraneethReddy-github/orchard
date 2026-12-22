//! Tells an address about an event. What is sent is signed, and its answer is never acted on.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{Request, StatusCode, Uri, header};
use hmac::{Hmac, Mac};
use http_body_util::Full;
use hyper::client::conn::http1::handshake;
use hyper_util::rt::TokioIo;
use orchard_core::extend::Event;
use orchard_core::product;
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::wireless::known_authorities;

const LONGEST: Duration = Duration::from_secs(15);

/// Only encrypted, unless it stays on this computer.
pub fn checked(url: &str) -> Result<Uri, &'static str> {
    const WRONG: &str = "Use an address that begins with https://.";
    if url.len() > 2000 {
        return Err("The address is too long.");
    }
    let uri: Uri = url.parse().map_err(|_| WRONG)?;
    let authority = uri.authority().ok_or(WRONG)?;
    if authority.as_str().contains('@') {
        return Err("The address may not hold a name and a password.");
    }
    let is_here = matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match uri.scheme_str() {
        Some("https") => Ok(uri),
        Some("http") if is_here => Ok(uri),
        _ => Err(WRONG),
    }
}

/// Sends once. The answer is only looked at for its status, and redirects are not followed.
pub async fn send(url: &str, secret: &str, event: &Event) -> Result<(), String> {
    let body = serde_json::to_vec(event).map_err(|e| e.to_string())?;
    match timeout(LONGEST, post(url, secret, event, body)).await {
        Ok(Ok(status)) if status.is_success() => Ok(()),
        Ok(Ok(status)) => Err(format!("The receiver answered with {}.", status.as_u16())),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("No answer in time.".into()),
    }
}

/// The receiver makes the same from the time, a dot and the body, and compares.
pub fn signature(secret: &str, time: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("any length works");
    mac.update(time.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let sum = mac.finalize().into_bytes();
    sum.iter().map(|b| format!("{b:02x}")).collect()
}

async fn post(url: &str, secret: &str, event: &Event, body: Vec<u8>) -> Result<StatusCode, String> {
    let uri = checked(url)?;
    let host = uri.host().unwrap_or_default().to_owned();
    let is_secure = uri.scheme_str() == Some("https");
    let port = uri.port_u16().unwrap_or(if is_secure { 443 } else { 80 });
    let plain_host = host.trim_matches(['[', ']']).to_owned();
    let stream = TcpStream::connect((plain_host.as_str(), port))
        .await
        .map_err(|error| format!("No connection: {error}."))?;
    let time = chrono::Utc::now().timestamp();
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let request = Request::post(path)
        .header(header::HOST, uri.authority().map_or("", |a| a.as_str()))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::USER_AGENT, product::NAME)
        .header("orchard-event", &event.id)
        .header("orchard-time", time)
        .header("orchard-signature", signature(secret, time, &body))
        .body(Full::new(Bytes::from(body)))
        .map_err(|error| error.to_string())?;
    if !is_secure {
        return exchange(stream, request).await;
    }
    let name = ServerName::try_from(plain_host).map_err(|error| error.to_string())?;
    let stream = TlsConnector::from(Arc::new(known_authorities()?))
        .connect(name, stream)
        .await
        .map_err(|error| format!("No safe connection: {error}."))?;
    exchange(stream, request).await
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    request: Request<Full<Bytes>>,
) -> Result<StatusCode, String> {
    let (mut sender, connection) = handshake(TokioIo::new(stream))
        .await
        .map_err(|error| error.to_string())?;
    let answer = async {
        let answer = sender.send_request(request).await;
        answer.map(|answer| answer.status())
    };
    let mut connection = std::pin::pin!(connection);
    let mut answer = std::pin::pin!(answer);
    // The connection is dropped with the status, so nobody can send without end.
    tokio::select! {
        answer = &mut answer => answer,
        _ = &mut connection => answer.await,
    }
    .map_err(|error| format!("No answer: {error}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_safe_addresses_are_taken() {
        for good in [
            "https://example.org/hook?x=1",
            "http://localhost:9000/",
            "http://[::1]:9000/",
        ] {
            assert!(checked(good).is_ok(), "{good}");
        }
        for bad in [
            "http://example.org/",
            "http://localhost.example.org/",
            "https://a:b@example.org/",
            "ftp://localhost/",
            "/etc/passwd",
            "",
        ] {
            assert!(checked(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_signature_is_the_usual_one() {
        // echo -n '7.{}' | openssl dgst -sha256 -hmac key
        assert_eq!(
            signature("key", 7, b"{}"),
            "77bc83bd1f40422311e47918b203449aecf84b02c1568bb1b570ac2a474cc2d8"
        );
    }
}
