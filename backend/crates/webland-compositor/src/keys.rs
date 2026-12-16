//! Who has the keyboard while more than one person types.
//!
//! There is one seat, and a client like Chrome binds one seat and has one
//! keyboard focus: two people typing at once, each in a window of their own,
//! moved the focus between the windows on every key, and every move is a
//! `leave` and an `enter` the client acts on. Fields on a page survived it,
//! but the address bar lost its edit and its suggestions closed.
//!
//! So the keyboard is leased. Whoever types holds it until they have pressed
//! nothing for [`LEASE`] and hold no key down; keys from anyone else wait in
//! a queue of their own and go out together, in order, when the holder stops,
//! modifiers and all. A queue that grows past [`MAX_QUEUED`] keys or waits
//! longer than [`MAX_WAIT`] is dropped whole rather than delivered half, which
//! could leave a modifier down. A person always goes ahead of an agent: an
//! agent never keeps the keyboard from someone typing, and waits while one is.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use webland_protocol::{InputEvent, Press};

use crate::viewers::Viewer;

/// How long after their last key the one typing keeps the keyboard.
pub(crate) const LEASE: Duration = Duration::from_secs(1);
/// The most keys one viewer may have waiting.
pub(crate) const MAX_QUEUED: usize = 512;
/// The longest one viewer's keys may wait.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct KeyLease {
    holder: Option<Holder>,
    /// Viewers waiting, in the order they started to.
    queues: Vec<Waiting>,
    /// Keys a holder had down when the keyboard left them: their page went,
    /// or someone else took over. Nobody will send their releases now, and a
    /// key left down in the shared seat goes on modifying everyone's typing.
    released: Vec<u32>,
}

#[derive(Debug)]
struct Holder {
    viewer: Viewer,
    agent: bool,
    last: Instant,
    /// Keys it has down, which it keeps the keyboard for.
    down: HashSet<u32>,
}

#[derive(Debug)]
struct Waiting {
    viewer: Viewer,
    agent: bool,
    since: Instant,
    keys: Vec<InputEvent>,
}

impl Holder {
    fn active(&self, now: Instant) -> bool {
        !self.down.is_empty() || now.saturating_duration_since(self.last) < LEASE
    }

    fn typed(&mut self, event: &InputEvent, now: Instant) {
        self.last = now;
        if let InputEvent::Key { keycode, state } = *event {
            match state {
                Press::Down => self.down.insert(keycode),
                Press::Up => self.down.remove(&keycode),
            };
        }
    }
}

impl KeyLease {
    /// A key from `viewer`: true to deliver it now, false when it was kept
    /// for later (or dropped with a queue that overflowed).
    pub(crate) fn key(
        &mut self,
        viewer: Viewer,
        agent: bool,
        event: &InputEvent,
        now: Instant,
    ) -> bool {
        let free = match &self.holder {
            None => true,
            Some(holder) => {
                holder.viewer == viewer || !holder.active(now) || (holder.agent && !agent)
            }
        };
        // Someone already waiting goes first, unless this is the holder.
        let ahead = self.queues.iter().any(|waiting| waiting.viewer != viewer)
            && self
                .holder
                .as_ref()
                .is_none_or(|holder| holder.viewer != viewer);
        if free && !ahead {
            self.hold(viewer, agent, now).typed(event, now);
            return true;
        }
        let index = if let Some(index) = self.queues.iter().position(|w| w.viewer == viewer) {
            index
        } else {
            self.queues.push(Waiting {
                viewer,
                agent,
                since: now,
                keys: Vec::new(),
            });
            self.queues.len() - 1
        };
        let waiting = &mut self.queues[index];
        waiting.keys.push(*event);
        if waiting.keys.len() > MAX_QUEUED {
            tracing::warn!(viewer, "keys waited past the queue's size; dropped");
            self.queues.retain(|w| w.viewer != viewer);
        }
        false
    }

    /// The keys whose turn has come: the first waiting viewer's, a person's
    /// before an agent's, once the one typing has stopped. That viewer holds
    /// the keyboard from here. Queues that have waited too long are dropped.
    pub(crate) fn due(&mut self, now: Instant) -> Option<(Viewer, Vec<InputEvent>)> {
        self.queues.retain(|waiting| {
            let fresh = now.saturating_duration_since(waiting.since) <= MAX_WAIT;
            if !fresh {
                tracing::warn!(viewer = waiting.viewer, "keys waited too long; dropped");
            }
            fresh
        });
        if self
            .holder
            .as_ref()
            .is_some_and(|holder| holder.active(now))
        {
            return None;
        }
        let next = self
            .queues
            .iter()
            .position(|waiting| !waiting.agent)
            .or_else(|| (!self.queues.is_empty()).then_some(0))?;
        let waiting = self.queues.remove(next);
        let holder = self.hold(waiting.viewer, waiting.agent, now);
        for key in &waiting.keys {
            holder.typed(key, now);
        }
        Some((waiting.viewer, waiting.keys))
    }

