//! The panel's task buttons: one per window on this workspace.
//!
//! With windows stacked on top of each other a buried one is unreachable, so
//! these are what make more than two of them usable at all. Raising from here is
//! browser state like any other stacking change; only the focus that comes with
//! it reaches the compositor.

use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::PointerEvent;
use webland_core::SurfaceId;

use crate::input::present_and_focus;
use crate::protocol::WebSocketTransport;
use crate::scene::Scene;

#[component]
pub fn Tasks(
    scene: StoredValue<Scene, LocalStorage>,
    transport: StoredValue<Option<Rc<WebSocketTransport>>, LocalStorage>,
) -> impl IntoView {
    let windows = scene.with_value(|scene| scene.windows);
    let current = scene.with_value(|scene| scene.workspace);
    // The order the buttons were dragged into; windows not in it yet follow in
    // the order they opened.
    let order = RwSignal::new(Vec::<u64>::new());
    // The button pressed and where, until it is released; past a few pixels
    // of travel the press is a drag and not a click.
    let pressed = StoredValue::new(None::<(u64, f64)>);
    let dragging = RwSignal::new(None::<u64>);

    let click = move |id: u64| activate(scene, transport, id);

    let down = move |event: PointerEvent, id: u64| {
        if event.button() == 0 {
            pressed.set_value(Some((id, event.client_x())));
        }
    };
    let moved = move |event: PointerEvent| {
        let Some((id, from)) = pressed.get_value() else {
            return;
        };
        // Released somewhere outside the strip, where no `pointerup` of ours
        // heard it.
        if event.buttons() == 0 {
            pressed.set_value(None);
            dragging.set(None);
            return;
        }
        if dragging.get_untracked().is_none() && (event.client_x() - from).abs() < DRAG_SLOP {
            return;
        }
        dragging.set(Some(id));
        let Some(over) = event
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            .and_then(|el| el.closest("[data-task]").ok().flatten())
        else {
            return;
        };
        let Some(target) = over.get_attribute("data-task").and_then(|t| t.parse().ok()) else {
            return;
        };
        let rect = over.get_bounding_client_rect();
        let after = event.client_x() > rect.left() + rect.width() / 2.0;
        let mut ids = sorted_ids(windows, order);
        if reorder(&mut ids, id, target, after) {
            order.set(ids);
        }
    };
    let up = move |id: u64| {
        let was_drag = dragging.get_untracked().is_some();
        pressed.set_value(None);
        dragging.set(None);
        if !was_drag {
            click(id);
        }
    };

    view! {
        <div class="tasks" on:pointermove=moved>
            // Only this workspace's windows. A task list showing every window on
            // every workspace is the thing workspaces exist to stop, and a menu
            // is not a window, so popups stay out of it whichever workspace they
            // are on.
            <For
                each=move || {
                    let mut list = windows
                        .get()
                        .into_iter()
                        .filter(|w| w.is_window() && w.workspace == current.get())
                        .collect::<Vec<_>>();
                    order.with(|order| list.sort_by_key(|w| rank(order, w.id)));
                    list
                }
                key=|window| (window.id, window.title.clone(), window.app_id.clone())
                let:window
            >
                <button
                    class="task"
                    class:active=move || scene.with_value(|s| s.focused.get() == Some(window.id))
                    class:dragging=move || dragging.get() == Some(window.id)
                    data-task=window.id.to_string()
                    on:pointerdown=move |event| down(event, window.id)
                    on:pointerup=move |_| up(window.id)
                    title=window.title.clone()
                >
                    {icon(scene, window.app_id.clone())}
                    <span class="task-title">{window.title.clone()}</span>
                </button>
            </For>
        </div>
    }
}

