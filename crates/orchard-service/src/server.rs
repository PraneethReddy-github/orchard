//! Local socket server. Only processes of the same user are answered.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use orchard_core::product;
use orchard_core::protocol::{
    Call, ErrorCode, Failure, MAX_LINE, PROTOCOL, Reply, Request, ServerLine,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};

use crate::hub::Hub;

const MAX_CLIENTS: usize = 32;
const MAX_RUNNING: usize = 8;
const FIRST_MESSAGE: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);

/// Held for the life of the service so a second instance cannot start.
pub struct InstanceLock(#[expect(dead_code, reason = "dropping the file releases the lock")] File);

impl InstanceLock {
    /// Returns `None` when another instance already runs.
    pub fn acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

/// The lock proves that any socket already at `path` is left over from a crash.
pub fn bind(path: &Path, _lock: &InstanceLock) -> io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub async fn serve(listener: UnixListener, hub: Arc<Hub>, owner: u32) {
    let slots = Arc::new(Semaphore::new(MAX_CLIENTS));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Usually too many open files. Existing work must go on meanwhile.
                tracing::error!(%error, "could not accept a connection");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !matches!(stream.peer_cred(), Ok(peer) if peer.uid() == owner) {
            tracing::warn!("refused a connection from another user");
            continue;
        }
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            tracing::warn!("refused a connection because too many clients are connected");
            continue;
        };
        let hub = hub.clone();
        tokio::spawn(async move {
            if let Err(error) = converse(stream, hub).await {
                tracing::debug!(%error, "client connection ended");
            }
            drop(slot);
        });
    }
}

type Lines = Framed<UnixStream, LinesCodec>;

async fn converse(stream: UnixStream, hub: Arc<Hub>) -> Result<(), LinesCodecError> {
    let mut lines = Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE));
    let Ok(Some(first)) = tokio::time::timeout(FIRST_MESSAGE, lines.next()).await else {
        return Ok(());
    };
    if !greet(&mut lines, &first?).await? {
        return Ok(());
    }

    let mut updates = hub.subscribe();
    let mut subscribed = false;
    // Slow requests run beside the loop, so they never hold back updates.
    let mut running = JoinSet::new();
    loop {
        tokio::select! {
            line = lines.next(), if running.len() < MAX_RUNNING => {
                let Some(line) = line else { return Ok(()) };
                match serde_json::from_str::<Call>(&line?) {
                    Ok(Call { id, request: Request::Subscribe }) => {
                        subscribed = true;
                        updates.mark_changed();
                        send(&mut lines, &ServerLine::Ok { id, reply: Reply::Done }).await?;
                    }
                    Ok(call) => {
                        let hub = hub.clone();
                        // Its own task finishes what it started even if the client leaves.
                        let work = tokio::spawn(async move { handle(&hub, call.request).await });
                        running.spawn(async move {
                            match work.await.unwrap_or_else(|error| Err(stopped(&error))) {
                                Ok(reply) => ServerLine::Ok { id: call.id, reply },
                                Err(error) => ServerLine::Error { id: call.id, error },
                            }
                        });
                    }
                    Err(error) => send(&mut lines, &bad_request(&error)).await?,
                }
            }
            Some(finished) = running.join_next() => {
                if let Ok(line) = finished {
                    send(&mut lines, &line).await?;
                }
            }
            changed = updates.changed(), if subscribed => {
                if changed.is_err() {
                    return Ok(());
                }
                let snapshot = updates.borrow_and_update().clone();
                send(&mut lines, &ServerLine::Event { snapshot }).await?;
            }
            // Subscribers may stay silent. Anyone else would only occupy a place.
            () = tokio::time::sleep(IDLE), if !subscribed && running.is_empty() => return Ok(()),
        }
    }
}

fn stopped(error: &tokio::task::JoinError) -> Failure {
    tracing::error!(%error, "a request failed");
    Failure {
        code: ErrorCode::Internal,
        message: "Something went wrong inside the service. Try again.".into(),
    }
}

async fn greet(lines: &mut Lines, first: &str) -> Result<bool, LinesCodecError> {
    let (accepted, line) = match serde_json::from_str::<Call>(first) {
        Ok(Call {
            id,
            request: Request::Hello { protocol: PROTOCOL },
        }) => (
            true,
            ServerLine::Ok {
                id,
                reply: Reply::Hello {
                    protocol: PROTOCOL,
                    version: product::VERSION.into(),
                },
            },
        ),
        Ok(call) => (
            false,
            ServerLine::Error {
                id: call.id,
                error: Failure {
                    code: ErrorCode::IncompatibleProtocol,
                    message: format!(
                        "This service speaks protocol {PROTOCOL}. Restart {} so every part runs the same version.",
                        product::NAME
                    ),
                },
            },
        ),
        Err(error) => (false, bad_request(&error)),
    };
    send(lines, &line).await?;
    Ok(accepted)
}

/// Uses id 0, which clients never send, because the real id could not be read.
fn bad_request(error: &serde_json::Error) -> ServerLine {
    ServerLine::Error {
        id: 0,
        error: Failure {
            code: ErrorCode::BadRequest,
            message: format!("The request is not valid: {error}."),
        },
    }
}

async fn send(lines: &mut Lines, line: &ServerLine) -> Result<(), LinesCodecError> {
    let text = serde_json::to_string(line).map_err(io::Error::from)?;
    // A client that stops reading must not keep its place forever.
    tokio::time::timeout(WRITE, lines.send(text))
        .await
        .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()))
}

async fn handle(hub: &Hub, request: Request) -> Result<Reply, Failure> {
    match request {
        Request::Health => Ok(Reply::Health(hub.health())),
        Request::Snapshot => Ok(Reply::Snapshot(hub.snapshot())),
        Request::Refresh => {
            hub.refresh();
            Ok(Reply::Done)
        }
        Request::RequestTrust { udid } => hub.request_trust(&udid).await.map(Reply::Trust),
        Request::Forget { udid } => hub.forget(&udid).await.map(|()| Reply::Done),
        Request::Settings => hub.settings().map(Reply::Settings),
        Request::SaveSettings { settings } => hub.save_settings(&settings).map(|()| Reply::Done),
        Request::Hello { .. } | Request::Subscribe => Err(Failure {
            code: ErrorCode::BadRequest,
            message: "That request is not valid here.".into(),
        }),
    }
}
