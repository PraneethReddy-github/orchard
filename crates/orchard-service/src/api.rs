//! Lets programs on this computer ask over HTTP. It is off until somebody switches it on, can
//! only be reached from this computer, and answers nobody without a token.

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use orchard_core::extend::API;
use orchard_core::protocol::Failure;
use serde_json::{Value, json};

use crate::extend::Extend;

#[derive(Clone)]
struct Shared {
    extend: Arc<Extend>,
    port: u16,
}

pub fn router(extend: Arc<Extend>, port: u16) -> Router {
    let shared = Shared { extend, port };
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/devices", get(devices))
        .route("/v1/imports", get(imports))
        .route("/v1/backups", get(backups))
        .route("/v1/rules", get(rules))
        .route("/v1/rules/{id}/run", post(run_rule))
        .fallback(async || refused(StatusCode::NOT_FOUND, "There is nothing here."))
        .method_not_allowed_fallback(async || {
            refused(StatusCode::METHOD_NOT_ALLOWED, "Not like this.")
        })
        .layer(from_fn_with_state(shared.clone(), guard))
        .with_state(shared)
}

fn refused(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Every request needs a token. A web page that somebody has open cannot get here: browsers send
/// its origin, and a name that leads here shows in the host.
async fn guard(State(shared): State<Shared>, request: Request, next: Next) -> Response {
    // A connection from before it was switched off or moved can still be open.
    if !shared.extend.answers_on(shared.port) {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "This is switched off.");
    }
    let headers = request.headers();
    let host = text(headers, header::HOST).unwrap_or_default();
    let is_here = ["127.0.0.1", "localhost"]
        .iter()
        .any(|name| host == format!("{name}:{}", shared.port));
    if !is_here || headers.contains_key(header::ORIGIN) {
        return refused(StatusCode::FORBIDDEN, "Only for programs on this computer.");
    }
    let token = text(headers, header::AUTHORIZATION).and_then(|t| t.strip_prefix("Bearer "));
    let Some(can_act) = token.and_then(|token| shared.extend.may_act(token)) else {
        return refused(StatusCode::UNAUTHORIZED, "This needs a valid token.");
    };
    if request.method() != axum::http::Method::GET && !can_act {
        return refused(StatusCode::FORBIDDEN, "This token may only read.");
    }
    let mut answer = next.run(request).await;
    let headers = answer.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    answer
}

fn text(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

async fn status() -> Json<Value> {
    Json(json!({ "api": API, "version": env!("CARGO_PKG_VERSION") }))
}

async fn devices(State(shared): State<Shared>) -> Json<Value> {
    let snapshot = shared.extend.snapshot();
    let list = snapshot.connected.iter().map(|device| {
        let facts = device.facts.as_ref();
        json!({
            "id": device.masked_id,
            "trust": device.trust,
            "name": facts.map(|f| &f.name),
            "model": facts.map(|f| &f.product_type),
            "os_version": facts.map(|f| &f.os_version),
            "battery": facts.map(|f| &f.battery),
            "capacity_bytes": facts.map(|f| &f.capacity_bytes),
            "free_bytes": facts.map(|f| &f.free_bytes),
        })
    });
    Json(json!({ "devices": list.collect::<Vec<_>>() }))
}

async fn imports(State(shared): State<Shared>) -> Json<Value> {
    let snapshot = shared.extend.snapshot();
    let list = snapshot.imports.jobs.iter().map(|job| {
        json!({
            "id": job.id,
            "archive": job.archive,
            "state": job.state,
            "waiting_for": job.waiting_for,
            "created": job.created,
            "finished": job.finished,
            "files": job.files,
            "bytes": job.bytes,
            "settled_files": job.settled_files,
            "settled_bytes": job.settled_bytes,
            "imported": job.imported,
            "already_present": job.already_present,
            "skipped": job.skipped,
            "failed": job.failed,
        })
    });
    Json(json!({ "imports": list.collect::<Vec<_>>() }))
}

async fn backups(State(shared): State<Shared>) -> Json<Value> {
    let snapshot = shared.extend.snapshot();
    let list = snapshot.backups.made.iter().map(|backup| {
        json!({
            "id": backup.id,
            "device": backup.device,
            "started": backup.started,
            "finished": backup.finished,
            "encrypted": backup.encrypted,
            "files": backup.files,
            "bytes": backup.bytes,
        })
    });
    Json(json!({ "backups": list.collect::<Vec<_>>() }))
}

async fn rules(State(shared): State<Shared>) -> Json<Value> {
    let rules = shared.extend.snapshot().rules;
    let list = rules.rules.iter().map(|rule| {
        let last = rules.runs.iter().find(|run| run.rule == rule.id);
        json!({
            "id": rule.id,
            "name": rule.name,
            "on": rule.on,
            "last": last.map(|run| json!({
                "state": run.state, "began": run.began, "ended": run.ended,
            })),
        })
    });
    Json(json!({ "rules": list.collect::<Vec<_>>() }))
}

/// Rules are what the person already decided. Nothing in the request can change what they do.
async fn run_rule(State(shared): State<Shared>, Path(id): Path<String>) -> Response {
    let began = tokio::task::spawn_blocking(move || shared.extend.run_rule(&id)).await;
    match began {
        Ok(Ok(())) => (StatusCode::ACCEPTED, Json(json!({ "began": true }))).into_response(),
        Ok(Err(Failure { message, .. })) => refused(StatusCode::CONFLICT, &message),
        Err(_) => refused(StatusCode::INTERNAL_SERVER_ERROR, "It could not begin."),
    }
}