    /// Whether someone other than `viewer` is typing now, so a click of
    /// `viewer`'s must not take the keyboard away from them.
    pub(crate) fn held_by_other(&self, viewer: Viewer, now: Instant) -> bool {
        self.holder
            .as_ref()
            .is_some_and(|holder| holder.viewer != viewer && holder.active(now))
    }

    /// A viewer left: its keys and its hold go with it.
    pub(crate) fn left(&mut self, viewer: Viewer) {
        self.queues.retain(|waiting| waiting.viewer != viewer);
        if self
            .holder
            .as_ref()
            .is_some_and(|holder| holder.viewer == viewer)
            && let Some(holder) = self.holder.take()
        {
            self.released.extend(holder.down);
        }
    }

    /// Keys to release in the seat: see `released`.
    pub(crate) fn released(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.released)
    }

    fn hold(&mut self, viewer: Viewer, agent: bool, now: Instant) -> &mut Holder {
        if self
            .holder
            .as_ref()
            .is_some_and(|holder| holder.viewer != viewer)
            && let Some(holder) = self.holder.take()
        {
            self.released.extend(holder.down);
        }
        self.holder.get_or_insert_with(|| Holder {
            viewer,
            agent,
            last: now,
            down: HashSet::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_left_down_are_released_when_the_keyboard_moves_on() {
        let mut lease = KeyLease::default();
        let t = Instant::now();
        // An agent holds shift down, and a person takes the keyboard.
        assert!(lease.key(1, true, &key(42, Press::Down), t));
        assert!(lease.key(2, false, &key(30, Press::Down), t));
        assert_eq!(lease.released(), vec![42]);
        assert_eq!(lease.released(), Vec::<u32>::new());
        // The person's page goes with a key still down, and the keys another
        // page has waiting go with that page.
        assert!(!lease.key(3, false, &key(31, Press::Down), t));
        lease.left(2);
        assert_eq!(lease.released(), vec![30]);
        lease.left(3);
        assert_eq!(lease.due(t + LEASE), None);
    }

    fn key(keycode: u32, state: Press) -> InputEvent {
        InputEvent::Key { keycode, state }
    }

    #[test]
    fn the_second_typist_waits_for_a_pause_and_then_types_in_order() {
        let mut lease = KeyLease::default();
        let t = Instant::now();
        assert!(lease.key(1, false, &key(30, Press::Down), t));
        assert!(lease.key(1, false, &key(30, Press::Up), t));
        // Shift+b from the second person waits, modifier and all.
        for event in [
            key(42, Press::Down),
            key(48, Press::Down),
            key(48, Press::Up),
            key(42, Press::Up),
        ] {
            assert!(!lease.key(2, false, &event, t));
        }
        assert!(lease.key(1, false, &key(31, Press::Down), t + LEASE / 2));
        assert!(lease.key(1, false, &key(31, Press::Up), t + LEASE / 2));
        assert_eq!(lease.due(t + LEASE), None);
        let (viewer, keys) = lease.due(t + LEASE / 2 + LEASE).unwrap();
        assert_eq!(viewer, 2);
        assert_eq!(keys.len(), 4);
        // Now the first one waits.
        assert!(!lease.key(1, false, &key(32, Press::Down), t + LEASE * 2));
    }

    #[test]
    fn a_key_held_down_keeps_the_keyboard() {
        let mut lease = KeyLease::default();
        let t = Instant::now();
        assert!(lease.key(1, false, &key(42, Press::Down), t));
        assert!(!lease.key(2, false, &key(30, Press::Down), t));
        assert_eq!(lease.due(t + LEASE * 3), None);
        assert!(lease.key(1, false, &key(42, Press::Up), t + LEASE * 3));
        assert_eq!(lease.due(t + LEASE * 5).map(|(v, _)| v), Some(2));
    }

    #[test]
    fn a_person_goes_ahead_of_an_agent() {
        let mut lease = KeyLease::default();
        let t = Instant::now();
        assert!(lease.key(1, true, &key(30, Press::Down), t));
        // The person takes it at once.
        assert!(lease.key(2, false, &key(31, Press::Down), t));
        assert!(!lease.key(1, true, &key(30, Press::Up), t));
        assert!(lease.held_by_other(1, t));
    }

    #[test]
    fn a_queue_that_waits_too_long_is_dropped_whole() {
        let mut lease = KeyLease::default();
        let t = Instant::now();
        assert!(lease.key(1, false, &key(30, Press::Down), t));
        assert!(lease.key(1, false, &key(30, Press::Up), t));
        assert!(!lease.key(2, false, &key(31, Press::Down), t));
        // Too old by the time its turn comes: gone, not half delivered.
        assert_eq!(lease.due(t + MAX_WAIT + LEASE), None);
        assert!(lease.key(2, false, &key(32, Press::Down), t + MAX_WAIT + LEASE));
    }
}
