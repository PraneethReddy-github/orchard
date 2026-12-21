use std::collections::HashSet;
use std::sync::Arc;

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::{Stream, StreamExt};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::task::Poll;
use tokio::io::AsyncRead;
use tokio_util::io::ReaderStream;

use crate::api::{ApiError, Shared, detached};
use crate::backend::{Device, OfferFile, OutboxItem, Scope, Upload};
use crate::clipboard::Wanted;
use crate::input::{Input, declared};
use crate::names::safe_name;

const MAX_FILES: usize = 1000;

#[derive(Deserialize)]
struct Offer {
    #[serde(default)]
    files: Vec<Announced>,
    /// The same as a text with a name in each line, which is easier to make in Shortcuts.
    names: Option<String>,
}

#[derive(Deserialize)]
struct Announced {
    name: String,
    #[serde(default, deserialize_with = "bytes_if_known")]
    size: Option<u64>,
}

/// Shortcuts gives sizes as numbers or as text for people, such as "1.2 MB". Only a plain number
/// is of use, and everything else counts as unknown.
fn bytes_if_known<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    let value = Value::deserialize(input)?;
    let text = value.as_str().and_then(|text| text.trim().parse().ok());
    Ok(value.as_u64().or(text))
}

/// Shortcuts has names with and without their extension, so a recipe can end up adding it twice.
fn single_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((rest, last)) if !last.is_empty() => match rest.rsplit_once('.') {
            Some((_, before)) if before.eq_ignore_ascii_case(last) => rest,
            _ => name,
        },
        _ => name,
    }
}

/// Photos can share a name. The later ones get a number.
fn different(name: String, taken: &mut HashSet<String>) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name.as_str(), ""),
    };
    let numbered = (2..).map(|n| format!("{stem} ({n}){extension}"));
    std::iter::once(name.clone())
        .chain(numbered)
        .find(|name| taken.insert(name.to_lowercase()))
        .unwrap_or_default()
}

/// Ids come from the backend and are plain words. Anything else cannot exist, so it is not found.
fn id(raw: &str) -> Result<&str, ApiError> {
    if (1..=64).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Ok(raw);
    }
    Err(ApiError::new(
        StatusCode::NOT_FOUND,
        "There is nothing here.",
    ))
}

pub async fn offer(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::FilesSend)?;
    let Offer { mut files, names } =
        Input::new(&headers, body, shared.limits.json, shared.limits.idle)?
            .json()
            .await?;
    let named = names.iter().flat_map(|names| names.lines());
    files.extend(named.map(|name| Announced {
        name: name.into(),
        size: None,
    }));
    if files.is_empty() || files.len() > MAX_FILES {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "An offer needs 1 to 1000 files.",
        ));
    }
    if files.iter().any(|f| f.size > Some(shared.limits.file)) {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "A file is larger than this computer accepts.",
        ));
    }
    let mut total = 0u64;
    let mut names = HashSet::new();
    let mut list = Vec::new();
    for file in files {
        total = total
            .checked_add(file.size.unwrap_or(0))
            .filter(|&total| total <= shared.limits.offer)
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "The offer is larger than this computer accepts.",
                )
            })?;
        let name = different(safe_name(single_extension(&file.name)), &mut names);
        list.push(OfferFile {
            name,
            size: file.size,
        });
    }
    let files = list;
    let (offer, state) = shared.backend.offer(&device, files).await?;
    Ok(Json(json!({ "offer": offer, "state": state })))
}

pub async fn offer_state(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Path(offer): Path<String>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::FilesSend)?;
    let offer = id(&offer)?;
    let state = shared.backend.offer_state(&device, offer).await?;
    Ok(Json(json!({ "offer": offer, "state": state })))
}

pub async fn upload(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Path((offer, index)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::FilesSend)?;
    // Counted from 1, like the repeat index in Shortcuts.
    let index = Some(index.as_str())
        .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|digits| digits.parse::<usize>().ok()?.checked_sub(1))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "There is nothing here."))?;
    let Upload::Receive { size, mut sink } = shared
        .backend
        .upload(&device, id(&offer)?, index, declared(&headers))
        .await?
    else {
        // Read and drop the body, or the phone sees a broken connection instead of the answer.
        let mut input = Input::new(&headers, body, shared.limits.file, shared.limits.idle)?;
        while input.chunk().await?.is_some() {}
        return Ok(Json(json!({ "state": "done" })));
    };
    let wrong = |n: u64| size.is_some_and(|size| size != n);
    if declared(&headers).is_some_and(wrong) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "The upload does not have the size that was offered.",
        ));
    }
    let most = size.unwrap_or(shared.limits.file);
    let mut input = Input::new(&headers, body, most, shared.limits.idle)?;
    let mut received = 0;
    while let Some(chunk) = input.chunk().await? {
        received += chunk.len() as u64;
        sink.write(chunk).await?;
    }
    if wrong(received) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "The upload is shorter than what was offered.",
        ));
    }
    // Not cancelled by a disconnect, so a file is either whole or not there.
    detached(sink.finish()).await??;
    Ok(Json(json!({ "state": "done" })))
}

