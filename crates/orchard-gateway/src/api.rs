//! Routing, authentication and logging shared by every route.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use futures::{FutureExt, Stream, StreamExt};
use serde_json::json;
use tokio::sync::Semaphore;

use crate::backend::{Backend, BackendError, Device, Scope, TokenHash};
use crate::config::Limits;
use crate::handoff::{self, Tickets};
use crate::limiter::Addresses;
use crate::pairing::Pairing;
use crate::replay::Replays;
use crate::{clipboard, files, pair};

/// Everything a request handler can reach.
pub struct Shared {
    pub backend: Arc<dyn Backend>,
    pub pairing: Pairing,
    pub limits: Limits,
    pub addresses: Arc<Addresses>,
    pub replays: Replays,
    pub tickets: Tickets,
    /// Image bodies being held in memory, across all requests.
    pub images: Semaphore,
}

#[derive(Clone, Copy)]
pub struct Peer(pub SocketAddr);

/// Marks a response with the device it was for, so that the log can name it.
#[derive(Clone)]
struct Who(String);

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "This phone is not paired with the computer. Pair it again.",
        )
    }

    pub fn too_many_attempts() -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many failed attempts. Wait a minute.",
        )
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The computer ran into a problem.",
        )
    }
}

impl From<BackendError> for ApiError {
    fn from(error: BackendError) -> Self {
        match error {
            BackendError::NotFound => Self::new(StatusCode::NOT_FOUND, "There is nothing here."),
            BackendError::Refused(message) => Self::new(StatusCode::CONFLICT, message),
            BackendError::Failed => Self::internal(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(json!({ "message": self.message }))).into_response();
        let headers = response.headers_mut();
        match self.status {
            StatusCode::UNAUTHORIZED => {
                headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            StatusCode::TOO_MANY_REQUESTS => {
                headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            }
            _ => {}
        }
        response
    }
}

impl Device {
    pub fn require(&self, scope: Scope) -> Result<(), ApiError> {
        if self.scopes.contains(&scope) {
            return Ok(());
        }
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "This phone is not allowed to do that.",
        ))
    }
}

/// Runs `work` on its own task and waits for it. If the phone disconnects meanwhile the work is
/// still finished instead of being dropped half way.
pub async fn detached<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work).await.map_err(|_| ApiError::internal())
}

pub fn router(shared: Arc<Shared>) -> Router {
    let signed_in = Router::new()
        .route("/v1/hello", get(hello))
        .route("/v1/clipboard", get(clipboard::get).post(clipboard::post))
        .route("/v1/offers", post(files::offer))
        .route("/v1/offers/{offer}", get(files::offer_state))
        .route("/v1/offers/{offer}/files/{index}", put(files::upload))
        .route("/v1/outbox", get(files::outbox))
        .route(
            "/v1/outbox/{item}",
            get(files::download).delete(files::decline),
        )
        .route("/v1/outbox/{item}/saved", post(files::saved))
        .route("/v1/notes", get(handoff::list).post(handoff::add))
        .route("/v1/notes/{note}/done", post(handoff::done))
        .route("/v1/control", get(handoff::ticket).post(handoff::control))
        .route("/v1/status", get(handoff::resources))
        .route_layer(from_fn_with_state(shared.clone(), authenticate));
    Router::new()
        .route("/v1/pair", post(pair::pair))
        .merge(signed_in)
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "There is nothing here.") })
        .method_not_allowed_fallback(|| async {
            ApiError::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "That method is not supported here.",
            )
        })
        .layer(from_fn(log))
        .with_state(shared)
}

async fn hello(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
) -> Json<serde_json::Value> {
    Json(json!({
        "computer": shared.backend.computer_name(),
        "api": 1,
        "device": device.id,
        "scopes": device.scopes,
    }))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && token.len() <= 128).then_some(token.trim())
}

async fn authenticate(
    State(shared): State<Arc<Shared>>,
    Extension(Peer(peer)): Extension<Peer>,
    mut request: Request,
    next: Next,
) -> Response {
    let device = match bearer(request.headers()) {
        Some(token) => shared.backend.device(&TokenHash::of(token)).await,
        None => None,
    };
    // A valid token always passes. Only guessing is limited.
    let Some(device) = device else {
        if shared.addresses.blocked(peer.ip()) {
            return ApiError::too_many_attempts().into_response();
        }
        shared.addresses.fail(peer.ip());
        return ApiError::unauthorized().into_response();
    };
    let id = device.id.clone();
    request.extensions_mut().insert(device);
    let backend = shared.backend.clone();
    let watched = id.clone();
    let mut revoked = Box::pin(async move { backend.revoked(&watched).await });
    let mut response = tokio::select! {
        biased;
        () = &mut revoked => return ApiError::unauthorized().into_response(),
        response = next.run(request) => response,
    };
    response.extensions_mut().insert(Who(id));
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, Body::from_stream(until(body, revoked)))
}

/// Ends a response body with an error as soon as `gone` completes.
fn until(
    body: Body,
    gone: Pin<Box<impl Future<Output = ()> + Send + 'static>>,
) -> impl Stream<Item = std::io::Result<axum::body::Bytes>> {
    let mut data = body.into_data_stream();
    let mut gone = FutureExt::fuse(gone);
    let mut cut = false;
    futures::stream::poll_fn(move |cx: &mut Context<'_>| {
        if cut {
            return Poll::Ready(None);
        }
        if Pin::new(&mut gone).poll(cx).is_ready() {
            cut = true;
            return Poll::Ready(Some(Err(std::io::Error::other("the device was revoked"))));
        }
        data.poll_next_unpin(cx)
            .map(|item| item.map(|r| r.map_err(std::io::Error::other)))
    })
}

const NO_SNIFF: (HeaderName, HeaderValue) = (
    header::X_CONTENT_TYPE_OPTIONS,
    HeaderValue::from_static("nosniff"),
);

/// Logs only what is never private: the route, the outcome, the device and the time taken.
async fn log(matched: Option<MatchedPath>, request: Request, next: Next) -> Response {
    let started = Instant::now();
    let route = matched.map_or_else(|| "unmatched".to_owned(), |m| m.as_str().to_owned());
    // GET handlers have effects, so HEAD must not reach them.
    let mut response = if request.method() == Method::HEAD {
        ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "That method is not supported here.",
        )
        .into_response()
    } else {
        next.run(request).await
    };
    // Extractor rejections are plain text. Callers get JSON only.
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"application/json"));
    if (response.status().is_client_error() || response.status().is_server_error()) && !json {
        let message = "The request could not be handled.";
        response = ApiError::new(response.status(), message).into_response();
    }
    let headers = response.headers_mut();
    headers.insert(NO_SNIFF.0, NO_SNIFF.1);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let device = response
        .extensions()
        .get::<Who>()
        .map_or("-", |who| who.0.as_str());
    tracing::info!(
        route,
        status = response.status().as_u16(),
        device,
        ms = started.elapsed().as_millis() as u64,
        "request"
    );
    response
}
