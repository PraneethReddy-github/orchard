//! Short texts and links in both directions, and a few fixed actions.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{ApiError, Shared, detached};
use crate::backend::{Action, Device, NoteKind, Scope};
use crate::clipboard::{link, request_id};
use crate::error::random;
use crate::input::Input;

const LONGEST_NOTE: usize = 16 * 1024;
const LARGEST: u64 = 64 * 1024;
/// An action that arrives later than this was meant for another moment.
const STALE: Duration = Duration::from_secs(60);
const MOST_TICKETS: usize = 8;

fn bad(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    text: Option<String>,
    url: Option<String>,
    #[serde(default)]
    task: bool,
}

pub async fn add(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::Notes)?;
    let id = request_id(&headers)?.map(str::to_owned);
    let input = Input::new(&headers, body, LARGEST, shared.limits.idle)?;
    let (own, owner) = (shared.clone(), device.id.clone());
    let work = async move {
        let (kind, text) = match input.json::<Written>().await? {
            Written {
                text: Some(text),
                url: None,
                task,
            } => (if task { NoteKind::Task } else { NoteKind::Text }, text),
            Written {
                text: None,
                url: Some(url),
                task: false,
            } => (NoteKind::Link, link(url)?),
            _ => return Err(bad("Send either text or url.")),
        };
        if text.trim().is_empty() {
            return Err(bad("There is no text."));
        }
        if text.len() > LONGEST_NOTE {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "The text is too long. Send it as a file.",
            ));
        }
        own.backend.note_in(&device, kind, text).await?;
        Ok(json!({ "received": true }))
    };
    let answer = match id {
        Some(id) => {
            shared
                .replays
                .once(&owner, &format!("note {id}"), work)
                .await?
        }
        None => detached(work).await??,
    };
    Ok(Json(answer))
}

/// They stay until the phone says that it has them, so an answer that got lost loses nothing.
pub async fn list(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::Notes)?;
    let notes = shared.backend.notes_out(&device).await?;
    let items: Vec<_> = notes
        .into_iter()
        .map(|note| json!({ "id": note.id, "kind": note.kind, "text": note.text }))
        .collect();
    Ok(Json(json!({ "count": items.len(), "items": items })))
}

pub async fn done(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Path(note): Path<String>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::Notes)?;
    detached(async move { shared.backend.note_taken(&device, &note).await }).await??;
    Ok(Json(json!({ "done": true })))
}

/// Each lets one action through, once and soon. That way neither a repeated nor a late request
/// does anything, whatever the clock of the phone says.
#[derive(Default)]
pub struct Tickets(Mutex<Vec<(String, String, Instant)>>);

impl Tickets {
    fn give(&self, device: &str) -> Result<String, ApiError> {
        let ticket = URL_SAFE_NO_PAD.encode(random::<16>().map_err(|_| ApiError::internal())?);
        let mut given = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        given.retain(|(_, _, at)| at.elapsed() < STALE);
        let mine = given.iter().filter(|(owner, _, _)| owner == device).count();
        if mine >= MOST_TICKETS
            && let Some(oldest) = given.iter().position(|(owner, _, _)| owner == device)
        {
            given.remove(oldest);
        }
        given.push((device.to_owned(), ticket.clone(), Instant::now()));
        Ok(ticket)
    }

    fn take(&self, device: &str, ticket: &str) -> bool {
        let mut given = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let found = given
            .iter()
            .position(|(owner, own, _)| owner == device && own == ticket);
        found.is_some_and(|at| given.remove(at).2.elapsed() < STALE)
    }
}

pub async fn ticket(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::Control)?;
    Ok(Json(json!({ "ticket": shared.tickets.give(&device.id)? })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    action: Action,
    ticket: String,
}

/// Does one of a few fixed things. Nothing in the request becomes a command.
pub async fn control(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::Control)?;
    let input = Input::new(&headers, body, 1024, shared.limits.idle)?;
    let Asked { action, ticket } = input
        .json()
        .await
        .map_err(|_| bad("There is no such action, or its ticket is missing."))?;
    if !shared.tickets.take(&device.id, &ticket) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "This came too late or twice. Start the shortcut again.",
        ));
    }
    let said = detached(async move { shared.backend.control(&device, action).await }).await??;
    Ok(Json(json!({ "result": said })))
}

pub async fn resources(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::Status)?;
    let resources = shared.backend.resources(&device).await?;
    let text = resources.join("\n");
    Ok(Json(json!({ "text": text, "lines": resources })))
}
