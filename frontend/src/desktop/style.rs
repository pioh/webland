//! Where a window and its canvas are drawn, computed from the scene's signal.
//!
//! Read through the signal rather than a prop. `<For>` is keyed by id, so a
//! window whose title or position changes is not rebuilt; a prop is a snapshot
//! from the moment the row first appeared, and a static style attribute would
//! leave dragging visibly doing nothing.

use leptos::prelude::*;
use webland_protocol::Anchor;

use crate::scene::{Scene, WindowState, desktop_bounds, frame_size, pixel_ratio, solo_window};

/// How far past the desktop a window may reach before it is shrunk to fit:
/// a window sized to this very page overhangs by its border and its rounding
/// to whole macroblocks, and shrinking it for that would only blur it.
const FIT_SLACK: f64 = 16.0;

/// A window someone else sized, bigger than this page's desktop, drawn whole:
/// the scale that fits it, and where its corner goes. A page for one window
/// centres it; on the desktop it stays where it is. `None` when it fits as it
/// is.
///
/// Only the picture is scaled. A click is mapped from the canvas's own
/// coordinates, which a transform leaves as they were, so it lands where it
/// was aimed.
///
/// Not while this page is being resized, nor for a moment after. The page
/// that sizes the window has asked for a new size by then, and the window
/// is still the old one until the client draws again: scaled to fit, it
/// shrank once by the scale and again when the smaller window came, and grew
/// back only after. A page that does not size it fits it once that settles.
fn fit(scene: StoredValue<Scene, LocalStorage>, window: &WindowState) -> Option<(f64, f64, f64)> {
    let (_, resizing) = scene.with_value(|scene| scene.page_size.get());
    if resizing {
        return None;
    }
    let (width, height) = frame_size(window.width, window.height, window.decorated);
    let (room_w, room_h) = desktop_bounds();
    if width <= room_w + FIT_SLACK && height <= room_h + FIT_SLACK {
        return None;
    }
    let scale = (room_w / width).min(room_h / height).min(1.0);
    if solo_window().is_some() {
        Some((
            scale,
            (room_w - width * scale) / 2.0,
            (room_h - height * scale) / 2.0,
        ))
    } else {
        Some((scale, f64::from(window.x), f64::from(window.y)))
    }
}

/// The CSS that draws a box at `scale` from its corner.
fn scaled(scale: f64) -> String {
    if (scale - 1.0).abs() < f64::EPSILON {
        String::new()
    } else {
        format!("transform:scale({scale}); transform-origin:0 0;")
    }
}

/// The window's current state, or `None` once it has been destroyed.
pub fn state(scene: StoredValue<Scene, LocalStorage>, id: u64) -> Option<WindowState> {
    scene.with_value(|scene| {
        scene
            .windows
            .with(|ws| ws.iter().find(|w| w.id == id).cloned())
    })
}

pub fn title(scene: StoredValue<Scene, LocalStorage>, id: u64) -> String {
    state(scene, id).map_or_default(|w| w.title)
}

