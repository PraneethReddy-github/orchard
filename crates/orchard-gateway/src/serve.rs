//! Accepts connections, enforces the connection limits and runs TLS and HTTP on them.

use std::pin::pin;
use std::sync::Arc;

use axum::Extension;
use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Duration, Instant, sleep, timeout};
use tokio_rustls::TlsAcceptor;

use crate::api::Peer;
use crate::config::Limits;
use crate::limiter::{Addresses, Slot};
use crate::stall::Stall;

const REPORT_EVERY: Duration = Duration::from_secs(60);

pub struct Context {
    pub acceptor: TlsAcceptor,
    pub app: Router,
    pub limits: Limits,
    pub addresses: Arc<Addresses>,
}

/// Runs until `stop` changes, then waits for the connections to finish what they are doing.
pub async fn accept(listener: TcpListener, context: Arc<Context>, mut stop: watch::Receiver<bool>) {
    let mut connections = JoinSet::new();
    let mut refused = 0u32;
    let mut reported = Instant::now()
        .checked_sub(REPORT_EVERY)
        .unwrap_or_else(Instant::now);
    loop {
        let (stream, peer) = tokio::select! {
            _ = stop.changed() => break,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Usually too many open files. Connections that exist must go on.
                    tracing::error!(%error, "could not accept a connection");
                    sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
        };
        while connections.try_join_next().is_some() {}
        let Some(slot) = context.addresses.admit(peer.ip()) else {
            // One line a minute, so a flood cannot fill the log. Addresses are never logged.
            refused += 1;
            if reported.elapsed() >= REPORT_EVERY {
                tracing::warn!(refused, "refused connections: too many");
                (refused, reported) = (0, Instant::now());
            }
            continue;
        };
        connections.spawn(connection(
            stream,
            peer,
            slot,
            context.clone(),
            stop.clone(),
        ));
    }
    // No new connections while the running ones finish.
    drop(listener);
    while connections.join_next().await.is_some() {}
}

async fn connection(
    stream: TcpStream,
    peer: std::net::SocketAddr,
    _slot: Slot,
    context: Arc<Context>,
    mut stop: watch::Receiver<bool>,
) {
    let limits = &context.limits;
    let stream = Stall::new(stream, limits.idle);
    let Ok(Ok(tls)) = timeout(limits.handshake, context.acceptor.accept(stream)).await else {
        return;
    };
    let service = TowerToHyperService::new(context.app.clone().layer(Extension(Peer(peer))));
    let mut connection = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(limits.idle)
            .max_buf_size(limits.header.max(8192))
            .serve_connection(TokioIo::new(tls), service)
    );
    tokio::select! {
        _ = connection.as_mut() => return,
        _ = stop.changed() => connection.as_mut().graceful_shutdown(),
    }
    let _ = connection.await;
}
