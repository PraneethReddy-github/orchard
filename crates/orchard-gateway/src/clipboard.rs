use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::api::{ApiError, Shared, detached};
use crate::backend::{Clip, Device, ImageFormat, Scope};
use crate::input::{Input, media};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wrapped {
    text: Option<String>,
    url: Option<String>,
}

fn bad(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

fn image(data: &[u8]) -> Option<ImageFormat> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if data.get(4..12).is_some_and(|b| b.starts_with(b"ftyp")) {
        Some(ImageFormat::Heic)
    } else {
        None
    }
}

fn text(data: Vec<u8>) -> Result<String, ApiError> {
    let text = String::from_utf8(data).map_err(|_| bad("The text is not valid UTF-8."))?;
    if text.is_empty() {
        return Err(bad("There is no text to copy."));
    }
    Ok(text)
}

/// Only web links: anything else (javascript:, file:, ...) could do harm when it is opened.
pub fn is_link(value: &str) -> bool {
    let rest = ["http://", "https://"].iter().find_map(|scheme| {
        let head = value.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme)
            .then(|| &value[scheme.len()..])
    });
    rest.is_some_and(|rest| {
        let place = rest.split(['/', '?', '#']).next().unwrap_or_default();
        // A name before the place makes a link look like it leads somewhere else.
        !place.is_empty()
            && !place.contains(['@', '\\'])
            && !rest.chars().any(|c| c.is_control() || c.is_whitespace())
    })
}

pub fn link(value: String) -> Result<String, ApiError> {
    let value = value.trim();
    if is_link(value) {
        Ok(value.to_owned())
    } else {
        Err(bad("Only http and https links are accepted."))
    }
}

pub fn request_id(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    let Some(value) = headers.get("x-request-id") else {
        return Ok(None);
    };
    match value.to_str() {
        Ok(id) if (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic()) => {
            Ok(Some(id))
        }
        _ => Err(bad(
            "X-Request-Id must be 1 to 128 visible ASCII characters.",
        )),
    }
}

pub async fn post(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    headers: HeaderMap,
    body: Body,
) -> Result<axum::Json<Value>, ApiError> {
    device.require(Scope::ClipboardSend)?;
    let kind = media(&headers);
    let limits = &shared.limits;
    let max = match kind.as_str() {
        "text/plain" => limits.text,
        "application/json" => limits.text,
        "image/png" | "image/jpeg" | "image/heic" => limits.image,
        _ => {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Send text/plain, application/json, image/png, image/jpeg or image/heic.",
            ));
        }
    };
    let id = request_id(&headers)?.map(str::to_owned);
    let input = Input::new(&headers, body, max, limits.idle)?;
    let idle = limits.idle;
    let device_id = device.id.clone();
    // It runs on its own task, so a phone that disconnects cannot stop it half way.
    let work_shared = shared.clone();
    let work = async move {
        let shared = work_shared;
        // Held until the clipboard has the image, so that only a few are in memory at once.
        let _buffer = if kind.starts_with("image/") {
            let buffer = timeout(idle, shared.images.acquire()).await;
            let buffer = buffer.map_err(|_| {
                ApiError::new(
                    StatusCode::REQUEST_TIMEOUT,
                    "The computer is busy receiving other images.",
                )
            })?;
            Some(buffer.map_err(|_| ApiError::internal())?)
        } else {
            None
        };
        let clip = match kind.as_str() {
            "text/plain" => Clip::Text(text(input.all().await?)?),
            "application/json" => match input.json::<Wrapped>().await? {
                Wrapped {
                    text: Some(t),
                    url: None,
                } => Clip::Text(text(t.into_bytes())?),
                Wrapped {
                    text: None,
                    url: Some(u),
                } => Clip::Url(link(u)?),
                _ => return Err(bad("Send either text or url.")),
            },
            _ => {
                let data = input.all().await?;
                let format =
                    image(&data).ok_or_else(|| bad("The image is not what its type says."))?;
                if format.content_type() != kind {
                    return Err(bad("The image is not what its type says."));
                }
                Clip::Image {
                    format,
                    data: data.into(),
                }
            }
        };
        let (what, size) = match &clip {
            Clip::Text(t) => ("text", t.len()),
            Clip::Url(u) => ("url", u.len()),
            Clip::Image { data, .. } => ("image", data.len()),
        };
        shared.backend.clipboard_in(&device, clip).await?;
        Ok(json!({ "received": what, "bytes": size }))
    };
    let answer = match id {
        Some(id) => shared.replays.once(&device_id, &id, work).await?,
        None => detached(work).await??,
    };
    Ok(axum::Json(answer))
}

/// How the answer should look. Only Shortcuts asks for anything special.
#[derive(Deserialize)]
pub struct Wanted {
    #[serde(rename = "as")]
    pub form: Option<String>,
}

pub async fn get(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Query(wanted): Query<Wanted>,
) -> Result<Response, ApiError> {
    device.require(Scope::ClipboardGet)?;
    let clip = shared.backend.clipboard_out(&device).await?;
    let Some(clip) = clip else {
        if wanted.form.is_some() {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "The clipboard is empty.",
            ));
        }
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    // Shortcuts sees neither the status nor the headers of an answer, and must not take an error
    // message for the clipboard. In this form both have names of their own.
    if wanted.form.as_deref() == Some("json") {
        let answer = match clip {
            Clip::Text(text) => json!({ "text": text }),
            Clip::Url(url) => json!({ "text": url }),
            Clip::Image { data, .. } => json!({ "image": STANDARD.encode(&data) }),
        };
        return Ok(axum::Json(answer).into_response());
    }
    let (kind, body) = match clip {
        Clip::Text(t) | Clip::Url(t) => ("text/plain; charset=utf-8", Body::from(t)),
        Clip::Image { format, data } => (format.content_type(), Body::from(data)),
    };
    let mut response = body.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    Ok(response)
}
