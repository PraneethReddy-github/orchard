//! Remembers answers by request id, so a repeated request is not carried out twice.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;

use crate::api::{ApiError, detached};

const KEEP: Duration = Duration::from_secs(600);
/// Remembered and running requests of one device. Other devices never take room from it.
const PER_DEVICE: usize = 32;

type Cell = Arc<tokio::sync::Mutex<Option<Value>>>;
type Started = OwnedMutexGuard<Option<Value>>;

#[derive(Default)]
pub struct Replays {
    cells: Mutex<HashMap<(String, String), (Instant, Cell)>>,
}

impl Replays {
    /// Runs `work` unless this device already finished a request with this id. Failures are not kept.
    /// The work goes on if the caller goes away, so its answer is remembered either way.
    pub async fn once<F>(&self, device: &str, id: &str, work: F) -> Result<Value, ApiError>
    where
        F: Future<Output = Result<Value, ApiError>> + Send + 'static,
    {
        let (cell, started) = self.cell(device, id)?;
        detached(async move {
            let mut done = match started {
                Some(guard) => guard,
                None => cell.lock_owned().await,
            };
            if let Some(answer) = done.as_ref() {
                return Ok(answer.clone());
            }
            let answer = work.await?;
            *done = Some(answer.clone());
            Ok(answer)
        })
        .await?
    }

    /// The cell of a new request comes already locked, so nobody can evict it before it runs.
    fn cell(&self, device: &str, id: &str) -> Result<(Cell, Option<Started>), ApiError> {
        let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (device.to_owned(), id.to_owned());
        if let Some((_, cell)) = cells.get(&key) {
            return Ok((cell.clone(), None));
        }
        let idle = |cell: &Cell| cell.try_lock().is_ok();
        cells.retain(|_, (at, cell)| at.elapsed() < KEEP || !idle(cell));
        let mine = cells.keys().filter(|(owner, _)| owner == device).count();
        if mine >= PER_DEVICE {
            let oldest = cells
                .iter()
                .filter(|((owner, _), (_, cell))| owner == device && idle(cell))
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                return Err(ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many requests are running at once.",
                ));
            };
            cells.remove(&oldest);
        }
        let cell = Cell::default();
        let started = cell.clone().try_lock_owned().ok();
        cells.insert(key, (Instant::now(), cell.clone()));
        Ok((cell, started))
    }
}
