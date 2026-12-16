//! Webland server: hosts the compositor and, in production, serves the browser
//! frontend (`WEBLAND_SITE`).
//!
//! Phase 2 (in progress): a WebSocket transport carries `webland-protocol`
//! frames from the compositor to the browser, and carries input and frame acks
//! back. Set `WEBLAND_WS=127.0.0.1:PORT` to bring it up; `WEBLAND_HEADLESS`
//! drops the local window so the browser is the only display.
//!
//! Behind a reverse proxy that logs its users in, `WEBLAND_PROXY_WS` adds a
//! listener for that proxy alone, with the token in `WEBLAND_PROXY_TOKEN_FILE`
//! (both or neither; see `auth`).

mod audio;
mod audit;
mod auth;
mod family;
mod notify;
mod ticket;
mod transport;
mod tray;
mod wallpaper;
mod windows;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    tracing::info!(protocol = webland_protocol::VERSION, "webland: starting");
    stop_on_signal()?;

    // The session's own bus, started before anything that speaks to it. The
    // applications the compositor launches register their tray icons here, and
    // the tray watches this same bus for exactly those registrations; the
    // host's bus belongs to the host's desktop, where the watcher name is taken
    // and where our applications are not.
    let bus = webland_compositor::spawn::Bus::start();
    if let Some(bus) = &bus {
        tracing::info!(address = %bus.address(), "session bus");
    } else {
        tracing::warn!(
            "no session bus: applications may open on the host desktop, and there is no tray"
        );
    }

    let (on_frame, poll_input, wake) = if let Some(addr) = std::env::var("WEBLAND_WS")
        .ok()
        .and_then(|value| value.parse::<std::net::SocketAddr>().ok())
    {
        let auth = std::sync::Arc::new(auth::Auth::new()?);
        let proxy = proxy_listener()?;
        // The built frontend, served from here in production. Without it the
        // page is someone else's to serve: trunk's, on its own port, in
        // development.
        let site = std::env::var_os("WEBLAND_SITE").map(std::path::PathBuf::from);
        let page = if site.is_some() {
            addr.to_string()
        } else {
            let port = std::env::var("WEBLAND_PORT").unwrap_or_else(|_| String::from("3030"));
            format!("127.0.0.1:{port}")
        };
        tracing::info!("open http://{page}/ and log in as {}", auth.user());
        let sink = transport::FrameSink::new();
        let (client_tx, mut client_rx) = tokio::sync::mpsc::unbounded_channel();
        transport::spawn_server(
            std::net::TcpListener::bind(addr)?,
            proxy,
            sink.clone(),
            client_tx,
            bus.as_ref().map(|bus| bus.address().to_owned()),
            auth,
            site,
        );

        let on_frame = Box::new(move |message| sink.emit(message)) as Box<dyn Fn(_)>;
        // Relayed so each message also pings the compositor's loop awake: it
        // waits on events, and a tokio channel is not one it can wait on.
        let (ping, wake) = webland_compositor::make_ping()?;
        let (relay_tx, relay_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("webland-input".to_owned())
            .spawn(move || {
                while let Some(message) = client_rx.blocking_recv() {
                    if relay_tx.send(message).is_err() {
                        break;
                    }
                    ping.ping();
                }
            })?;
        let poll_client =
            Box::new(move || relay_rx.try_recv().ok()) as Box<dyn FnMut() -> Option<_>>;
        (Some(on_frame), Some(poll_client), Some(wake))
    } else {
        (None, None, None)
    };

    // The session's own audio sink, created before the compositor starts so
    // that everything it launches finds it. Held to the end of `main`: dropping
    // it takes the sink away again.
    let _sink = audio::Sink::create();

    // Headless makes the browser the only display; winit keeps a local window
    // (a visual ground-truth for debugging). Default to winit unless asked.
    if std::env::var_os("WEBLAND_HEADLESS").is_some() {
        webland_compositor::run_headless(on_frame, poll_input, wake, bus.as_ref())
    } else {
        webland_compositor::run_winit(on_frame, poll_input, bus.as_ref())
    }
}

/// The reverse proxy's listener and the proxy it is for.
type ProxyListener = (std::net::TcpListener, std::sync::Arc<auth::Proxy>);

/// The reverse proxy's own listener, bound now so a taken port fails the start
/// rather than leaving the proxy talking to nothing. Half a configuration is
/// refused as well: a listener without its token would be no door at all, and
/// a token without a listener a door nobody opened.
fn proxy_listener() -> Result<Option<ProxyListener>, Box<dyn std::error::Error>> {
    let addr = std::env::var("WEBLAND_PROXY_WS")
        .ok()
        .filter(|value| !value.is_empty());
    let proxy = auth::Proxy::from_env()?;
    match (addr, proxy) {
        (None, None) => Ok(None),
        (Some(addr), Some(proxy)) => {
            let addr: std::net::SocketAddr = addr.parse()?;
            Ok(Some((
                std::net::TcpListener::bind(addr)?,
                std::sync::Arc::new(proxy),
            )))
        }
        _ => Err("WEBLAND_PROXY_WS and WEBLAND_PROXY_TOKEN_FILE go together".into()),
    }
}

/// Turn Ctrl+C and SIGTERM into a clean return from the compositor's loop, so
/// the session bus and audio sink are dropped rather than orphaned. A second
/// signal exits at once, for a shutdown that has hung.
fn stop_on_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let (mut interrupt, mut terminate) = runtime.block_on(async {
        Ok::<_, std::io::Error>((
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        ))
    })?;
    std::thread::Builder::new()
        .name("webland-signals".to_owned())
        .spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                }
                tracing::info!("stopping");
                webland_compositor::stop();
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                }
                std::process::exit(130);
            });
        })?;
    Ok(())
}
