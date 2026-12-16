//! More than one browser can have the desktop open at once, and they share
//! one seat and one set of windows. What they must not share is a say in how
//! big things are: every browser reports its own screen on connect and fits
//! maximized windows to it, and with nobody in charge the desktop took the
//! size of whichever browser spoke last. A second tab, opened only to watch,
//! resized every window under the person working in the first.
//!
//! So one viewer sizes the desktop: the first to connect. Another one takes
//! over by pressing a button or a key, but only once the sizer has pressed
//! nothing for [`IDLE`]: someone working is never resized under their hands,
//! while a tab left open somewhere does not keep the desktop its size for good.
//! What the others ask for is remembered and applied the moment one of them
//! takes over, or the sizer leaves. Watching never changes anything.
//!
//! The keyboard is the same story with the focus: there is one seat, and keys
//! go wherever the browser that clicked last put it. Each viewer's own last
//! choice is kept, so its keys go to the window it shows as focused. Likewise
//! its layout: each viewer's keys are read with the layout it picked, not the
//! one another viewer picked last.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use webland_core::SurfaceId;
use webland_protocol::ClientMessage;

/// One browser connection, numbered by the transport as it arrives.
pub type Viewer = u64;

/// How long the sizer has to have pressed nothing before a press elsewhere
/// takes the desktop's size over.
pub(crate) const IDLE: Duration = Duration::from_secs(600);

/// What the transport hands the compositor.
#[derive(Debug, Clone, PartialEq)]
pub enum FromViewer {
    Message(Viewer, ClientMessage),
    /// The connection closed.
    Left(Viewer),
}

#[derive(Debug, Default)]
pub(crate) struct Viewers {
    /// Connected, oldest first.
    present: Vec<Viewer>,
    /// The one the desktop is sized to.
    sizer: Option<Viewer>,
    each: HashMap<Viewer, Seen>,
}

/// What one viewer last asked for.
#[derive(Debug)]
struct Seen {
    /// When it arrived or last pressed something.
    active: Instant,
    screen: Option<ClientMessage>,
    refresh: Option<ClientMessage>,
    /// The last `SetMaximized` or `SetSize` for each window, oldest first.
    windows: Vec<(SurfaceId, ClientMessage)>,
    focus: Option<SurfaceId>,
    /// The xkb layout and variant this viewer types with, once it has said.
    keymap: Option<(String, String)>,
}

impl Viewers {
    fn seen(&mut self, viewer: Viewer) -> &mut Seen {
        if self.sizer.is_none() {
            self.sizer = Some(viewer);
        }
        self.each.entry(viewer).or_insert_with(|| {
            self.present.push(viewer);
            Seen {
                active: Instant::now(),
                screen: None,
                refresh: None,
                windows: Vec::new(),
                focus: None,
                keymap: None,
            }
        })
    }

    /// Note a size-setting message: `Resize`, `RefreshRate`, `SetMaximized`
    /// or `SetSize`. True when it is to be applied now, which is when it came
    /// from the viewer the desktop is sized to, or is not one of those.
    pub(crate) fn sizes(&mut self, viewer: Viewer, message: &ClientMessage) -> bool {
        let seen = self.seen(viewer);
        match message {
            ClientMessage::Resize { .. } => seen.screen = Some(message.clone()),
            ClientMessage::RefreshRate { .. } => seen.refresh = Some(message.clone()),
            ClientMessage::SetMaximized { id, .. } | ClientMessage::SetSize { id, .. } => {
                seen.windows.retain(|(window, _)| window != id);
                seen.windows.push((*id, message.clone()));
            }
            _ => return true,
        }
        self.sizer == Some(viewer)
    }

    /// The window this viewer last raised.
    pub(crate) fn focused(&mut self, viewer: Viewer, id: SurfaceId) {
        self.seen(viewer).focus = Some(id);
    }

    pub(crate) fn focus(&self, viewer: Viewer) -> Option<SurfaceId> {
        self.each.get(&viewer)?.focus
    }

    /// The keyboard layout this viewer's keys are read with.
    pub(crate) fn set_keymap(&mut self, viewer: Viewer, keymap: (String, String)) {
        self.seen(viewer).keymap = Some(keymap);
    }

    pub(crate) fn keymap(&self, viewer: Viewer) -> Option<&(String, String)> {
        self.each.get(&viewer)?.keymap.as_ref()
    }

    /// `viewer` pressed a button or a key at `now`. When the sizer has been
    /// idle for [`IDLE`], the desktop is sized to `viewer` from now on, and
    /// what it has asked for is returned to apply.
    pub(crate) fn pressed(&mut self, viewer: Viewer, now: Instant) -> Vec<ClientMessage> {
        let busy = self
            .sizer
            .and_then(|sizer| self.each.get(&sizer))
            .is_some_and(|sizer| now.saturating_duration_since(sizer.active) < IDLE);
        self.seen(viewer).active = now;
        if self.sizer == Some(viewer) || busy {
            return Vec::new();
        }
        self.sizer = Some(viewer);
        tracing::info!(viewer, "the desktop is sized to this viewer now");
        self.replay(viewer)
    }

