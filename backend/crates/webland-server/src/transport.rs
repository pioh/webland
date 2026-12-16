//! WebSocket transport: the seam between the compositor and the browser.
//!
//! Frames are `webland-protocol` messages, `bincode`-encoded by the shared
//! codec; the exact same `encode`/`decode` the WASM frontend runs. WebSocket
//! is the first transport; nothing here leaks into the message set, so
//! WebTransport can replace it later.
//!
//! Nothing here answers without a login (see [`crate::auth`]).

#![allow(clippy::missing_errors_doc)]

use std::net::SocketAddr;

use axum::Router;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, FromRef, Query, State};
use axum::response::Response;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
#[cfg(test)]
use tokio_tungstenite::tungstenite::Message as WsMessage;
use webland_compositor::FromViewer;
use webland_core::SurfaceId;
use webland_protocol::{ClientMessage, ServerMessage, decode, encode};

use crate::audio;
use crate::auth::Identity;
use crate::notify::Notifications;
use crate::tray::Tray;

// Frames are not paced here. They are paced at the source, by the compositor's
// per-surface `FrameClock`: it withholds `wl_surface.frame` callbacks until the
// browser acks, so a throttled client never draws and no frame is produced.
//
// This used to hold a credit here too and, when out of credit, drop the older
// frame and keep the newest. That is safe only for self-contained images, and
// nothing sent here is one: an H.264 delta frame references the frame before it,
// and even a deflate frame carries just a damage rectangle. Dropping one leaves
// the decoder applying deltas to a reference that never arrived, which looks
// like half-drawn glyphs smeared across the window, and it only happens under
// fast typing, when the credit runs out. Throttling by discarding is only ever
// correct where a whole picture supersedes the last one.

/// Fan-out of compositor frames to every connected browser.
///
/// Cloneable and runtime-free to `emit` from, so the compositor's synchronous
/// render loop can push [`ServerMessage`]s straight into it.
#[derive(Clone, Debug)]
pub struct FrameSink {
    frames: broadcast::Sender<ServerMessage>,
}

impl Default for FrameSink {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSink {
    /// Create a sink with a bounded backlog; a browser that falls further
    /// behind than that is disconnected, and reloads.
    #[must_use]
    pub fn new() -> Self {
        let (frames, _) = broadcast::channel(256);
        Self { frames }
    }

    /// Push a frame to all connected browsers. Cheap when there are none.
    pub fn emit(&self, message: ServerMessage) {
        let _ = self.frames.send(message);
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ServerMessage> {
        self.frames.subscribe()
    }
}

const OUTGOING_CAPACITY: usize = 64;

/// How often a browser's socket is pinged: well inside the hour a reverse
/// proxy waits on a silent upstream before closing it.
const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a browser may sit with its queue full before it is given up on.
///
/// Dropping it the moment the queue filled cost a link that merely hiccupped
/// (a keyframe burst over a slow hop) the whole session. Waiting holds this
/// browser's frames back in the broadcast queue instead. If that overflows too,
/// or the browser stops reading altogether, it is dropped, and its page
/// reloads and starts again from a keyframe.
const STALL: std::time::Duration = std::time::Duration::from_secs(5);

/// Queue a message, waiting up to [`STALL`] for room. `false` once the browser
/// is gone or has stopped reading.
async fn send_or_stall(outgoing: &mpsc::Sender<ServerMessage>, message: ServerMessage) -> bool {
    matches!(
        tokio::time::timeout(STALL, outgoing.send(message)).await,
        Ok(Ok(()))
    )
}

/// A connected browser: push [`ServerMessage`]s out, pull [`ClientMessage`]s in.
///
/// Encoding/decoding and socket I/O run on background tasks; this handle just
/// moves typed messages across channels.
#[derive(Debug)]
pub struct Connection {
    outgoing: mpsc::Sender<ServerMessage>,
    incoming: mpsc::UnboundedReceiver<ClientMessage>,
}

impl Connection {
    /// Queue a message for the browser, waiting for room if it is behind.
    /// Returns `false` once the connection is gone, or has been stalled for
    /// longer than [`STALL`].
    pub async fn send(&self, message: ServerMessage) -> bool {
        send_or_stall(&self.outgoing, message).await
    }

    /// A handle for pushing messages from somewhere other than the frame loop;
    /// the audio capture, which produces on its own thread and at its own pace.
    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<ServerMessage> {
        self.outgoing.clone()
    }

