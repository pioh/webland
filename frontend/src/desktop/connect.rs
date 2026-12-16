//! Opening the socket and wiring it to the scene.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use webland_core::SurfaceId;
use webland_protocol::{ClientMessage, ServerMessage, decode, encode};

use crate::protocol::WebSocketTransport;
use crate::scene::{Scene, Settings, maximized_size, pixel_ratio};

use super::screenshot;
use super::shell::{screen_size, window_size};

/// Path the protocol socket is served on, proxied to the backend by whatever is
/// serving the page (see `Trunk.toml`).
const BACKEND_PATH: &str = "/ws";

/// Also what a lost session looks like: the browser reports a failed upgrade
/// as a close, with no status to tell the two apart.
const DISCONNECTED: &str = "disconnected; is the backend running?";

/// The protocol socket's URL, on the same origin as the page.
///
/// Derived rather than hardcoded so the page works wherever it is served from:
/// a hardcoded `127.0.0.1` is the viewer's own loopback once the browser is on
/// another machine, and `wss` is required on an https page.
fn backend() -> String {
    let Some(location) = web_sys::window().map(|window| window.location()) else {
        return format!("ws://127.0.0.1:9001{BACKEND_PATH}");
    };
    let secure = location.protocol().is_ok_and(|scheme| scheme == "https:");
    let scheme = if secure { "wss" } else { "ws" };
    let host = location
        .host()
        .unwrap_or_else(|_| String::from("127.0.0.1:3030"));
    // A page for one window says which, so the compositor lets it size that
    // window and sends its keys there; an automated viewer says so, so it
    // follows the people's size instead of setting its own.
    let mut query = Vec::new();
    if let Some(id) = crate::scene::solo_window() {
        query.push(format!("window={id}"));
    }
    if crate::scene::agent_viewer() {
        query.push(String::from("viewer=agent"));
    }
    let query = if query.is_empty() {
        String::new()
    } else {
        format!("?{}", query.join("&"))
    };
    format!("{scheme}://{host}{BACKEND_PATH}{query}")
}

/// Open the transport and wire it to the scene.
pub fn connect(status: RwSignal<String>, scene: Scene) -> Option<Rc<WebSocketTransport>> {
    let settings = scene.settings;
    let backend = backend();
    let transport = if let Ok(transport) = WebSocketTransport::connect(&backend) {
        Rc::new(transport)
    } else {
        status.set(format!("could not open {backend}"));
        return None;
    };

    // Frames carry only what changed, so a mid-stream joiner needs one full
    // surface to patch into.
    let opened = transport.clone();
    transport.on_open(Box::new(move || {
        status.set(String::from("connected, waiting for a surface…"));
        // Say how big the display is before asking for anything to put on it,
        // so the first frame arrives at the right size rather than at a guess.
        if let Some(size) = window_size()
            && let Ok(frame) = encode(&ClientMessage::Resize {
                size,
                scale: pixel_ratio(),
                screen: screen_size(),
                maximized: maximized_size(false),
                framed: maximized_size(true),
            })
        {
            opened.send(&frame);
        }
        if let Ok(frame) = encode(&ClientMessage::RequestKeyframe) {
            opened.send(&frame);
        }
        // And that this keyboard holds nothing, which the seat cannot know:
        // it keeps whatever the last page left pressed.
        crate::input::release_modifiers(&opened);
        // And which keyboard it is, if the viewer said.
        send_keymap(&opened, settings, false);
        measure_refresh(
            opened.clone(),
            Rc::new(RefreshState::default()),
            Vec::new(),
            performance_now() + REFRESH_WARMUP_MS,
        );
    }));
    follow_keymap(transport.clone(), settings);
    follow_window(transport.clone(), scene.clone());
    // Close and error both land here, often one after the other.
    let waiting = Cell::new(false);
    transport.on_close(Box::new(move || {
        status.set(String::from(DISCONNECTED));
        if !waiting.replace(true) {
            reload_when_back();
        }
    }));

    // Acks are sent when the scene says a frame is on screen, not when one
    // comes off the wire. H.264 decoding finishes on the GPU well after the
    // packet arrives, and acking on arrival told the compositor to send more
    // while the decoder was still behind; the browser is supposed to drive the
    // frame clock (Decision 3), and it cannot do that by acking work it has not
    // done.
    {
        let ack = transport.clone();
        let hidden_acks = Rc::new(RefCell::new(HashMap::<u64, f64>::new()));
        scene.on_presented(move |id, visible| {
            let should_ack = if visible {
                hidden_acks.borrow_mut().remove(&id.0);
                true
            } else {
                // Off-screen frame pacing throttling (Roadmap Risk #5):
                // Minimized windows and windows on inactive workspaces are
                // throttled to an idle presentation rate (500ms / 2 FPS). The
                // compositor's per-surface FrameClock withholds
                // wl_surface.frame callbacks, eliminating wasted GPU
                // encode/decode for hidden surfaces.
                let now = web_sys::window()
                    .and_then(|w| w.performance())
                    .map_or_else(js_sys::Date::now, |p| p.now());
                let mut acks = hidden_acks.borrow_mut();
                let last = acks.get(&id.0).copied().unwrap_or(0.0);
                if now - last >= 500.0 {
                    acks.insert(id.0, now);
                    true
                } else {
                    false
                }
            };
            if should_ack && let Ok(frame) = encode(&ClientMessage::FramePresented { id }) {
                ack.send(&frame);
            }
        });
    }

    {
        let asking = transport.clone();
        scene.on_keyframe_wanted(move || {
            if let Ok(frame) = encode(&ClientMessage::RequestKeyframe) {
                asking.send(&frame);
            }
        });
    }

    // Built once, whatever the browser allows: a player that cannot play is
    // `None` and the desktop is simply silent.
    let player = crate::audio::Player::new();

    let ack = transport.clone();
    transport.on_message(Box::new(move |bytes| {
        let Ok(message) = decode::<ServerMessage>(&bytes) else {
            return;
        };
        // Audio belongs to the page, not to the scene: no window owns it and
        // nothing about it is drawn.
        if let ServerMessage::Audio { payload } = message {
            if let Some(player) = player.as_ref() {
                player.push(payload);
            }
            return;
        }
        if matches!(message, ServerMessage::Screenshot) {
            screenshot::answer(&scene, ack.clone());
            return;
        }
        let is_frame = matches!(message, ServerMessage::SurfaceFrame(_));
        // The ack for a frame comes back through `on_presented` above, once
        // the pixels are actually drawn.
        apply(&scene, &ack, message);
        // Pictures are arriving, so "connected, waiting" is no longer news.
        if is_frame && !status.with_untracked(String::is_empty) {
            status.set(String::new());
        }
    }));

    Some(transport)
}

