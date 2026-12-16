//! The viewer's own keyboard layout, followed as it switches.
//!
//! Keys travel as physical codes and the compositor reads them with an xkb
//! layout, so switching layouts on the viewer's own machine changed nothing:
//! `KeyQ` was `q` whatever the person had switched to. The browser does know
//! the layout, in `KeyboardEvent.key`, the character the key produced on the
//! viewer's side, in every browser (unlike `navigator.keyboard`'s layout map,
//! which only Chromium has, and which says nothing when the layout changes).
//! So a letter key pressed without a modifier names the layout it was typed
//! in, and when that is not the one the compositor reads this viewer with, it
//! is told before the key goes out.
//!
//! Cyrillic is read with `ru,us`: the Latin group behind it is what lets a
//! client find Ctrl+C on the key that types `с`. A layout picked in the
//! settings is the viewer's word and always wins; this only runs without one.

use std::cell::Cell;

use leptos::prelude::WithUntracked as _;
use web_sys::KeyboardEvent;
use webland_protocol::{ClientMessage, Press, encode};

use crate::protocol::WebSocketTransport;
use crate::scene::Scene;

thread_local! {
    /// The layout last sent from here, if this page has sent one.
    static FOLLOWED: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// The xkb layout a key was typed in, when the key says: a letter key pressed
/// without Ctrl, Alt or Meta, that produced one letter.
const CYRILLIC: &str = "ru,us";
const LATIN: &str = "latin";

fn typed_in(event: &KeyboardEvent) -> Option<&'static str> {
    if event.ctrl_key() || event.alt_key() || event.meta_key() || !event.code().starts_with("Key") {
        return None;
    }
    let key = event.key();
    let mut chars = key.chars();
    let letter = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ('\u{0400}'..='\u{04ff}').contains(&letter) {
        Some(CYRILLIC)
    } else if letter.is_ascii_alphabetic() {
        Some(LATIN)
    } else {
        None
    }
}

/// Before a key goes out: tell the compositor this viewer's layout, if this key press shows it
/// changed. Nothing when the viewer picked a layout in the settings.
pub fn follow(transport: &WebSocketTransport, scene: &Scene, event: &KeyboardEvent, press: Press) {
    if press != Press::Down || !scene.settings.layout.with_untracked(String::is_empty) {
        return;
    }
    // Cyrillic switches to it; Latin only switches back from it, to the
    // desktop's own layout, which is not necessarily `us`: a Latin letter on
    // an AZERTY or Dvorak keyboard is no reason to make it a US one.
    let layout = match typed_in(event) {
        Some(CYRILLIC) if FOLLOWED.get().is_none() => CYRILLIC,
        Some(LATIN) if FOLLOWED.get().is_some() => "",
        _ => return,
    };
    if let Ok(frame) = encode(&ClientMessage::SetKeymap {
        layout: layout.to_owned(),
        variant: String::new(),
    }) {
        transport.send(&frame);
        FOLLOWED.set((!layout.is_empty()).then_some(layout));
    }
}

/// The settings sent a layout of their own: what was followed is no longer
/// what the compositor reads with.
pub fn forget() {
    FOLLOWED.set(None);
}