    /// Await the next input from the browser, or `None` once it disconnects.
    pub async fn recv(&mut self) -> Option<ClientMessage> {
        self.incoming.recv().await
    }
}

#[derive(Clone)]
struct AppState {
    sink: FrameSink,
    client: mpsc::UnboundedSender<FromViewer>,
    tray: Option<std::sync::Arc<Tray>>,
    notifications: Option<std::sync::Arc<Notifications>>,
}

impl FromRef<AppState> for FrameSink {
    fn from_ref(state: &AppState) -> Self {
        state.sink.clone()
    }
}

impl FromRef<AppState> for mpsc::UnboundedSender<FromViewer> {
    fn from_ref(state: &AppState) -> Self {
        state.client.clone()
    }
}

/// Who is on the other end of a socket, and what it asked to see.
struct Arrival {
    identity: Identity,
    /// The one window it shows, if it asked for one.
    window: Option<SurfaceId>,
    /// An automated viewer, which follows the people's size.
    agent: bool,
}

impl Arrival {
    /// Log the viewer, and tell the compositor who it is and the one window
    /// it shows if it asked for one, before anything it sends: its sizes and
    /// keys are read by that.
    fn announce(
        self,
        viewer: webland_compositor::Viewer,
        peer: SocketAddr,
        client: &mpsc::UnboundedSender<FromViewer>,
    ) -> Identity {
        let Self {
            identity,
            window,
            agent,
        } = self;
        tracing::info!(%peer, viewer, user = %identity.key, name = %identity.name, ?window, agent, "viewer");
        if let Some(audit) = crate::audit::audit() {
            audit.joined(&identity, window, agent);
        }
        let _ = client.send(FromViewer::Joined {
            viewer,
            name: identity.name.clone(),
            window,
            agent,
        });
        identity
    }
}

/// What a page asks for when it opens the socket.
#[derive(serde::Deserialize)]
struct Opening {
    /// The one window it shows, when it was opened by a link to that window.
    window: Option<u64>,
    /// `agent` for an automated viewer; anything else is a person.
    viewer: Option<String>,
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(identity): Extension<Identity>,
    Query(opening): Query<Opening>,
    State(state): State<AppState>,
) -> Response {
    // Room for a screenshot: a 4K desktop is 33 MB of RGBA before deflate, and
    // a photo wallpaper barely deflates. Axum's default frame is 16 MiB.
    ws.max_frame_size(64 << 20)
        .max_message_size(64 << 20)
        .on_upgrade(move |socket| {
            handle_ws(
                socket,
                peer,
                Arrival {
                    identity,
                    window: opening.window.map(SurfaceId),
                    agent: opening.viewer.as_deref() == Some("agent"),
                },
                state.sink,
                state.client,
                state.tray,
                state.notifications,
            )
        })
}

/// What one page may send in a second. A page sends input, acks and the odd
/// screenshot, far below either; past them it is not a page, and the queues
/// between here and the compositor have no bound of their own.
const MAX_MESSAGES_PER_SECOND: u32 = 4000;
const MAX_BYTES_PER_SECOND: usize = 128 << 20;

#[derive(Default)]
struct Budget {
    since: Option<std::time::Instant>,
    messages: u32,
    bytes: usize,
}

impl Budget {
    /// Count one message of `bytes`; false once the second's budget is gone.
    fn spend(&mut self, bytes: usize) -> bool {
        let now = std::time::Instant::now();
        if self
            .since
            .is_none_or(|since| now.duration_since(since) >= std::time::Duration::from_secs(1))
        {
            *self = Self {
                since: Some(now),
                ..Self::default()
            };
        }
        self.messages += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.messages <= MAX_MESSAGES_PER_SECOND && self.bytes <= MAX_BYTES_PER_SECOND
    }
}

async fn handle_ws(
    socket: WebSocket,
    peer: SocketAddr,
    arrival: Arrival,
    sink: FrameSink,
    client_tx: mpsc::UnboundedSender<FromViewer>,
    tray: Option<std::sync::Arc<Tray>>,
    notifications: Option<std::sync::Arc<Notifications>>,
) {
    tracing::info!(%peer, "browser connected");
    let (mut writer, mut reader) = socket.split();

    let (out_tx, mut out_rx) = mpsc::channel::<ServerMessage>(OUTGOING_CAPACITY);
    let (in_tx, in_rx) = mpsc::unbounded_channel::<ClientMessage>();

    tokio::spawn(async move {
        // A quiet desktop sends nothing for as long as nothing moves, and a
        // proxy in front of us takes a silent upstream for a dead one: nginx
        // closes it after `proxy_read_timeout`. A ping now and then is traffic
        // from our side, and the browser answers it without the page knowing.
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let sent = tokio::select! {
                message = out_rx.recv() => {
                    let Some(message) = message else { break };
                    match encode(&message) {
                        Ok(bytes) => writer.send(AxumWsMessage::Binary(bytes.into())).await,
                        Err(err) => {
                            tracing::error!(%err, "failed to encode outgoing frame");
                            continue;
                        }
                    }
                }
                _ = ping.tick() => writer.send(AxumWsMessage::Ping(Vec::new().into())).await,
            };
            if sent.is_err() {
                break;
            }
        }
    });