/// Hand a message to the scene, along with the focus and maximize requests
/// the shell answers it with.
fn apply(scene: &Scene, ack: &WebSocketTransport, message: ServerMessage) {
    // A *new* window takes the seat, and only a new one: `SurfaceCreated` is
    // re-sent for a surface that merely resized, and asking for the focus
    // again on one of those is read by the compositor as a click outside
    // whatever menu is open, which took the menu down. Firefox resizes its
    // window as it opens a context menu, so its own menu died the moment it
    // appeared. Read before `scene.handle`, while the scene still holds what
    // it knew before this message.
    let fresh = match message {
        ServerMessage::SurfaceCreated(ref created)
            if created.parent.is_none() && !scene.knows(created.id) =>
        {
            Some((created.id, created.floating))
        }
        _ => None,
    };
    if let Some((id, _)) = fresh
        && let Ok(frame) = encode(&ClientMessage::Focus { id })
    {
        ack.send(&frame);
    }
    let focused = matches!(message, ServerMessage::SurfaceDestroyed { .. })
        .then(|| scene.focused.get_untracked());
    scene.handle(message);
    // The focused surface went (slurp, finished selecting) and the scene
    // chose what is now on top; the seat goes there too, not to whichever
    // surface the compositor happens to list first.
    if let Some(before) = focused
        && let Some(id) = scene
            .focused
            .get_untracked()
            .filter(|&id| before != Some(id))
        && let Ok(frame) = encode(&ClientMessage::Focus { id: SurfaceId(id) })
    {
        ack.send(&frame);
    }
    // A new window opens maximized: the compositor configures it at the
    // whole screen anyway, which floating at the cascade offset leaves
    // hanging off the bottom. One the tab remembers goes back where it was,
    // fitted again if it was snapped, to a screen that may have changed size
    // since; a dialog or a fixed-size window keeps its own size.
    // On a page for one window, a window that an application started from
    // this page opened is shown instead: the page draws one window only.
    if let Some((id, false)) = fresh
        && crate::scene::solo_window().is_some_and(|solo| solo != id.0)
        && crate::scene::take_launched()
    {
        crate::scene::go_to_window(id.0);
        return;
    }
    if let Some((id, floating)) = fresh {
        if let Some(zone) = scene.remembered_snap(id) {
            scene.apply_snap(id.0, zone, ack);
        } else if !floating && !scene.remembers(id) {
            scene.set_maximized_with_transport(id.0, true, ack);
        }
    }
}

/// How long to wait between looks for a backend that has gone away.
const RETRY_MS: i32 = 2000;

