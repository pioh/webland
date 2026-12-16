//! What the desktop is costing on the wire, at the end of the panel.
//!
//! Every window is a video stream, so bandwidth is the number that decides
//! whether Webland is usable over a given link, and the only way to find out
//! today is a terminal on the other machine. A rate in the panel makes the cost
//! of a habit (a full-screen video, four windows animating at once) visible
//! while it is being formed.
//!
//! Down is frames arriving, up is input and acks going back, both measured on
//! the socket itself rather than estimated from anything.

use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::protocol::WebSocketTransport;
use crate::scene::Scene;

/// How often the rate is recomputed. A second: short enough to answer "what did
/// that just cost", long enough that the number can be read.
const INTERVAL_MS: i32 = 1000;

#[component]
pub fn Stats(
    scene: StoredValue<Scene, LocalStorage>,
    transport: StoredValue<Option<Rc<WebSocketTransport>>, LocalStorage>,
) -> impl IntoView {
    let rates = RwSignal::new((0.0, 0.0));
    let latency = scene.with_value(|scene| scene.latency.clone());
    let photon = RwSignal::new(None);
    let traffic = transport.with_value(|t| t.as_ref().map(|t| t.traffic()))?;

    let clock = || {
        web_sys::window()
            .and_then(|window| window.performance())
            .map_or(0.0, |performance| performance.now())
    };
    let mut last = (traffic.totals(), clock());
    let tick = Closure::<dyn FnMut()>::new(move || {
        let now = (traffic.totals(), clock());
        // Measured, not assumed: a hidden tab's timers are throttled to as
        // little as once a minute, and a minute's bytes over one second read
        // as sixty times the rate.
        let seconds = (now.1 - last.1) / 1000.0;
        if seconds <= 0.0 {
            return;
        }
        // Saturating, because the totals are `u64`: subtracting them the wrong
        // way round is not a small negative number, it is an enormous positive
        // one, and the panel would report gigabytes a second.
        rates.set((
            bytes_per_second(now.0.0.saturating_sub(last.0.0), seconds),
            bytes_per_second(now.0.1.saturating_sub(last.0.1), seconds),
        ));
        last = now;
        photon.set(latency.summary());
    });
    if let Some(window) = web_sys::window() {
        let _ = window.set_interval_with_callback_and_timeout_and_arguments_0(
            tick.as_ref().unchecked_ref(),
            INTERVAL_MS,
        );
    }
    tick.forget();

    Some(view! {
        <span class="stats" title="Protocol traffic: down is frames, up is input">
            {move || {
                let (down, up) = rates.get();
                view! {
                    <i class="fa-solid fa-arrow-down"></i>
                    " " {rate(down)} " "
                    <i class="fa-solid fa-arrow-up"></i>
                    " " {rate(up)}
                }
            }}
        </span>
        {move || photon.get().map(|(median, worst, samples)| view! {
            <span class="stats photon" title=format!(
                "Input to photon: from a key or click to the next frame of the focused window; input with no such frame within 1 s is not counted. {median:.0} ms median, {worst:.0} ms worst ({samples} samples)"
            )>
                {format!("{median:.0} ms")}
            </span>
        })}
    })
}

/// Bytes per second, at the scale a person reads.
fn rate(bytes: f64) -> String {
    if bytes >= 1_000_000.0 {
        format!("{:.1} MB/s", bytes / 1_000_000.0)
    } else if bytes >= 1_000.0 {
        format!("{:.0} kB/s", bytes / 1_000.0)
    } else {
        format!("{bytes:.0} B/s")
    }
}

/// A byte count over a window, as a rate. Precision loss at these magnitudes is
/// a fraction of a byte per second.
#[allow(clippy::cast_precision_loss)]
fn bytes_per_second(bytes: u64, seconds: f64) -> f64 {
    bytes as f64 / seconds
}
