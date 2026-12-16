//! The desktop shell: the root component, and the pointer-lock, fullscreen and
//! client-driven-move plumbing that only the root element sees.

#![allow(clippy::too_many_lines)]

use std::collections::HashMap;
use std::rc::Rc;

use leptos::html::Main;
use leptos::prelude::*;
use web_sys::PointerEvent;
use webland_core::{Size, SurfaceId};
use webland_protocol::{ClientMessage, encode};

use crate::latency::Latency;
use crate::scene::{
    CursorArt, Scene, SnapZone, WindowState, back_link, desktop_bounds, pixel_ratio, pixels,
    solo_window, whole_blocks,
};

use super::chrome::{AltTabModal, ToastContainer};
use super::connect::connect;
use super::panel::Panel;
use super::window::Window;
use super::{capture, drag, marquee, wallpaper};

/// How much of the desktop a newly opened window takes up.
const WINDOW_FRACTION: f64 = 0.62;

/// The size to configure client windows at, in device pixels.
///
/// Device pixels, not CSS pixels: on a `HiDPI` screen each CSS pixel covers
/// `devicePixelRatio` real ones, so a surface rendered in CSS pixels gets
/// stretched to fit and looks soft. Rendering at the real count is what keeps it
/// sharp.
///
/// A fraction of the browser window rather than all of it, because these are
/// windows on a desktop now: at full size every one would cover the shell and
/// each other, and there would be nothing to drag.
pub fn window_size() -> Option<Size> {
    let window = web_sys::window()?;
    let ratio = pixel_ratio();
    let width = window.inner_width().ok()?.as_f64()? * ratio * WINDOW_FRACTION;
    let height = window.inner_height().ok()?.as_f64()? * ratio * WINDOW_FRACTION;
    // Whole macroblocks: a client that takes the size it is configured at is
    // then encoded without padding, and padding is what Firefox's hardware
    // decoder paints as a green strip (see `whole_blocks`).
    Some(Size {
        width: whole_blocks(pixels(width)),
        height: whole_blocks(pixels(height)),
    })
}

/// The desktop the browser shows, panel excluded, in device pixels: the
/// output a screen capture covers and a layer surface is laid out on.
pub fn screen_size() -> Size {
    let ratio = pixel_ratio();
    let (width, height) = desktop_bounds();
    Size {
        width: pixels(width * ratio),
        height: pixels(height * ratio),
    }
}