/// Reload the page once the backend answers again.
///
/// A reload rather than a fresh socket: the scene would keep every window that
/// closed while the page was away, and a reload rebuilds it from what the
/// compositor announces, with the layout restored (`scene::remembered`). The
/// probe is the session endpoint: a `401` reloads too, onto the greeter, since a
/// restarted backend has forgotten every login. A `403` is another origin and is
/// not retried, and a 5xx is the page's own proxy reporting the backend down.
fn reload_when_back() {
    let retry = Closure::once_into_js(|| {
        wasm_bindgen_futures::spawn_local(async {
            let Some(window) = web_sys::window() else {
                return;
            };
            let status =
                wasm_bindgen_futures::JsFuture::from(window.fetch_with_str("/api/session"))
                    .await
                    .ok()
                    .and_then(|response| response.dyn_into::<web_sys::Response>().ok())
                    .map(|response| response.status());
            match status {
                Some(403) => {}
                Some(code) if code < 500 => {
                    let _ = window.location().reload();
                }
                _ => reload_when_back(),
            }
        });
    });
    if let Some(window) = web_sys::window() {
        let _ = window
            .set_timeout_with_callback_and_timeout_and_arguments_0(retry.unchecked_ref(), RETRY_MS);
    }
}

/// Follow the window: the browser is the display, so its size is the screen
/// resolution and a resized window is a mode change. Floating windows keep
/// their size through it; maximized and snapped ones are fitted to the new one.
fn follow_window(transport: Rc<WebSocketTransport>, scene: Scene) {
    let listener = Closure::<dyn FnMut()>::new(move || {
        note_page_resize(&scene);
        if let Some(size) = window_size()
            && let Ok(frame) = encode(&ClientMessage::Resize {
                size,
                scale: pixel_ratio(),
                screen: screen_size(),
                maximized: maximized_size(false),
                framed: maximized_size(true),
            })
        {
            transport.send(&frame);
        }
        let snapped: Vec<_> = scene
            .windows
            .with_untracked(|ws| ws.iter().filter_map(|w| Some((w.id, w.snap?))).collect());
        for (id, zone) in snapped {
            scene.apply_snap(id, zone, &transport);
        }
        // A page for one window sizes that window and nothing else, and the
        // desktop's `Resize` above is not for it: the window is maximized to
        // this page again, or it stayed at the old size and was scaled.
        if let Some(solo) = crate::scene::solo_window()
            && scene.is_maximized(solo)
        {
            scene.set_maximized_with_transport(solo, true, &transport);
        }
    });
    if let Some(window) = web_sys::window() {
        let _ =
            window.add_event_listener_with_callback("resize", listener.as_ref().unchecked_ref());
    }
    listener.forget();
}

/// How long after its last resize a page waits for windows of the new size
/// before it scales one that is still bigger than the page.
const PAGE_RESIZE_SETTLE_MS: i32 = 1500;

/// The page is being resized: no window is scaled to fit until it has been
/// still for [`PAGE_RESIZE_SETTLE_MS`].
fn note_page_resize(scene: &Scene) {
    let page_size = scene.page_size;
    let generation = page_size.get_untracked().0 + 1;
    page_size.set((generation, true));
    let settled = Closure::once_into_js(move || {
        if page_size.get_untracked().0 == generation {
            page_size.set((generation, false));
        }
    });
    if let Some(window) = web_sys::window() {
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            settled.unchecked_ref(),
            PAGE_RESIZE_SETTLE_MS,
        );
    }
}

/// A layout picked in the settings applies at once. The first run is the
/// stored one, which the connection sends itself once it opens.
fn follow_keymap(transport: Rc<WebSocketTransport>, settings: Settings) {
    Effect::new(move |first: Option<()>| {
        settings.layout.track();
        settings.variant.track();
        if first.is_some() {
            send_keymap(&transport, settings, true);
        }
    });
}

/// Animation frames timed to measure the display's refresh: two seconds at
/// 60 Hz.
const REFRESH_SAMPLES: usize = 120;

/// A page's first seconds are not its steady state. On a 200 Hz screen Chromium
/// has been seen ramping animation frames from 60 up to about 160 Hz after load
/// and then settling back at 60; measured inside the ramp, the compositor ticked
/// at 200 Hz for the whole session, three times the frames, bytes and encoder
/// time the browser ever showed.
const REFRESH_WARMUP_MS: f64 = 3000.0;

/// Between measurements, so a screen that changes rate (a window dragged to
/// another monitor, a power mode) is followed.
const REFRESH_REPEAT_MS: i32 = 5000;

/// A change smaller than this is jitter, not a different screen.
const REFRESH_TOLERANCE: f64 = 0.03;

/// Milliseconds on the browser's monotonic clock.
fn performance_now() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |performance| performance.now())
}