pub async fn outbox(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::FilesGet)?;
    let items = shared.backend.outbox(&device).await?;
    let list: Vec<Value> = items
        .into_iter()
        .map(
            |OutboxItem {
                 id,
                 name,
                 size,
                 content_type,
             }| {
                json!({ "item": id, "name": safe_name(&name), "size": size, "type": content_type })
            },
        )
        .collect();
    Ok(Json(json!({ "items": list })))
}

/// Never something a browser would render.
fn content_type(declared: &str) -> HeaderValue {
    let plain = declared
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let risky = matches!(
        plain.as_str(),
        "text/html" | "application/xhtml+xml" | "image/svg+xml"
    );
    HeaderValue::from_str(declared)
        .ok()
        .filter(|_| !risky && plain.contains('/'))
        .unwrap_or_else(|| HeaderValue::from_static("application/octet-stream"))
}

fn disposition(name: &str) -> HeaderValue {
    let name = safe_name(name);
    let plain: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    HeaderValue::from_str(&format!(
        "attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// The body must be exactly `size` bytes. Anything else ends the connection with an error, because
/// the phone would otherwise store a file that is cut short or cut off.
fn exact(
    body: Box<dyn AsyncRead + Send + Unpin>,
    size: u64,
) -> impl Stream<Item = std::io::Result<Bytes>> {
    let mut chunks = ReaderStream::with_capacity(body, 64 * 1024);
    let mut sent = 0u64;
    let mut ended = false;
    futures::stream::poll_fn(move |cx| {
        if ended {
            return Poll::Ready(None);
        }
        let message = match chunks.poll_next_unpin(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                sent += chunk.len() as u64;
                if sent <= size {
                    return Poll::Ready(Some(Ok(chunk)));
                }
                "The file is larger than announced."
            }
            Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
            Poll::Ready(None) if sent == size => return Poll::Ready(None),
            Poll::Ready(None) => "The file is smaller than announced.",
            Poll::Pending => return Poll::Pending,
        };
        ended = true;
        Poll::Ready(Some(Err(std::io::Error::other(message))))
    })
}

/// Shortcuts would save an error message as if it were the file. A connection that breaks is an
/// error that it understands.
fn cut_off(error: ApiError) -> Response {
    let (mut parts, _) = error.into_response().into_parts();
    parts.headers.insert(header::CONTENT_LENGTH, 1.into());
    let nothing = std::io::Error::other("there is no file");
    let body = futures::stream::once(async { Err::<Bytes, _>(nothing) });
    Response::from_parts(parts, Body::from_stream(body))
}

pub async fn download(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Path(item): Path<String>,
    Query(wanted): Query<Wanted>,
) -> Result<Response, ApiError> {
    let found = async {
        device.require(Scope::FilesGet)?;
        let download = shared.backend.download(&device, id(&item)?).await?;
        Ok::<_, ApiError>(download)
    };
    let download = match found.await {
        Ok(download) => download,
        Err(error) if wanted.form.as_deref() == Some("file") => return Ok(cut_off(error)),
        Err(error) => return Err(error),
    };
    let mut response = Body::from_stream(exact(download.body, download.size)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, content_type(&download.content_type));
    headers.insert(header::CONTENT_LENGTH, download.size.into());
    headers.insert(header::CONTENT_DISPOSITION, disposition(&download.name));
    Ok(response)
}

pub async fn saved(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Path(item): Path<String>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::FilesGet)?;
    shared.backend.saved(&device, id(&item)?).await?;
    Ok(Json(json!({ "state": "saved" })))
}

pub async fn decline(
    State(shared): State<Arc<Shared>>,
    Extension(device): Extension<Device>,
    Path(item): Path<String>,
) -> Result<Json<Value>, ApiError> {
    device.require(Scope::FilesGet)?;
    shared.backend.decline(&device, id(&item)?).await?;
    Ok(Json(json!({ "state": "declined" })))
}