/// The window frame's box.
///
/// Hidden with `display`, never unmounted: tearing the row down would take the
/// canvas with it and leave the renderer drawing into a detached one, which
/// succeeds and shows nothing ever after. Another workspace hides a window
/// exactly as minimizing does, and for the same reason.
///
/// Limitation: a hidden window goes on streaming, and off-screen surfaces are the
/// encode cost the roadmap's risk table flags. Tell the compositor to stop
/// sending them if window count starts to hurt.
pub fn frame(scene: StoredValue<Scene, LocalStorage>, id: u64, workspace: u32) -> String {
    let Some(window) = state(scene, id) else {
        return String::new();
    };
    let ratio = pixel_ratio();
    // Over everything but the shell's own layers, on whichever workspace is up.
    if let Some((x, y)) = window.overlay {
        return format!(
            "left:{}px; top:{}px; z-index:2147480000; width:{}px;",
            f64::from(x) / ratio,
            f64::from(y) / ratio,
            f64::from(window.width) / ratio,
        );
    }
    // A popup hangs off the window that opened it: placed where that window is
    // now, not where it was when the client asked, and hidden whenever its
    // parent is. Read reactively, so dragging the parent drags the menu with it.
    if let Some(anchor) = window.parent
        && let Some((x, y, z, root, scale)) = anchored(scene, anchor)
    {
        return format!(
            "left:{x}px; top:{y}px; z-index:{z}; width:{}px; {}{}",
            f64::from(window.width) / ratio,
            hidden(&root, workspace),
            scaled(scale),
        );
    }
    let (scale, x, y) =
        fit(scene, &window).unwrap_or((1.0, f64::from(window.x), f64::from(window.y)));
    format!(
        "left:{x}px; top:{y}px; z-index:{}; width:{}px; {}{}",
        window.z,
        f64::from(window.width) / ratio,
        hidden(&window, workspace),
        scaled(scale),
    )
}

/// Where a popup goes, in CSS pixels, its stacking, the window at the root
/// of its menus, and the scale that window is drawn at, which the popup takes
/// too. A submenu hangs off a menu, whose own `x`, `y` and `z` are never set:
/// read as the parent's, they drew every submenu near the desktop's corner,
/// under every window.
fn anchored(
    scene: StoredValue<Scene, LocalStorage>,
    anchor: Anchor,
) -> Option<(f64, f64, i32, WindowState, f64)> {
    let parent = state(scene, anchor.parent.0)?;
    let (x, y, z, root, scale) = if let Some(up) = parent.parent {
        anchored(scene, up)?
    } else {
        let (scale, x, y) =
            fit(scene, &parent).unwrap_or((1.0, f64::from(parent.x), f64::from(parent.y)));
        (x, y, parent.z, parent, scale)
    };
    let ratio = pixel_ratio();
    Some((
        x + f64::from(anchor.x) / ratio * scale,
        y + f64::from(anchor.y) / ratio * scale,
        z + 1,
        root,
        scale,
    ))
}

fn hidden(window: &WindowState, workspace: u32) -> &'static str {
    if window.minimized || window.workspace != workspace {
        "display:none;"
    } else {
        ""
    }
}

/// The box the canvas sits in, which is the window.
pub fn surface(scene: StoredValue<Scene, LocalStorage>, id: u64) -> String {
    state(scene, id).map_or_else(String::new, |w| {
        let ratio = pixel_ratio();
        format!(
            "width:{}px; height:{}px;",
            f64::from(w.width) / ratio,
            f64::from(w.height) / ratio,
        )
    })
}

/// The canvas itself, which is the whole streamed image, bigger than the window
/// for a client that drew a shadow around itself, and offset so the window's
/// corner lands in the corner.
///
/// A resize drag scales both, stretching the last frame until the client answers
/// at the new size: the same stretch, applied to a picture that is now only
/// partly on show.
pub fn canvas(scene: StoredValue<Scene, LocalStorage>, id: u64, cursor: &str) -> String {
    state(scene, id).map_or_else(String::new, |w| {
        let ratio = pixel_ratio();
        let sx = f64::from(w.width) / f64::from(w.content.width.max(1));
        let sy = f64::from(w.height) / f64::from(w.content.height.max(1));
        let (image_w, image_h) = w.image;
        // The cursor rides on the canvas rather than the desktop, so it is the
        // client's over a client's pixels and the shell's everywhere else; the
        // titlebar's grab hand, the resize handles' arrows.
        format!(
            "cursor:{cursor}; width:{}px; height:{}px; left:{}px; top:{}px;",
            f64::from(image_w) * sx / ratio,
            f64::from(image_h) * sy / ratio,
            -f64::from(w.content.x) * sx / ratio,
            -f64::from(w.content.y) * sy / ratio,
        )
    })
}