#[component]
pub fn Desktop() -> impl IntoView {
    let status = RwSignal::new(String::from("connecting…"));
    let latency = Rc::new(Latency::new());
    let scene = Scene::new(latency.clone());
    let transport = connect(status, scene.clone());

    let windows = scene.windows;
    // A page for one window draws that one and what hangs off it; the others
    // are still known, and sized by whoever shows the whole desktop.
    let solo = solo_window();
    let ids = Memo::new(move |_| {
        windows.with(|all| {
            all.iter()
                .filter(|w| solo.is_none_or(|solo| shown_with(all, w.id, solo)))
                .map(|w| w.id)
                .collect::<Vec<_>>()
        })
    });
    let closed = Memo::new(move |_| {
        solo.is_some_and(|solo| {
            windows.with(|all| !all.is_empty() && !all.iter().any(|w| w.id == solo))
        })
    });
    let desktop_ref: NodeRef<Main> = NodeRef::new();
    // Pointer and keyboard forwarding lives on the desktop element and routes by
    // event target, so a window that opens later needs no wiring of its own.
    // The window chrome handles raising, focus, dragging and closing itself.
    {
        let transport = transport.clone();
        let latency = latency.clone();
        let scene_wire = scene.clone();
        Effect::new(move |_| {
            if let Some(desktop) = desktop_ref.get()
                && let Some(transport) = transport.clone()
            {
                crate::input::wire(&desktop, &scene_wire, &transport, &latency);
            }
        });
    }
    // `Rc` and the web-sys types behind it are not `Send`, which Leptos's
    // reactive graph requires of anything a view closure captures. Local storage
    // is the escape hatch for exactly this, and it makes the handles `Copy`.
    let scene = StoredValue::new_local(scene);
    let transport = StoredValue::new_local(transport);

    // Whatever this browser last chose, back on the desktop before the first
    // window arrives.
    scene.with_value(|scene| scene.wallpaper.set(wallpaper::load()));
    let wallpaper = scene.with_value(|scene| scene.wallpaper);

    let captured = scene.with_value(|scene| scene.captured);
    let virtual_cursor = scene.with_value(|scene| scene.virtual_cursor);
    let cursor_icon = scene.with_value(|scene| scene.cursor_icon);
    capture::watch(scene);

    // When switching workspaces, proactively wake up visible windows on the new workspace
    // by acknowledging their latest frame, immediately stepping the compositor's FrameClock
    // out of the throttled idle pace.
    Effect::new(move |_| {
        let current_ws = scene.with_value(|s| s.workspace.get());
        if let Some(transport) = transport.get_value() {
            scene.with_value(|s| {
                // Untracked: the workspace is what this effect watches. Reading
                // the window list reactively made it re-run on every pixel of
                // every drag, acking a frame for every visible window at 60Hz
                // down a socket that had nothing to say.
                s.windows.with_untracked(|windows| {
                    for w in windows {
                        if w.parent.is_none()
                            && w.workspace == current_ws
                            && !w.minimized
                            && let Ok(frame) = encode(&ClientMessage::FramePresented {
                                id: SurfaceId(w.id),
                            })
                        {
                            transport.send(&frame);
                        }
                    }
                });
            });
        }
    });

    // Tell the compositor which surfaces nobody can see, so it can idle them.
    // Tracked on the window list and the workspace, which is every way a window
    // is hidden or comes back; it re-runs on every pixel of a drag, so what it
    // remembers is the last state sent and it says nothing unless one changed.
    // A page says so for every window it learns of, visible or not, because the
    // compositor keeps what the last page told it and decoders ask for keyframes
    // mid-session, so nothing on its side can tell a new page from a busy one.
    Effect::new(move |sent: Option<HashMap<u64, bool>>| {
        let mut sent = sent.unwrap_or_default();
        let Some(transport) = transport.get_value() else {
            return sent;
        };
        scene.with_value(|s| {
            let _ = s.workspace.get();
            let ids: Vec<u64> = s
                .windows
                .with(|windows| windows.iter().map(|w| w.id).collect());
            for id in ids {
                let visible = s.is_visible(SurfaceId(id));
                if sent.insert(id, visible) != Some(visible)
                    && let Ok(frame) = encode(&ClientMessage::SurfaceVisible {
                        id: SurfaceId(id),
                        visible,
                    })
                {
                    transport.send(&frame);
                }
            }
            sent.retain(|id, _| {
                s.windows
                    .with_untracked(|ws| ws.iter().any(|w| w.id == *id))
            });
        });
        sent
    });

    let drag = drag::ClientDrag::new(scene, transport);
    let marquee = marquee::DesktopMarquee::new(desktop_ref, scene);

    view! {
        <main node_ref=desktop_ref id="webland-desktop"
              style=move || wallpaper::style(wallpaper.get().as_ref())
              on:pointerdown=move |event: PointerEvent| marquee.down(&event)
              on:pointermove=move |event: PointerEvent| {
                  drag.moved(&event);
                  marquee.moved(&event);
              }
              on:pointerup=move |event: PointerEvent| {
                  drag.dropped();
                  marquee.up(&event);
              }
              on:pointercancel=move |_event: PointerEvent| {
                  drag.dropped();
                  marquee.cancel();
              }>
            {move || {
                marquee.rect().map(|rect| {
                    view! {
                        <div
                            class="desktop-marquee-box"
                            style=format!(
                                "left: {:.0}px; top: {:.0}px; width: {:.0}px; height: {:.0}px;",
                                rect.x, rect.y, rect.width, rect.height
                            )
                        />
                    }
                })
            }}
            <div
                class=move || cursor_class(scene, &cursor_icon.get())
                style=move || cursor_style(scene, captured.get(), virtual_cursor.get())
            />
            <p class="status" style=move || if captured.get() { "display: none;" } else { "" }>
                {move || status.get()}
            </p>
            {move || {
                scene.with_value(|s| {
                    s.snap_preview.get().map(|zone| {
                        let class = match zone {
                            SnapZone::Maximize => "snap-preview maximize",
                            SnapZone::Left => "snap-preview left",
                            SnapZone::Right => "snap-preview right",
                        };
                        view! { <div class=class /> }
                    })
                })
            }}
            // Iterate ids, not states. `<For>` rebuilds a row whenever its item
            // value changes, and rebuilding a row means a brand new <canvas>,
            // leaving the renderer drawing into the detached one it captured,
            // which succeeds and shows nothing. An id never changes, so the row
            // is built once and everything inside it updates reactively.
            <For each=move || ids.get() key=|id| *id let:id>
                <Window id=id scene=scene transport=transport />
            </For>
            {move || {
                closed.get().then(|| {
                    let (said, back) = closed_words();
                    view! {
                        <p class="status closed">
                            {said}" "<a href=back_link()>{back}</a>
                        </p>
                    }
                })
            }}
            <Panel scene=scene transport=transport />
            <AltTabModal scene=scene transport=transport />
            <ToastContainer scene=scene transport=transport />
        </main>
    }
}

