//! Which surfaces hang off which window, as the compositor announces them:
//! enough to send a page that shows one window that window's frames and no
//! others.
//!
//! Every frame of every window went to every page. A page showing one
//! window decoded the rest as well, out of sight, and over a slow link paid
//! for them: a video playing in a window nobody on that page could see took
//! the bandwidth and the decoder its own window needed.

use std::collections::HashMap;

use webland_core::SurfaceId;
use webland_protocol::ServerMessage;

/// What each surface announced so far hangs off: the window a popup opened
/// from, or the window a dialog belongs to. `None` for a window of its own.
#[derive(Debug, Default)]
pub(crate) struct Family {
    parent: HashMap<SurfaceId, Option<SurfaceId>>,
}

impl Family {
    /// Whether a page showing `solo` alone is sent this message. Everything
    /// but frames goes to every page: the list of windows, their titles, the
    /// news that one closed.
    pub(crate) fn sends(&mut self, message: &ServerMessage, solo: SurfaceId) -> bool {
        match message {
            ServerMessage::SurfaceCreated(created) => {
                let parent = created
                    .parent
                    .as_ref()
                    .map(|anchor| anchor.parent)
                    .or(created.transient_for);
                self.parent.insert(created.id, parent);
                true
            }
            ServerMessage::SurfaceDestroyed { id } => {
                self.parent.remove(id);
                true
            }
            ServerMessage::SurfaceFrame(frame) => self.shown_with(frame.id, solo),
            _ => true,
        }
    }

    /// Whether `id` is `solo` or hangs off it. A surface never announced, or
    /// hanging off one never announced, is sent: better a frame too many than
    /// a window that stays blank.
    fn shown_with(&self, mut id: SurfaceId, solo: SurfaceId) -> bool {
        // A cycle is a broken announcement, and must not hang the socket.
        for _ in 0..16 {
            if id == solo {
                return true;
            }
            match self.parent.get(&id) {
                Some(Some(parent)) => id = *parent,
                Some(None) => return false,
                None => return true,
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u64) -> ServerMessage {
        ServerMessage::SurfaceFrame(webland_protocol::SurfaceFrame {
            id: SurfaceId(id),
            codec: webland_protocol::Codec::H264,
            damage: Vec::new(),
            payload: Vec::new(),
        })
    }

    #[test]
    fn only_the_window_and_what_hangs_off_it_is_sent() {
        let mut family = Family::default();
        let solo = SurfaceId(1);
        family.parent.insert(SurfaceId(1), None);
        family.parent.insert(SurfaceId(2), None);
        // A menu of a dialog of the window.
        family.parent.insert(SurfaceId(3), Some(SurfaceId(1)));
        family.parent.insert(SurfaceId(4), Some(SurfaceId(3)));
        assert!(family.sends(&frame(1), solo));
        assert!(family.sends(&frame(4), solo));
        assert!(!family.sends(&frame(2), solo));
        // Never heard of: sent.
        assert!(family.sends(&frame(9), solo));
        assert!(family.sends(&ServerMessage::SurfaceDestroyed { id: SurfaceId(2) }, solo));
        assert!(family.sends(&frame(2), solo));
    }
}
