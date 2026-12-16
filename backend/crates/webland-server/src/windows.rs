//! The windows over plain HTTP, for pages that are not the desktop: a list of
//! the windows to link to, closing one, and opening another browser window.
//!
//! Behind the same login as everything else, and only the compositor acts on
//! them: closing asks the client to close, as the desktop's own close button
//! does, and opening starts `WEBLAND_SPAWN` with `--new-window` and the
//! address as plain arguments, never through a shell.

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::mpsc;
use webland_compositor::FromViewer;
use webland_core::SurfaceId;

use crate::auth::Identity;

/// The longest address passed on to the browser.
const MAX_URL: usize = 2048;

/// One window, as `GET /api/windows` lists it.
#[derive(serde::Serialize)]
struct Window {
    id: u64,
    title: String,
    app_id: String,
    width: u32,
    height: u32,
    /// Who is looking at it.
    viewers: Vec<String>,
}

/// What `POST /api/windows/new` takes.
#[derive(serde::Deserialize)]
pub struct NewWindow {
    url: Option<String>,
}

/// `GET /api/windows`: the desktop's windows, without menus or panels.
pub async fn list() -> Response {
    let windows: Vec<Window> = webland_compositor::windows()
        .into_iter()
        .map(|w| Window {
            id: w.id,
            title: w.title,
            app_id: w.app_id,
            width: w.width,
            height: w.height,
            viewers: w.viewers,
        })
        .collect();
    ([(header::CACHE_CONTROL, "no-store")], Json(windows)).into_response()
}

/// `POST /api/windows/{id}/close`: ask that window to close.
pub async fn close(
    Path(id): Path<u64>,
    Extension(identity): Extension<Identity>,
    State(client): State<mpsc::UnboundedSender<FromViewer>>,
) -> Response {
    let Some(window) = webland_compositor::windows()
        .into_iter()
        .find(|w| w.id == id)
    else {
        return error(StatusCode::NOT_FOUND, "no such window");
    };
    tracing::info!(user = %identity.key, id, title = %window.title, "closing a window on request");
    if let Some(audit) = crate::audit::audit() {
        audit.asked_close(&identity, false, id, "api");
    }
    if client.send(FromViewer::Close(SurfaceId(id))).is_err() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the desktop is not running",
        );
    }
    ok(StatusCode::OK)
}

/// `POST /api/windows/new`: another browser window, on `url` if given, which
/// has to be an `http` or `https` address.
pub async fn open(
    Extension(identity): Extension<Identity>,
    State(client): State<mpsc::UnboundedSender<FromViewer>>,
    Json(request): Json<NewWindow>,
) -> Response {
    let url = match request.url.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(url) if web_address(url) => Some(url.to_owned()),
        Some(_) => return error(StatusCode::BAD_REQUEST, "only an http(s) address opens"),
    };
    tracing::info!(user = %identity.key, ?url, "opening a browser window on request");
    if let Some(audit) = crate::audit::audit() {
        audit.asked_open(&identity, false, "api");
    }
    if client.send(FromViewer::Open(url)).is_err() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the desktop is not running",
        );
    }
    ok(StatusCode::ACCEPTED)
}

/// An address the browser opens as a page and cannot take for anything else:
/// `http` or `https`, nothing a terminal or a log line would read twice, and
/// not so long it is something other than an address.
fn web_address(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url.len() <= MAX_URL
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn ok(status: StatusCode) -> Response {
    (status, Json(OkBody { ok: true })).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(ErrorBody { error: message })).into_response()
}

#[derive(serde::Serialize)]
struct OkBody {
    ok: bool,
}

#[derive(serde::Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
}

#[cfg(test)]
mod tests {
    use super::web_address;

    #[test]
    fn only_web_addresses_open() {
        assert!(web_address("https://www.google.com/recaptcha/api2/demo"));
        assert!(web_address("HTTP://example.org"));
        for refused in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "chrome://settings",
            "--remote-debugging-port=9222",
            "https://example.org/a b",
            "https://example.org/\nnext",
            "http:/missing",
        ] {
            assert!(!web_address(refused), "{refused}");
        }
        assert!(!web_address(&format!(
            "https://{}",
            "a".repeat(super::MAX_URL)
        )));
    }
}