    tokio::spawn(async move {
        let mut budget = Budget::default();
        while let Some(Ok(frame)) = reader.next().await {
            let size = match &frame {
                AxumWsMessage::Text(text) => text.len(),
                AxumWsMessage::Binary(bytes)
                | AxumWsMessage::Ping(bytes)
                | AxumWsMessage::Pong(bytes) => bytes.len(),
                AxumWsMessage::Close(_) => 0,
            };
            if !budget.spend(size) {
                tracing::warn!(%peer, "browser sent more than any page does; dropping it");
                break;
            }
            if let AxumWsMessage::Binary(bytes) = frame {
                match decode::<ClientMessage>(bytes.as_ref()) {
                    Ok(message) => {
                        if in_tx.send(message).is_err() {
                            break;
                        }
                    }
                    Err(err) => tracing::warn!(%err, "dropping undecodable frame"),
                }
            }
        }
    });

    let connection = Connection {
        outgoing: out_tx,
        incoming: in_rx,
    };

    serve_connection(
        connection,
        peer,
        arrival,
        sink,
        client_tx,
        tray,
        notifications,
    )
    .await;
}

#[cfg(test)]
async fn upgrade(
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
) -> Result<Connection, Box<dyn std::error::Error + Send + Sync>> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    tracing::info!(%peer, "browser connected");
    let (mut writer, mut reader) = ws.split();

    let (out_tx, mut out_rx) = mpsc::channel::<ServerMessage>(OUTGOING_CAPACITY);
    let (in_tx, in_rx) = mpsc::unbounded_channel::<ClientMessage>();

    tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            match encode(&message) {
                Ok(bytes) => {
                    if writer.send(WsMessage::Binary(bytes)).await.is_err() {
                        break;
                    }
                }
                Err(err) => tracing::error!(%err, "failed to encode outgoing frame"),
            }
        }
    });

    tokio::spawn(async move {
        while let Some(Ok(frame)) = reader.next().await {
            if let WsMessage::Binary(bytes) = frame {
                match decode::<ClientMessage>(bytes.as_ref()) {
                    Ok(message) => {
                        if in_tx.send(message).is_err() {
                            break;
                        }
                    }
                    Err(err) => tracing::warn!(%err, "dropping undecodable frame"),
                }
            }
        }
    });

    Ok(Connection {
        outgoing: out_tx,
        incoming: in_rx,
    })
}