/// A click on a task: raise and focus its window, or hide it if it is already
/// the one in front.
fn activate(
    scene: StoredValue<Scene, LocalStorage>,
    transport: StoredValue<Option<Rc<WebSocketTransport>>, LocalStorage>,
    id: u64,
) {
    scene.with_value(|s| s.launcher_open.set(false));
    // A page for one window shows another by going to that window's page:
    // it draws one window only, so raising another here would show nothing.
    if let Some(solo) = crate::scene::solo_window() {
        if id != solo {
            crate::scene::go_to_window(id);
        }
        return;
    }
    let focused = scene.with_value(|s| s.focused.get() == Some(id));
    let minimized = scene.with_value(|s| {
        s.windows
            .with(|ws| ws.iter().find(|w| w.id == id).is_some_and(|w| w.minimized))
    });
    if focused && !minimized {
        // Clicking the active window hides it, and the one below it takes
        // the seat: a task button that does nothing on a second click looks
        // broken.
        if let Some(transport) = transport.get_value() {
            scene.with_value(|s| s.minimize(id, &transport));
        }
        return;
    }
    scene.with_value(|scene| {
        // The panel un-hides as well as raises.
        scene.set_minimized(id, false);
        scene.raise(SurfaceId(id));
    });
    if let Some(transport) = transport.get_value() {
        present_and_focus(&transport, id);
    }
}

/// The application icon for a window, if its client named an application the
/// launcher also knows about.
///
/// The match is on the `.desktop` file's basename, which is what `app_id` is
/// supposed to be, and often is not exactly: a client may report `Navigator`
/// or trail a `.desktop`, so the comparison is case-insensitive and settles for
/// one name ending in the other rather than demanding they be equal.
fn icon(scene: StoredValue<Scene, LocalStorage>, app_id: Option<String>) -> impl IntoView {
    let applications = scene.with_value(|scene| scene.applications);
    move || {
        let app_id = app_id.as_ref()?.to_lowercase();
        let icon = applications.with(|apps| {
            apps.iter()
                .find(|app| matches(&app.app_id.to_lowercase(), &app_id))
                .and_then(|app| app.icon.clone())
        })?;
        Some(view! { <img class="task-icon" src=icon alt="" /> })
    }
}

/// Whether a client's `app_id` names the same application as a `.desktop`
/// file's basename.
fn matches(stem: &str, app_id: &str) -> bool {
    let app_id = app_id.strip_suffix(".desktop").unwrap_or(app_id);
    if stem == app_id || stem.rsplit('.').next() == app_id.rsplit('.').next() {
        return true;
    }
    // A suffix match is how `org.gnome.Nautilus` finds `nautilus`, but on two
    // or three letters it is not a match, it is a coincidence.
    stem.len().min(app_id.len()) >= 4 && (stem.ends_with(app_id) || app_id.ends_with(stem))
}

/// How far a press may travel and still be a click, in CSS pixels.
const DRAG_SLOP: f64 = 5.0;

/// Where a window sits in the dragged order; ones never dragged go last, in
/// the order they opened (the sort is stable).
fn rank(order: &[u64], id: u64) -> usize {
    order.iter().position(|&o| o == id).unwrap_or(usize::MAX)
}

/// Every window's id, in the order the bar shows them.
fn sorted_ids(
    windows: RwSignal<Vec<crate::scene::WindowState>>,
    order: RwSignal<Vec<u64>>,
) -> Vec<u64> {
    let mut ids: Vec<u64> = windows.with_untracked(|ws| ws.iter().map(|w| w.id).collect());
    order.with_untracked(|order| ids.sort_by_key(|&id| rank(order, id)));
    ids
}

/// Move `dragged` to just before or after `target`. `false` if nothing moved.
fn reorder(ids: &mut Vec<u64>, dragged: u64, target: u64, after: bool) -> bool {
    if dragged == target {
        return false;
    }
    let before = ids.clone();
    let Some(from) = ids.iter().position(|&id| id == dragged) else {
        return false;
    };
    ids.remove(from);
    let Some(at) = ids.iter().position(|&id| id == target) else {
        *ids = before;
        return false;
    };
    ids.insert(if after { at + 1 } else { at }, dragged);
    *ids != before
}

#[cfg(test)]
mod tests {
    use super::reorder;

    #[test]
    fn a_dragged_task_lands_beside_the_one_it_is_dropped_on() {
        let mut ids = vec![1, 2, 3, 4];
        assert!(reorder(&mut ids, 1, 3, true));
        assert_eq!(ids, [2, 3, 1, 4]);
        assert!(reorder(&mut ids, 4, 2, false));
        assert_eq!(ids, [4, 2, 3, 1]);
        // Already there: nothing to redraw.
        assert!(!reorder(&mut ids, 2, 3, false));
        assert!(!reorder(&mut ids, 2, 2, true));
        assert!(!reorder(&mut ids, 9, 2, true));
        assert_eq!(ids, [4, 2, 3, 1]);
    }
}