/// What a page for one window says once that window is gone, in the
/// browser's language where there is a translation.
fn closed_words() -> (&'static str, &'static str) {
    if crate::scene::russian() {
        ("Окно закрыто.", "← Назад")
    } else {
        ("This window has been closed.", "← Back")
    }
}

/// Whether window `id` is `solo` or hangs off it: a menu of a menu of it, say,
/// or a dialog it opened ("Save as", a bookmark's editor) and that dialog's
/// menus. The chain is the compositor's to report, and a broken one ends the
/// search.
fn shown_with(all: &[WindowState], id: u64, solo: u64) -> bool {
    let mut at = id;
    for _ in 0..16 {
        if at == solo {
            return true;
        }
        let Some(window) = all.iter().find(|w| w.id == at) else {
            return false;
        };
        let Some(parent) = window
            .parent
            .map(|anchor| anchor.parent.0)
            .or(window.transient_for)
        else {
            return false;
        };
        at = parent;
    }
    false
}

/// Where the virtual cursor is drawn, and whether it is drawn at all: not while
/// the real pointer is loose, and not while a client holds it for its own
/// camera or has hidden it over its window, since that client draws its own
/// crosshair.
fn cursor_style(
    scene: StoredValue<Scene, LocalStorage>,
    captured: bool,
    at: Option<(f64, f64)>,
) -> String {
    let grabbed = scene.with_value(|scene| {
        scene
            .windows
            .with(|ws| ws.iter().any(|w| w.pointer_locked && !w.minimized))
    });
    let hidden = scene.with_value(|scene| scene.cursor_icon.get() == "none");
    if !captured || grabbed || hidden {
        return String::from("display: none;");
    }
    let (cx, cy) = at.unwrap_or_else(|| {
        let (w, h) = crate::input::viewport();
        (w / 2.0, h / 2.0)
    });
    let art = cursor_art(scene).map_or_else(String::new, |art| {
        // Hung by its hotspot, which is the pixel the theme says the pointer
        // actually points at: an arrow's tip, a text bar's middle.
        format!(
            "background-image:url({}); background-size:{}px {}px; width:{}px; height:{}px;              margin-left:-{}px; margin-top:-{}px;",
            art.url,
            art.width,
            art.height,
            art.width,
            art.height,
            art.hotspot_x,
            art.hotspot_y,
        )
    });
    format!("transform: translate3d({cx:.1}px, {cy:.1}px, 0); display: block; {art}")
}

/// The theme's picture for the shape being drawn, or its `default` where the
/// theme has no such shape.
fn cursor_art(scene: StoredValue<Scene, LocalStorage>) -> Option<CursorArt> {
    scene.with_value(|scene| {
        let shape = scene.cursor_icon.get();
        scene.cursors.with(|cursors| {
            cursors
                .get(&shape)
                .or_else(|| cursors.get("default"))
                .cloned()
        })
    })
}

/// A host with no cursor theme leaves the stylesheet to draw the pointer, which
/// it only does for `fallback`: the theme's own picture is the one to use
/// wherever there is one.
fn cursor_class(scene: StoredValue<Scene, LocalStorage>, shape: &str) -> String {
    let themed = cursor_art(scene).is_some();
    let fallback = if themed { "" } else { " fallback" };
    format!("virtual-cursor {shape}{fallback}")
}
