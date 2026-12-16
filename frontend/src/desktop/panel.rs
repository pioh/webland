//! The panel: one button per open window on this workspace, the launcher, the
//! workspace switcher, an overflow tray holding the session's own toggles, and
//! a clock.
//!
//! With windows stacked on top of each other a buried one is unreachable, so the
//! task buttons are what make more than two of them usable at all. Raising from
//! here is browser state like any other stacking change; only the focus that
//! comes with it reaches the compositor.

use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::protocol::WebSocketTransport;
use crate::scene::Scene;

use super::launcher::Launcher;
use super::overflow::Overflow;
use super::stats::Stats;
use super::systray::SystemTray;
use super::tasks::Tasks;

/// How many workspaces there are. Fixed at the usual four: a count nobody
/// changes is not a setting, and empty ones cost nothing.
pub const WORKSPACES: u32 = 4;

#[component]
pub fn Panel(
    scene: StoredValue<Scene, LocalStorage>,
    transport: StoredValue<Option<Rc<WebSocketTransport>>, LocalStorage>,
) -> impl IntoView {
    let current = scene.with_value(|scene| scene.workspace);
    let open = scene.with_value(|scene| scene.launcher_open);
    let settings = scene.with_value(|scene| scene.settings);
    let clock = RwSignal::new(now());
    // A minute is the resolution shown, so that is the resolution ticked.
    {
        let listener = Closure::<dyn FnMut()>::new(move || clock.set(now()));
        if let Some(window) = web_sys::window() {
            let _ = window.set_interval_with_callback_and_timeout_and_arguments_0(
                listener.as_ref().unchecked_ref(),
                10_000,
            );
        }
        listener.forget();
    }

    // As the shortcut does: switched without the keyboard, keys went on to a
    // window on the workspace just left, out of sight.
    let switch_workspace = move |n: u32| {
        open.set(false);
        if let Some(transport) = transport.get_value() {
            scene.with_value(|s| crate::input::switch_workspace(s, &transport, n));
        }
    };

    refit_when_toggled(settings.hide_panel);

    view! {
        {move || {
            open.get().then(|| {
                view! { <div class="launcher-backdrop" on:pointerdown=move |_| open.set(false) /> }
            })
        }}
        <button
            class="panel-reveal"
            class:shown=move || settings.hide_panel.get()
            title="Show the bottom bar"
            aria-label="Show the bottom bar"
            on:pointerdown=move |_| settings.hide_panel.set(false)
        >
            <i class="fa-solid fa-chevron-up"></i>
        </button>
        <footer id="webland-panel" style:display=move || if settings.hide_panel.get() { "none" } else { "" }>
            <button
                class="launch"
                class:active=move || open.get()
                title="Applications"
                aria-label="Applications"
                on:pointerdown=move |e: web_sys::PointerEvent| {
                    e.prevent_default();
                    open.update(|open| *open = !*open);
                }
                on:mousedown=move |e: web_sys::MouseEvent| {
                    e.prevent_default();
                }
            >
                <i class="fa-solid fa-grip"></i>
            </button>
            <Launcher open=open scene=scene transport=transport />
            <HomeButton />
            <div class="workspaces">
                <For each=move || 0..WORKSPACES key=|n| *n let:n>
                    <button
                        class="workspace"
                        class:here=move || current.get() == n
                        data-workspace=n.to_string()
                        title="Workspace: drop a window here to send it"
                        on:pointerdown=move |_| switch_workspace(n)
                    >
                        {(n + 1).to_string()}
                    </button>
                </For>
            </div>
            <Tasks scene=scene transport=transport />
            <SystemTray scene=scene transport=transport />
            // Hidden, not unmounted: the stats keep an interval of their own.
            <span style:display=move || if settings.show_stats.get() { "" } else { "none" }>
                <Stats scene=scene transport=transport />
            </span>
            <Overflow scene=scene transport=transport />
            <span class="clock">
                {move || {
                    let (hours, minutes) = clock.get();
                    if settings.clock_24h.get() {
                        format!("{hours:02}:{minutes:02}")
                    } else {
                        let suffix = if hours < 12 { "AM" } else { "PM" };
                        format!("{}:{minutes:02} {suffix}", (hours + 11) % 12 + 1)
                    }
                }}
            </span>
            <button
                class="panel-btn"
                title="Hide the bottom bar"
                aria-label="Hide the bottom bar"
                on:pointerdown=move |_| {
                    open.set(false);
                    settings.hide_panel.set(true);
                }
            >
                <i class="fa-solid fa-chevron-down"></i>
            </button>
        </footer>
    }
}

/// The way back to the server's home page, a list of windows behind a proxy,
/// where the server has one.
#[component]
fn HomeButton() -> impl IntoView {
    crate::scene::has_home().then(|| {
        let label = if crate::scene::russian() {
            "Все окна"
        } else {
            "All windows"
        };
        view! {
            <a class="panel-btn panel-home" href="/" title=label aria-label=label>
                <i class="fa-solid fa-table-cells-large"></i>
                {label}
            </a>
        }
    })
}

/// The desktop's usable height is the panel's, so what is maximized or snapped
/// has to be fitted again once the panel has appeared or gone. The resize
/// handler does exactly that; a window resizing is the same event.
fn refit_when_toggled(hidden: RwSignal<bool>) {
    Effect::new(move |first: Option<()>| {
        hidden.track();
        if first.is_some() {
            request_animation_frame(|| {
                if let (Some(window), Ok(event)) =
                    (web_sys::window(), web_sys::Event::new("resize"))
                {
                    let _ = window.dispatch_event(&event);
                }
            });
        }
    });
}

/// Wall clock as hours and minutes, for the panel.
fn now() -> (u32, u32) {
    let date = js_sys::Date::new_0();
    (date.get_hours(), date.get_minutes())
}
