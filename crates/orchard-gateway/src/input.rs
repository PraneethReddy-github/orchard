//! Reads a request body with a size limit and a stall limit.

use std::time::Duration;

use axum::body::{Body, BodyDataStream, Bytes};
use axum::http::{HeaderMap, StatusCode, header};
use futures::StreamExt;
use serde::de::DeserializeOwned;
use tokio::time::timeout;

use crate::api::ApiError;

/// Idle periods for a body that is kept in memory.
const PATIENCE: u32 = 6;

pub struct Input {
    stream: BodyDataStream,
    left: u64,
    idle: Duration,
}

/// The media type of the request, lower case and without parameters.
pub fn media(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    raw.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

pub fn declared(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "That is larger than this computer accepts.",
    )
}

impl Input {
    pub fn new(
        headers: &HeaderMap,
        body: Body,
        max: u64,
        idle: Duration,
    ) -> Result<Self, ApiError> {
        if declared(headers).is_some_and(|n| n > max) {
            return Err(too_large());
        }
        Ok(Self {
            stream: body.into_data_stream(),
            left: max,
            idle,
        })
    }

    pub async fn chunk(&mut self) -> Result<Option<Bytes>, ApiError> {
        let next = timeout(self.idle, self.stream.next())
            .await
            .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "The upload stalled."))?;
        let Some(chunk) = next else { return Ok(None) };
        let chunk =
            chunk.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "The upload was cut off."))?;
        self.left = self
            .left
            .checked_sub(chunk.len() as u64)
            .ok_or_else(too_large)?;
        Ok(Some(chunk))
    }

    /// The whole body. A phone that sends a little now and then must not keep its place forever.
    pub async fn all(mut self) -> Result<Vec<u8>, ApiError> {
        let longest = self.idle * PATIENCE;
        let read = async {
            let mut data = Vec::new();
            while let Some(chunk) = self.chunk().await? {
                data.extend_from_slice(&chunk);
            }
            Ok(data)
        };
        timeout(longest, read)
            .await
            .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "The request took too long."))?
    }

    /// For small bodies, which must arrive within one idle period as a whole.
    pub async fn json<T: DeserializeOwned>(self) -> Result<T, ApiError> {
        let idle = self.idle;
        let data = timeout(idle, self.all()).await.map_err(|_| {
            ApiError::new(StatusCode::REQUEST_TIMEOUT, "The request took too long.")
        })??;
        serde_json::from_slice(&data).map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "The request body is not the expected JSON.",
            )
        })
    }
}