/// Serve one browser until it goes away.
///
/// Everything a connection owns lives for exactly as long as this call: its
/// audio capture, its subscription to the frame stream, and the tray snapshot
/// it is sent on arrival.
async fn serve_connection(
    mut connection: Connection,
    peer: SocketAddr,
    arrival: Arrival,
    sink: FrameSink,
    client_tx: mpsc::UnboundedSender<FromViewer>,
    tray: Option<std::sync::Arc<Tray>>,
    notifications: Option<std::sync::Arc<Notifications>>,
) {
    // Every browser is told apart, so the compositor can let only one of them
    // size the desktop and send each one's keys where that one clicked.
    static NEXT_VIEWER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let viewer = NEXT_VIEWER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let solo = arrival.window;
    let agent = arrival.agent;
    let identity = arrival.announce(viewer, peer, &client_tx);
    // This browser's own audio stream, for as long as it
    // is connected: the capture stops when `_audio` drops
    // at the end of this task.
    let _audio = audio::capture(connection.sender());
    // Whatever is in the tray already: a browser that
    // connects after the applications did would otherwise
    // see an empty one until something changed.
    if let Some(tray) = tray.clone() {
        let to_browser = connection.sender();
        tokio::spawn(async move {
            let items = tray.snapshot().await;
            if !items.is_empty() {
                let _ = to_browser.send(ServerMessage::Tray { items }).await;
            }
        });
    }

    // Inform browser of the current wallpaper stored on the server:
    let wallpaper_url = crate::wallpaper::load_url();
    let _ = connection
        .send(ServerMessage::Wallpaper { url: wallpaper_url })
        .await;

    // Subscribed once there is somewhere to put the frames:
    // a subscription nobody reads from fills up and reports
    // a lag that costs everyone a keyframe.
    //
    // Pumped on a task of its own. Waiting for room for a frame in the same
    // loop that reads input stopped reading input whenever the link backed up,
    // so a key-up arrived late enough for the client to auto-repeat the key,
    // and a click landed seconds after it was made.
    let mut frames = sink.subscribe();
    let to_browser = connection.sender();
    let mut pump = tokio::spawn(async move {
        let mut family = crate::family::Family::default();
        loop {
            match frames.recv().await {
                Ok(message) => {
                    if solo.is_some_and(|solo| !family.sends(&message, solo)) {
                        continue;
                    }
                    if !send_or_stall(&to_browser, message).await {
                        tracing::warn!(%peer, "browser stopped reading; dropping it");
                        return;
                    }
                }
                // The broadcast queue overflowed and messages
                // were lost, and not only frames: a keyframe
                // would re-send every window still open, but
                // not undo one that closed, so a lost
                // `SurfaceDestroyed` left a dead window on the
                // page for good. Dropping the browser costs it
                // a reload, which the page does by itself, and
                // rebuilds everything it holds from scratch.
                Err(broadcast::error::RecvError::Lagged(dropped)) => {
                    tracing::warn!(%peer, dropped, "browser fell too far behind; dropping it");
                    return;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
    loop {
        tokio::select! {
            incoming = connection.recv() => match incoming {
                // The ack credits the compositor's frame
                // clock for that surface.
                Some(ClientMessage::FramePresented { id }) => {
                    let _ = client_tx.send(FromViewer::Message(
                        viewer,
                        ClientMessage::FramePresented { id },
                    ));
                }
                // The tray is the server's own business:
                // these never reach the compositor.
                Some(ClientMessage::TrayActivate { id, secondary }) => {
                    if let Some(tray) = tray.clone() {
                        tokio::spawn(async move {
                            tray.activate(&id, secondary).await;
                        });
                    }
                }
                Some(ClientMessage::TrayMenuOpen { id }) => {
                    if let Some(tray) = tray.clone() {
                        let to_browser = connection.sender();
                        tokio::spawn(async move {
                            let items = tray.menu(&id).await;
                            let _ = to_browser
                                .send(ServerMessage::TrayMenu { id, items })
                                .await;
                        });
                    }
                }
                Some(ClientMessage::TrayMenuClick { id, item }) => {
                    if let Some(tray) = tray.clone() {
                        tokio::spawn(async move {
                            tray.click(&id, item).await;
                        });
                    }
                }
                Some(ClientMessage::NotificationClose { id, activated }) => {
                    if let Some(notifications) = notifications.clone() {
                        tokio::spawn(async move {
                            notifications.close(id, activated).await;
                        });
                    }
                }
                Some(message) => {
                    crate::audit::heard(&identity, agent, &message);
                    let _ = client_tx.send(FromViewer::Message(viewer, message));
                }
                None => break,
            },
            _ = &mut pump => break,
        }
    }
    pump.abort();
    crate::audit::left(&identity, solo, agent);
    let _ = client_tx.send(FromViewer::Left(viewer));
    tracing::info!(%peer, viewer, user = %identity.key, "browser disconnected");
}

/// Run a WebSocket and HTTP API server on a background thread.
///
/// Each connected browser receives every frame the compositor pushes into
/// `sink`, and everything it sends back, input, and the frame acks that pace
/// `wl_surface.frame`, is forwarded to the compositor on `client`.
/// Enabled via the `WEBLAND_WS` env var so it never interferes with the window.
/// Every request but the login has to carry one of `auth`'s sessions.
///
/// With `site`, the built frontend is served from it too, to anyone: the page
/// has to load for the greeter to be shown, and holds nothing of the desktop.
///
/// With `proxy`, a second listener serves the same desktop to a reverse proxy
/// that has logged its users in: there, every request needs the proxy's
/// token, the page included, and there is no greeter (see [`crate::auth`]).
pub fn spawn_server(
    listener: std::net::TcpListener,
    proxy: Option<(std::net::TcpListener, std::sync::Arc<crate::auth::Proxy>)>,
    sink: FrameSink,
    client: mpsc::UnboundedSender<FromViewer>,
    bus: Option<String>,
    auth: std::sync::Arc<crate::auth::Auth>,
    site: Option<std::path::PathBuf>,
) {
    let spawned = std::thread::Builder::new()
        .name("webland-ws".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::error!(%err, "failed to build websocket runtime");
                    return;
                }
            };

            runtime.block_on(async move {
                // The tray is the session's, not a browser's: it is watched for
                // as long as the server runs, and every connected browser is
                // told the same list.
                // The journal hears what every page hears.
                if let Some(audit) = crate::audit::audit() {
                    let mut heard = sink.subscribe();
                    tokio::spawn(async move {
                        loop {
                            // Woken now and then with nothing heard, so a
                            // window with no title is not kept waiting.
                            match tokio::time::timeout(
                                std::time::Duration::from_millis(250),
                                heard.recv(),
                            )
                            .await
                            {
                                Ok(Ok(message)) => audit.observe(&message),
                                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                                Ok(Err(broadcast::error::RecvError::Closed)) => return,
                                Err(_) => audit.tick(),
                            }
                        }
                    });
                }
                let tray = Tray::start(sink.clone(), bus.as_deref()).await;
                let notifications = Notifications::start(sink.clone(), bus.as_deref()).await;

                let state = AppState {
                    sink: sink.clone(),
                    client: client.clone(),
                    tray,
                    notifications,
                };

                let local = routes()
                    // Everything above needs a session; the login is how to
                    // get one.
                    .route_layer(axum::middleware::from_fn_with_state(
                        auth.clone(),
                        crate::auth::require,
                    ))
                    .route(
                        "/api/login",
                        axum::routing::post(crate::auth::login).with_state(auth),
                    )
                    // Not a route, so the session check above never sees it.
                    .fallback_service(site_service(site.clone()));
                let local = finish(local, state.clone());
                let proxied = proxy.map(|(listener, proxy)| {
                    // The token is asked of everything here, the page too: a
                    // layer, unlike a route layer, covers the fallback. Inside
                    // it, the bare root may send people elsewhere first.
                    let app = routes()
                        .fallback_service(site_service(site))
                        .layer(axum::middleware::from_fn_with_state(
                            std::sync::Arc::new(home_url()),
                            home,
                        ))
                        .layer(axum::middleware::from_fn_with_state(
                            proxy,
                            crate::auth::require_proxy,
                        ));
                    (listener, finish(app, state))
                });

                let local = serve(listener, local, "websocket transport listening");
                match proxied {
                    Some((listener, app)) => {
                        tokio::join!(local, serve(listener, app, "proxy listening"));
                    }
                    None => local.await,
                }
            });
        });

    if let Err(err) = spawned {
        tracing::error!(%err, "failed to spawn websocket thread");
    }
}

/// `WEBLAND_HOME_URL`: where the proxy's people land at the bare root, a page
/// of the proxy's own, a list of windows say. Only a path on the same site is
/// taken; anything else is reported and ignored.
fn home_url() -> Option<axum::http::HeaderValue> {
    let url = std::env::var("WEBLAND_HOME_URL")
        .ok()
        .filter(|url| !url.is_empty())?;
    let value = crate::auth::site_path(&url)
        .then(|| axum::http::HeaderValue::from_str(&url).ok())
        .flatten();
    if value.is_some() {
        tracing::info!(%url, "proxy: the bare root goes to the home page");
    } else {
        tracing::warn!(%url, "proxy: WEBLAND_HOME_URL is not a path on this site; ignored");
    }
    value
}

/// Middleware for the proxy's listener with a home page: `GET /` with no query
/// goes there, while `/?desktop` and `/?window=<id>` stay the desktop's. The
/// session check says there is a home, so the panel can offer the way back.
async fn home(
    State(home): State<std::sync::Arc<Option<axum::http::HeaderValue>>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::response::IntoResponse as _;
    let Some(home) = home.as_ref().clone() else {
        return next.run(request).await;
    };
    let uri = request.uri();
    if request.method() == axum::http::Method::GET && uri.path() == "/" && uri.query().is_none() {
        return (
            axum::http::StatusCode::FOUND,
            [(axum::http::header::LOCATION, home)],
        )
            .into_response();
    }
    let session = uri.path() == "/api/session";
    let mut response = next.run(request).await;
    if session {
        response
            .headers_mut()
            .insert("x-webland-home", axum::http::HeaderValue::from_static("/"));
    }
    response
}

/// The routes both listeners serve; each puts its own login in front.
fn routes() -> Router<AppState> {
    Router::new()
        .route("/ws", get(ws_handler))
        .route(
            "/api/wallpaper",
            get(crate::wallpaper::get_wallpaper)
                .post(crate::wallpaper::post_wallpaper)
                .delete(crate::wallpaper::delete_wallpaper),
        )
        .route("/api/browse", get(crate::wallpaper::browse))
        .route(
            "/api/wallpaper/path",
            axum::routing::post(crate::wallpaper::post_wallpaper_path),
        )
        .route(
            "/wallpaper",
            get(crate::wallpaper::get_wallpaper)
                .post(crate::wallpaper::post_wallpaper)
                .delete(crate::wallpaper::delete_wallpaper),
        )
        // Answers only whether the browser is logged in, which the login in
        // front of it has already decided.
        .route(
            "/api/session",
            get(|| async { axum::http::StatusCode::NO_CONTENT }),
        )
        .route("/api/windows", get(crate::windows::list))
        .route("/api/audit", get(crate::audit::get))
        .route(
            "/api/windows/new",
            axum::routing::post(crate::windows::open),
        )
        .route(
            "/api/windows/{id}/close",
            axum::routing::post(crate::windows::close),
        )
}

/// The built frontend, or nothing where there is none to serve.
fn site_service(site: Option<std::path::PathBuf>) -> axum::routing::MethodRouter {
    site.map_or_else(
        || axum::routing::any(|| async { axum::http::StatusCode::NOT_FOUND }),
        |site| axum::routing::get_service(tower_http::services::ServeDir::new(site)),
    )
}

/// What every listener puts around its routes.
fn finish(app: Router<AppState>, state: AppState) -> Router {
    app.layer(DefaultBodyLimit::max(30 * 1024 * 1024))
        // Outermost, so no other page's request reaches anything.
        .layer(axum::middleware::from_fn(crate::auth::same_origin_only))
        .with_state(state)
}

/// Serve `app` on a listener bound by the caller, before this thread existed:
/// a port that cannot be had is the caller's error to report, and a browser
/// that connects early is queued rather than refused.
async fn serve(listener: std::net::TcpListener, app: Router, what: &'static str) {
    let listener = match listener
        .set_nonblocking(true)
        .and_then(|()| TcpListener::from_std(listener))
    {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%err, "failed to adopt a listener");
            return;
        }
    };
    if let Ok(addr) = listener.local_addr() {
        tracing::info!(%addr, "{what}");
    }
    let make_service = app.into_make_service_with_connect_info::<SocketAddr>();
    // Frames and acks are small writes in a ping-pong: with Nagle on, each one
    // waits out the peer's 40ms delayed ack, which alone held the stream to 24
    // frames a second.
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        if let Err(err) = tcp.set_nodelay(true) {
            tracing::warn!(%err, "could not set TCP_NODELAY");
        }
    });
    if let Err(err) = axum::serve(listener, make_service).await {
        tracing::error!(%err, "server error");
    }
}

