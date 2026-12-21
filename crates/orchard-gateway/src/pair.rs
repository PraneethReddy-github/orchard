use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::api::{ApiError, Peer, Shared, detached};
use crate::backend::TokenHash;
use crate::error::random;
use crate::input::{Input, media};
use crate::names::label;

#[derive(Deserialize)]
struct Request {
    code: String,
    name: String,
}

pub async fn pair(
    State(shared): State<Arc<Shared>>,
    Extension(Peer(peer)): Extension<Peer>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    if shared.addresses.blocked(peer.ip()) {
        return Err(ApiError::too_many_attempts());
    }
    if media(&headers) != "application/json" {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Send the request as application/json.",
        ));
    }
    let request: Request = Input::new(&headers, body, shared.limits.json, shared.limits.idle)?
        .json()
        .await?;
    // The same answer for a wrong, an expired and a missing code.
    if !shared.pairing.redeem(&request.code) {
        shared.addresses.fail(peer.ip());
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "The pairing code is not valid.",
        ));
    }
    let name = label(&request.name, "iPhone");
    let scopes = match timeout(
        shared.limits.pairing_wait,
        shared.backend.approve_pairing(&name, peer.ip()),
    )
    .await
    {
        Err(_) => {
            return Err(ApiError::new(
                StatusCode::REQUEST_TIMEOUT,
                "Nobody answered at the computer in time.",
            ));
        }
        Ok(answer) => answer?.ok_or_else(|| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "The person at the computer declined.",
            )
        })?,
    };
    let token = URL_SAFE_NO_PAD.encode(random::<32>().map_err(|_| ApiError::internal())?);
    // Not cancelled by a disconnect, so a device is never half stored.
    let backend = shared.backend.clone();
    let hash = TokenHash::of(&token);
    let device = detached(async move { backend.enroll(&name, &hash, &scopes).await }).await??;
    Ok(Json(json!({ "device": device.id, "token": token })))
}
