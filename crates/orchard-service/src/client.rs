//! Client side of the local socket.

use std::io;
use std::path::Path;

use crate::update::is_newer;
use futures::{SinkExt, StreamExt};
use orchard_core::product;
use orchard_core::protocol::{
    Call, ErrorCode, Failure, MAX_LINE, PROTOCOL, Reply, Request, ServerLine, Snapshot,
};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec, LinesCodecError};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("the Orchard service is not running")]
    NotRunning,
    #[error("the connection to the Orchard service was lost: {0}")]
    Lost(String),
    #[error(transparent)]
    Refused(#[from] Failure),
}

impl From<LinesCodecError> for ClientError {
    fn from(error: LinesCodecError) -> Self {
        Self::Lost(error.to_string())
    }
}

pub struct Client {
    lines: Framed<UnixStream, LinesCodec>,
    next_id: u64,
}

impl Client {
    pub async fn connect(socket: &Path) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                    ClientError::NotRunning
                }
                _ => ClientError::Lost(error.to_string()),
            })?;
        let mut client = Self {
            lines: Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE)),
            next_id: 1,
        };
        client.call(Request::Hello { protocol: PROTOCOL }).await?;
        Ok(client)
    }

    pub async fn call(&mut self, request: Request) -> Result<Reply, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let text = serde_json::to_string(&Call { id, request })
            .map_err(|e| ClientError::Lost(e.to_string()))?;
        // The service would close the connection without a word.
        if text.len() > MAX_LINE {
            return Err(Failure {
                code: ErrorCode::BadRequest,
                message: "This is too much for one request. Select fewer items.".into(),
            }
            .into());
        }
        self.lines.send(text).await?;
        loop {
            match self.receive().await? {
                ServerLine::Ok { id: got, reply } if got == id => return Ok(reply),
                ServerLine::Error { id: got, error } if got == id || got == 0 => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
    }

    /// Turns this connection into a stream of snapshots, starting with the current one.
    pub async fn subscribe(mut self) -> Result<Updates, ClientError> {
        self.call(Request::Subscribe).await?;
        Ok(Updates(self))
    }

    async fn receive(&mut self) -> Result<ServerLine, ClientError> {
        let line = self
            .lines
            .next()
            .await
            .ok_or_else(|| ClientError::Lost("the service closed it".into()))??;
        serde_json::from_str(&line).map_err(|e| ClientError::Lost(e.to_string()))
    }
}

/// Asks a service of an older version to end, which is what remains running after an update.
/// It saves where it is, and the next one goes on from there.
pub async fn end_older_version(socket: &Path) -> Result<bool, ClientError> {
    let Ok(stream) = UnixStream::connect(socket).await else {
        return Ok(false);
    };
    let process = stream.peer_cred().ok().and_then(|peer| peer.pid());
    let mut client = Client {
        lines: Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE)),
        next_id: 1,
    };
    // shortcut: a service that speaks an older protocol stays and is only reported, tell both
    // directions apart when the protocol changes for the first time.
    let is_older = match client.call(Request::Hello { protocol: PROTOCOL }).await {
        Ok(Reply::Hello { version, .. }) => is_newer(product::VERSION, &version),
        Err(ClientError::Refused(_)) | Ok(_) => false,
        Err(error) => return Err(error),
    };
    let process = process.and_then(rustix::process::Pid::from_raw);
    if let (true, Some(process)) = (is_older, process) {
        rustix::process::kill_process(process, rustix::process::Signal::TERM)
            .map_err(|error| ClientError::Lost(error.to_string()))?;
        return Ok(true);
    }
    Ok(false)
}

pub struct Updates(Client);

impl Updates {
    pub async fn next(&mut self) -> Result<Snapshot, ClientError> {
        loop {
            if let ServerLine::Event { snapshot } = self.0.receive().await? {
                return Ok(*snapshot);
            }
        }
    }
}