    /// `viewer` went away. When it was the sizer, the oldest one left takes
    /// over, and what that one asked for is returned to apply.
    pub(crate) fn left(&mut self, viewer: Viewer) -> Vec<ClientMessage> {
        self.present.retain(|&v| v != viewer);
        self.each.remove(&viewer);
        if self.sizer != Some(viewer) {
            return Vec::new();
        }
        self.sizer = self.present.first().copied();
        tracing::info!(viewer, next = ?self.sizer, "the viewer sizing the desktop left");
        self.sizer.map_or_default(|next| self.replay(next))
    }

    fn replay(&self, viewer: Viewer) -> Vec<ClientMessage> {
        let Some(seen) = self.each.get(&viewer) else {
            return Vec::new();
        };
        seen.screen
            .iter()
            .chain(&seen.refresh)
            .chain(seen.windows.iter().map(|(_, message)| message))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webland_core::Size;

    const NOTHING: [ClientMessage; 0] = [];

    fn resize(width: u32) -> ClientMessage {
        let size = Size { width, height: 600 };
        ClientMessage::Resize {
            size,
            scale: 1.0,
            screen: size,
            maximized: size,
            framed: size,
        }
    }

    fn maximize(id: u64, width: u32) -> ClientMessage {
        ClientMessage::SetMaximized {
            id: SurfaceId(id),
            size: Some(Size { width, height: 600 }),
        }
    }

    #[test]
    fn each_viewer_keeps_its_own_layout() {
        let mut viewers = Viewers::default();
        viewers.set_keymap(1, (String::from("us"), String::new()));
        viewers.set_keymap(2, (String::from("ru"), String::new()));
        assert_eq!(viewers.keymap(1).map(|k| k.0.as_str()), Some("us"));
        assert_eq!(viewers.keymap(2).map(|k| k.0.as_str()), Some("ru"));
        assert_eq!(viewers.keymap(3), None);
        viewers.left(2);
        assert_eq!(viewers.keymap(2), None);
    }

    #[test]
    fn a_second_browser_does_not_resize_the_first() {
        let mut viewers = Viewers::default();
        assert!(viewers.sizes(1, &resize(1920)));
        assert!(viewers.sizes(1, &maximize(7, 1920)));
        assert!(!viewers.sizes(2, &resize(800)));
        assert!(!viewers.sizes(2, &maximize(7, 800)));
        assert!(viewers.sizes(1, &resize(1600)));
    }

    #[test]
    fn a_press_does_not_take_over_from_someone_working() {
        let mut viewers = Viewers::default();
        let start = Instant::now();
        viewers.sizes(1, &resize(1920));
        viewers.sizes(2, &resize(800));
        assert_eq!(viewers.pressed(2, start + IDLE / 2), NOTHING);
        viewers.pressed(1, start + IDLE / 2);
        assert_eq!(viewers.pressed(2, start + IDLE), NOTHING);
        assert!(viewers.sizes(1, &resize(1600)));
    }

    #[test]
    fn a_press_takes_over_from_an_idle_sizer_with_what_was_asked() {
        let mut viewers = Viewers::default();
        let start = Instant::now();
        viewers.sizes(1, &resize(1920));
        viewers.sizes(2, &resize(800));
        viewers.sizes(2, &maximize(7, 700));
        viewers.sizes(2, &maximize(7, 800));
        let later = start + IDLE + Duration::from_secs(1);
        assert_eq!(
            viewers.pressed(2, later),
            vec![resize(800), maximize(7, 800)]
        );
        assert_eq!(viewers.pressed(2, later), NOTHING);
        assert!(!viewers.sizes(1, &resize(1920)));
        assert_eq!(viewers.pressed(1, later), NOTHING);
    }

    #[test]
    fn the_oldest_one_left_takes_over_from_a_sizer_that_leaves() {
        let mut viewers = Viewers::default();
        viewers.sizes(1, &resize(1920));
        viewers.sizes(2, &resize(800));
        viewers.sizes(3, &resize(1024));
        assert_eq!(viewers.left(3), NOTHING);
        assert_eq!(viewers.left(1), vec![resize(800)]);
        assert!(viewers.sizes(2, &resize(900)));
        assert_eq!(viewers.left(2), NOTHING);
        assert!(viewers.sizes(4, &resize(640)));
    }

    #[test]
    fn each_keeps_its_own_focus() {
        let mut viewers = Viewers::default();
        viewers.focused(1, SurfaceId(3));
        viewers.focused(2, SurfaceId(5));
        assert_eq!(viewers.focus(1), Some(SurfaceId(3)));
        assert_eq!(viewers.focus(2), Some(SurfaceId(5)));
        assert_eq!(viewers.focus(9), None);
    }
}
