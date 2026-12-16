//! Back and forward belong to the window being used, not to this page.
//!
//! The outer browser has three ways to go back: the mouse's side buttons,
//! `Alt+←` and the media keys, and its own back button or swipe. The first
//! two are input like any other and go to the focused window as
//! `BTN_SIDE` / `BTN_EXTRA` and `KEY_BACK` / `KEY_FORWARD`
//! (`linux/input-event-codes.h`); they only have to be kept from the outer
//! browser, which is `pointer` and `keyboard`'s job. The third never reaches
//! the page as input at all, only as a move through its history. So the page
//! keeps itself in the middle of three entries of its own, and a move to the
//! one behind or the one ahead is turned into a key for the window and undone.
//!
//! Set up on the first press or key rather than on load: an entry added
//! without the user doing anything may be skipped by the browser's back
//! button, and then back would leave the page after all.

use std::cell::Cell;
use std::rc::Rc;

use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use webland_protocol::{InputEvent, Press};

use crate::protocol::WebSocketTransport;

/// `KEY_BACK`, `KEY_FORWARD`.
const KEY_BACK: u32 = 158;
const KEY_FORWARD: u32 = 159;

const BEHIND: &str = "webland-behind";
const HERE: &str = "webland-here";
const AHEAD: &str = "webland-ahead";

fn marker(state: &JsValue) -> Option<String> {
    state.as_string()
}

/// Turn the outer browser's back and forward into the focused window's.
pub fn install(transport: &Rc<WebSocketTransport>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Ok(history) = window.history() else {
        return;
    };
    // A reload lands on the middle entry, already set up.
    let ready = Rc::new(Cell::new(
        history.state().ok().as_ref().and_then(marker).as_deref() == Some(HERE),
    ));

    let setup = {
        let ready = ready.clone();
        let history = history.clone();
        move || {
            if ready.replace(true) {
                return;
            }
            let url = web_sys::window().and_then(|w| w.location().href().ok());
            let url = url.as_deref();
            // All three or none: a history the browser would not let us
            // write is left as it is, and back leaves the page as usual.
            let written = history
                .replace_state_with_url(&JsValue::from_str(BEHIND), "", url)
                .and_then(|()| history.push_state_with_url(&JsValue::from_str(HERE), "", url))
                .and_then(|()| history.push_state_with_url(&JsValue::from_str(AHEAD), "", url))
                .and_then(|()| history.back());
            if let Err(err) = written {
                web_sys::console::warn_2(
                    &JsValue::from_str("webland: history not taken over"),
                    &err,
                );
            }
        }
    };
    for name in ["pointerdown", "keydown"] {
        let setup = setup.clone();
        let listener = Closure::<dyn FnMut()>::new(setup);
        let _ = window.add_event_listener_with_callback_and_bool(
            name,
            listener.as_ref().unchecked_ref(),
            true,
        );
        listener.forget();
    }

    // The side buttons are back and forward, which the browser would act on
    // itself, leaving this page. `pointer` sends them to the window under the
    // pointer; here they are only kept from the browser. Not on the pointer
    // events: a cancelled `pointerdown` has no `mousedown` after it, and that
    // is what `pointer` listens to.
    for name in ["mousedown", "mouseup", "auxclick"] {
        let listener =
            Closure::<dyn FnMut(web_sys::MouseEvent)>::new(|event: web_sys::MouseEvent| {
                if matches!(event.button(), 3 | 4) {
                    event.prevent_default();
                }
            });
        let _ = window.add_event_listener_with_callback_and_bool(
            name,
            listener.as_ref().unchecked_ref(),
            true,
        );
        listener.forget();
    }

    let transport = transport.clone();
    let popped =
        Closure::<dyn FnMut(web_sys::PopStateEvent)>::new(move |event: web_sys::PopStateEvent| {
            let (key, undo) = match marker(&event.state()).as_deref() {
                Some(BEHIND) => (KEY_BACK, 1),
                Some(AHEAD) => (KEY_FORWARD, -1),
                // The middle, or someone else's entry: nothing to do.
                _ => return,
            };
            for state in [Press::Down, Press::Up] {
                super::wire::send(
                    &transport,
                    InputEvent::Key {
                        keycode: key,
                        state,
                    },
                );
            }
            if let Ok(history) = web_sys::window()
                .ok_or(JsValue::NULL)
                .and_then(|w| w.history())
            {
                let _ = history.go_with_delta(undo);
            }
        });
    let _ = window.add_event_listener_with_callback("popstate", popped.as_ref().unchecked_ref());
    popped.forget();
}
