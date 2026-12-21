mod support;

use std::time::Duration;

use support::{Harness, LogSink};
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn refused_connections_are_logged_once_with_a_count_and_without_addresses() {
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(sink.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let h = Harness::with(|c| c.limits.per_address = 1).await;
    let _held = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..5 {
        let mut extra = tokio::net::TcpStream::connect(h.addr).await.unwrap();
        let mut buffer = [0; 1];
        let _ = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut buffer)).await;
    }
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = log.lines().filter(|l| l.contains("refused")).collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains("refused=1"), "{log}");
    assert!(!log.contains("127.0.0.1"), "{log}");
}