/// What the last measurements were and what the compositor was last told.
#[derive(Default)]
struct RefreshState {
    previous: Cell<u32>,
    sent: Cell<u32>,
}

/// The rate to tell the compositor, if it is not already what it has.
///
/// The first measurement is taken as it comes. After that the rate only moves
/// once two measurements in a row agree: a page that is busy, or being
/// throttled, takes animation frames at 36 Hz for a few seconds on a 60 Hz
/// screen, and following that down cut the frame rate for as long as it lasted.
/// The lower of the pair is used, since a wrongly high tick costs bandwidth and
/// encoder time every frame and a wrongly low one only caps the frame rate.
fn refresh_to_send(measured: u32, previous: u32, sent: u32) -> Option<u32> {
    if previous == 0 {
        return Some(measured);
    }
    if f64::from(measured.abs_diff(previous)) > f64::from(previous) * REFRESH_TOLERANCE {
        return None;
    }
    let candidate = measured.min(previous);
    (f64::from(candidate.abs_diff(sent)) > f64::from(sent) * REFRESH_TOLERANCE).then_some(candidate)
}

/// Time animation frames and tell the compositor the display's refresh, which
/// it paces frame callbacks to, then do it again every few seconds.
///
/// A hidden page gets no animation frames, so a tab opened in the background
/// measures once it is first shown, and the compositor assumes 60 Hz until
/// then. Frames before `from` are the page still settling and are not counted.
fn measure_refresh(
    transport: Rc<WebSocketTransport>,
    state: Rc<RefreshState>,
    mut stamps: Vec<f64>,
    from: f64,
) {
    request_animation_frame(move || {
        if performance_now() >= from {
            stamps.push(performance_now());
        }
        if stamps.len() < REFRESH_SAMPLES {
            return measure_refresh(transport, state, stamps, from);
        }
        let deltas: Vec<f64> = stamps.windows(2).map(|pair| pair[1] - pair[0]).collect();
        let mut sorted = deltas.clone();
        sorted.sort_by(f64::total_cmp);
        let typical = sorted[sorted.len() / 2];
        // The mean of the frames near the median: the median alone carries the
        // callback's jitter, and a frame the page was too busy to take is a
        // skipped refresh, not a slow screen.
        let near: Vec<f64> = deltas
            .into_iter()
            .filter(|delta| (delta - typical).abs() < typical * 0.25)
            .collect();
        #[allow(clippy::cast_precision_loss)]
        let interval = near.iter().sum::<f64>() / near.len() as f64;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let measured = (1_000_000.0 / interval).round() as u32;
        if interval > 0.0 {
            let previous = state.previous.replace(measured);
            if let Some(millihertz) = refresh_to_send(measured, previous, state.sent.get())
                && let Ok(frame) = encode(&ClientMessage::RefreshRate { millihertz })
            {
                transport.send(&frame);
                state.sent.set(millihertz);
            }
        }
        let again = Closure::once_into_js(move || {
            measure_refresh(transport, state, Vec::new(), 0.0);
        });
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                again.unchecked_ref(),
                REFRESH_REPEAT_MS,
            );
        }
    });
}

/// Tell the compositor which xkb layout to read keys with. An empty one is
/// only worth sending as a change back to the host's.
fn send_keymap(transport: &WebSocketTransport, settings: Settings, changed: bool) {
    if !changed && settings.layout.with_untracked(String::is_empty) {
        return;
    }
    // What the keys followed is replaced, so the next one says it again.
    crate::input::forget_followed_layout();
    if let Ok(frame) = encode(&ClientMessage::SetKeymap {
        layout: settings.layout.get_untracked().trim().to_owned(),
        variant: settings.variant.get_untracked().trim().to_owned(),
    }) {
        transport.send(&frame);
    }
}

#[cfg(test)]
mod tests {
    use super::refresh_to_send;

    #[test]
    fn the_first_measurement_is_sent() {
        assert_eq!(refresh_to_send(144_000, 0, 0), Some(144_000));
    }

    #[test]
    fn one_odd_measurement_moves_nothing() {
        // A dip to 36 Hz on a 60 Hz screen, and the spike back up from it.
        assert_eq!(refresh_to_send(36_000, 60_000, 60_000), None);
        assert_eq!(refresh_to_send(200_000, 60_000, 60_000), None);
    }

    #[test]
    fn two_that_agree_move_it_either_way() {
        assert_eq!(refresh_to_send(36_100, 36_000, 60_000), Some(36_000));
        assert_eq!(refresh_to_send(200_100, 199_900, 60_000), Some(199_900));
    }

    #[test]
    fn jitter_is_not_a_change() {
        assert_eq!(refresh_to_send(60_500, 59_900, 60_000), None);
    }
}