#[cfg(test)]
mod tests {
    use super::{Connection, FrameSink, mpsc, spawn_server, upgrade};
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use webland_core::{Point, Rect, Size, SurfaceId};

    /// A browser that falls behind for a moment is waited for, not dropped:
    /// the send that finds the queue full completes once a slot frees.
    #[tokio::test]
    async fn a_full_queue_waits_for_room() {
        let (outgoing, mut sent) = mpsc::channel(super::OUTGOING_CAPACITY);
        let (_input, incoming) = mpsc::unbounded_channel();
        let connection = Connection { outgoing, incoming };
        let cursor = || webland_protocol::ServerMessage::Cursor {
            name: String::from("default"),
        };
        for _ in 0..super::OUTGOING_CAPACITY {
            assert!(connection.send(cursor()).await);
        }
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            sent.recv().await;
            // Still reading, as far as the connection can tell.
            std::future::pending::<()>().await;
        });
        assert!(connection.send(cursor()).await);
    }

    /// Input keeps flowing while the browser is not taking frames: a key-up
    /// held behind a full frame queue reaches the client late enough for it to
    /// auto-repeat the key.
    #[tokio::test]
    async fn input_is_not_held_behind_a_full_frame_queue() {
        let (outgoing, _unread) = mpsc::channel(super::OUTGOING_CAPACITY);
        let (input, incoming) = mpsc::unbounded_channel();
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let sink = FrameSink::new();
        tokio::spawn(super::serve_connection(
            Connection { outgoing, incoming },
            "127.0.0.1:1".parse().unwrap(),
            super::Arrival {
                identity: crate::auth::Identity {
                    key: String::from("test"),
                    name: String::from("test"),
                },
                window: None,
                agent: false,
            },
            sink.clone(),
            client_tx,
            None,
            None,
        ));
        // Let it subscribe, then bury it in frames nobody reads.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        for _ in 0..super::OUTGOING_CAPACITY * 2 {
            sink.emit(ServerMessage::Cursor {
                name: String::from("default"),
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let key = ClientMessage::Input(InputEvent::Key {
            keycode: 30,
            state: webland_protocol::Press::Up,
        });
        input.send(key.clone()).unwrap();
        // Who it is comes first, before anything it sends.
        assert!(matches!(
            client_rx.recv().await,
            Some(webland_compositor::FromViewer::Joined { window: None, .. })
        ));
        let forwarded =
            tokio::time::timeout(std::time::Duration::from_millis(500), client_rx.recv()).await;
        assert!(matches!(
            forwarded.ok().flatten(),
            Some(webland_compositor::FromViewer::Message(_, message)) if message == key
        ));
    }

    /// Accept one connection and finish its handshake, as the server loop does.
    async fn accept(listener: &TcpListener) -> Connection {
        let (stream, peer) = listener.accept().await.unwrap();
        upgrade(stream, peer).await.unwrap()
    }
    use webland_protocol::{
        ClientMessage, InputEvent, ServerMessage, SurfaceCreated, decode, encode,
    };

    #[tokio::test]
    async fn frame_sink_fans_out_to_subscribers() {
        let sink = FrameSink::new();
        let mut a = sink.subscribe();
        let mut b = sink.subscribe();

        let frame = ServerMessage::SurfaceCreated(SurfaceCreated {
            id: SurfaceId(1),
            size: Size {
                width: 10,
                height: 20,
            },
            content: Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 20,
            },
            parent: None,
            decorated: true,
            floating: false,
            transient_for: None,
            scale: 120,
            overlay: None,
        });
        sink.emit(frame.clone());

        assert_eq!(a.recv().await.unwrap(), frame);
        assert_eq!(b.recv().await.unwrap(), frame);
    }

    // A real loopback round-trip over TCP + WebSocket, exercising the codec on
    // both ends exactly as the browser will.
    /// A peer that opens a socket and never sends its HTTP request must not
    /// keep the next browser out. The silent socket is left dangling on
    /// purpose: it is exactly what a port scanner or a half-open proxy probe
    /// leaves behind, and the accept loop used to sit in `accept_async` on it.
    ///
    /// Against the real [`spawn_server`], because the loop is the thing being
    /// tested, on a listener bound here so the port is never let go of: a
    /// port reserved by binding and releasing it can be handed to a parallel
    /// test in between, and a probe at a port nobody holds yet can connect to
    /// itself and take it. Either failed the suite about half its runs.
    #[tokio::test]
    async fn a_silent_peer_does_not_block_the_next_browser() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (client_tx, _client_rx) = mpsc::unbounded_channel();
        let auth = std::sync::Arc::new(crate::auth::Auth::new().unwrap());
        let session = auth.open().unwrap();
        // No bus: this test is about the socket, and a tray would only put a
        // watcher on somebody else's session.
        spawn_server(
            listener,
            None,
            FrameSink::new(),
            client_tx,
            None,
            auth,
            None,
        );

        let silent = tokio::net::TcpStream::connect(addr).await.unwrap();

        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio_tungstenite::connect_async(browser(addr, Some(&session))),
        )
        .await;
        assert!(
            matches!(connected, Ok(Ok(_))),
            "a browser could not connect behind a peer that never handshakes: {connected:?}"
        );
        drop(silent);
    }

    /// A socket upgrade without a session, or with one the server never gave,
    /// is refused: this is what keeps the desktop behind the greeter.
    #[tokio::test]
    async fn the_socket_is_refused_without_a_session() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (client_tx, _client_rx) = mpsc::unbounded_channel();
        let auth = std::sync::Arc::new(crate::auth::Auth::new().unwrap());
        let session = auth.open().unwrap();
        spawn_server(
            listener,
            None,
            FrameSink::new(),
            client_tx,
            None,
            auth,
            None,
        );

        let shorter = &session[1..];
        let longer = format!("{session}0");
        for cookie in [None, Some("wrong"), Some(shorter), Some(&longer)] {
            assert!(
                tokio_tungstenite::connect_async(browser(addr, cookie))
                    .await
                    .is_err(),
                "connected with cookie {cookie:?}"
            );
        }
        assert!(
            tokio_tungstenite::connect_async(browser(addr, Some(&session)))
                .await
                .is_ok()
        );
    }

    /// The proxy's listener lets in only what carries a cookie the proxy
    /// signed, whatever session cookie comes with it, and that cookie opens
    /// nothing on the greeter's listener.
    #[tokio::test]
    async fn the_proxy_listener_takes_its_cookie_and_nothing_else() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("webland-proxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("token");
        std::fs::write(&file, "s3cret-token\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let proxy = std::sync::Arc::new(
            crate::auth::Proxy::with(file, Some(String::from("ticket")), None).unwrap(),
        );

        let local = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let local_addr = local.local_addr().unwrap();
        let proxied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxied.local_addr().unwrap();
        let (client_tx, _client_rx) = mpsc::unbounded_channel();
        let auth = std::sync::Arc::new(crate::auth::Auth::new().unwrap());
        let session = auth.open().unwrap();
        spawn_server(
            local,
            Some((proxied, proxy)),
            FrameSink::new(),
            client_tx,
            None,
            auth,
            None,
        );

        let claims = r#"{"u":"tester","n":"Test User","exp":4102444800,"sid":"s1"}"#;
        let signed = crate::ticket::sign(claims, b"s3cret-token");
        let forged = crate::ticket::sign(claims, b"another-key");
        let with_ticket = |addr, ticket: &str| {
            let mut request = browser(addr, None);
            request
                .headers_mut()
                .insert("cookie", format!("ticket={ticket}").parse().unwrap());
            request
        };
        assert!(
            tokio_tungstenite::connect_async(browser(proxy_addr, Some(&session)))
                .await
                .is_err(),
            "the proxy's listener took a session cookie"
        );
        assert!(
            tokio_tungstenite::connect_async(with_ticket(proxy_addr, &forged))
                .await
                .is_err(),
            "the proxy's listener took a cookie signed with another key"
        );
        assert!(
            tokio_tungstenite::connect_async(with_ticket(local_addr, &signed))
                .await
                .is_err(),
            "the greeter's listener took the proxy's cookie"
        );
        let (_socket, _) = tokio_tungstenite::connect_async(with_ticket(proxy_addr, &signed))
            .await
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_page_sending_past_its_budget_is_cut_off() {
        let mut budget = super::Budget::default();
        for _ in 0..super::MAX_MESSAGES_PER_SECOND {
            assert!(budget.spend(16));
        }
        assert!(!budget.spend(16));
        let mut budget = super::Budget::default();
        assert!(budget.spend(super::MAX_BYTES_PER_SECOND));
        assert!(!budget.spend(1));
    }

    /// A socket request as the browser makes it, with the session cookie if given.
    fn browser(
        addr: std::net::SocketAddr,
        session: Option<&str>,
    ) -> tokio_tungstenite::tungstenite::handshake::client::Request {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
        if let Some(session) = session {
            request.headers_mut().insert(
                "cookie",
                format!("other=1; {}={session}", crate::auth::COOKIE_NAME)
                    .parse()
                    .unwrap(),
            );
        }
        request
    }

    #[tokio::test]
    async fn frames_round_trip_over_websocket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut connection = accept(&listener).await;
            let input = connection.recv().await.unwrap();
            connection
                .send(ServerMessage::SurfaceCreated(SurfaceCreated {
                    id: SurfaceId(7),
                    size: Size {
                        width: 1920,
                        height: 1080,
                    },
                    content: Rect {
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    parent: None,
                    decorated: true,
                    floating: false,
                    transient_for: None,
                    scale: 120,
                    overlay: None,
                }))
                .await;
            input
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();

        let sent = ClientMessage::Input(InputEvent::PointerMotion {
            id: SurfaceId(7),
            position: Point { x: 1.0, y: 2.0 },
        });
        ws.send(WsMessage::Binary(encode(&sent).unwrap()))
            .await
            .unwrap();

        let reply = loop {
            if let WsMessage::Binary(bytes) = ws.next().await.unwrap().unwrap() {
                break decode::<ServerMessage>(bytes.as_ref()).unwrap();
            }
        };

        assert_eq!(server.await.unwrap(), sent);
        assert!(
            matches!(reply, ServerMessage::SurfaceCreated(created) if created.id == SurfaceId(7))
        );
    }
}
