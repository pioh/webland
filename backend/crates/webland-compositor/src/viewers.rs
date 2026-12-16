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
//! A viewer can also ask for one window rather than the desktop (a link to a
//! window, for someone helping with just that page). It sizes that window and
//! nothing else: not the desktop, which stays the sizer's, and not any other
//! window. While it is there, nobody else sizes its window either. Its keys go
//! to its window, and its clicks cannot move the seat anywhere else.
//!
//! An automated viewer, an agent's headless browser, says so when it connects,
//! and while any person is connected it sizes nothing: not the desktop, not a
//! window it shows on its own, not the frame rate. It takes the size the
//! people gave the desktop and follows it as they change it, so an agent
//! joining does not make a person's windows jump, and pressing never hands it
//! the desktop. It sizes the desktop only when nobody but agents is there, and
//! the first person to connect takes the size over at once.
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

/// How many windows' sizes and visibility one viewer's word is kept for. The
/// ids come from the page, so without a bound a page could grow these for
/// ever; a desktop has nowhere near this many windows.
const MAX_REMEMBERED: usize = 256;

/// What the transport hands the compositor.
#[derive(Debug, Clone, PartialEq)]
pub enum FromViewer {
    Message(Viewer, ClientMessage),
    /// A browser connected: who is behind it, and the one window it shows,
    /// if it asked for one. Sent before anything else from that viewer.
    Joined {
        viewer: Viewer,
        name: String,
        window: Option<SurfaceId>,
        /// An automated viewer rather than a person: see the module docs.
        agent: bool,
    },
    /// The connection closed.
    Left(Viewer),
    /// Not from a viewer but from the server's own API: close this window.
    Close(SurfaceId),
    /// From the server's API too: open another browser window, on this page
    /// if one is given.
    Open(Option<String>),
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
    /// The refresh of this viewer's screen, in millihertz.
    refresh: Option<u32>,
    /// The last `SetMaximized` or `SetSize` for each window, oldest first.
    windows: Vec<(SurfaceId, ClientMessage)>,
    focus: Option<SurfaceId>,
    /// The xkb layout and variant this viewer types with, once it has said.
    keymap: Option<(String, String)>,
    /// Who it is, as the server was told.
    name: String,
    /// The one window it shows, if it asked for one.
    solo: Option<SurfaceId>,
    /// An agent rather than a person.
    agent: bool,
    /// The windows this viewer does not show: minimized, on another
    /// workspace, or not the one window it shows.
    hidden: Vec<SurfaceId>,
}

impl Seen {
    fn new() -> Self {
        Self {
            active: Instant::now(),
            screen: None,
            refresh: None,
            windows: Vec::new(),
            focus: None,
            keymap: None,
            name: String::new(),
            solo: None,
            agent: false,
            hidden: Vec::new(),
        }
    }
}

impl Viewers {
    fn seen(&mut self, viewer: Viewer) -> &mut Seen {
        if !self.each.contains_key(&viewer) {
            self.present.push(viewer);
            self.each.insert(viewer, Seen::new());
            self.choose_sizer();
        }
        self.each.entry(viewer).or_insert_with(Seen::new)
    }

    /// A viewer connected. One that asked for a single window is focused on it
    /// from the start: its keys go there before it has clicked anything. A
    /// person takes the desktop's size over from an agent at once.
    pub(crate) fn joined(
        &mut self,
        viewer: Viewer,
        name: String,
        window: Option<SurfaceId>,
        agent: bool,
    ) {
        // Not through `seen`, which would choose the sizer before this one
        // said what it is.
        let seen = self.each.entry(viewer).or_insert_with(|| {
            self.present.push(viewer);
            Seen::new()
        });
        seen.name = name;
        seen.solo = window;
        seen.agent = agent;
        if window.is_some() {
            seen.focus = window;
        }
        self.choose_sizer();
    }

    /// Whether any person, rather than only agents, is connected.
    fn people(&self) -> bool {
        self.each.values().any(|seen| !seen.agent)
    }

    /// Whether this viewer may size the desktop: not one showing a single
    /// window, and not an agent while a person is here.
    fn may_size(&self, viewer: Viewer) -> bool {
        self.each
            .get(&viewer)
            .is_some_and(|seen| seen.solo.is_none() && (!seen.agent || !self.people()))
    }

    /// Keep the sizer if it still may size, or else pick the oldest viewer
    /// who may, a person before an agent. True when it changed.
    fn choose_sizer(&mut self) -> bool {
        if self.sizer.is_some_and(|sizer| self.may_size(sizer)) {
            return false;
        }
        let next = self
            .present
            .iter()
            .copied()
            .find(|&viewer| self.may_size(viewer));
        let changed = next != self.sizer;
        if changed {
            tracing::info!(from = ?self.sizer, to = ?next, "the desktop is sized to another viewer");
        }
        self.sizer = next;
        changed
    }

    /// Whether this viewer is an agent rather than a person.
    pub(crate) fn agent(&self, viewer: Viewer) -> bool {
        self.each.get(&viewer).is_some_and(|seen| seen.agent)
    }

    /// The window this viewer shows on its own, if it asked for one.
    pub(crate) fn solo(&self, viewer: Viewer) -> Option<SurfaceId> {
        self.each.get(&viewer)?.solo
    }

    /// The viewer showing this window on its own, the first if several are;
    /// never an agent while a person is here.
    fn owner(&self, id: SurfaceId) -> Option<Viewer> {
        let people = self.people();
        self.present.iter().copied().find(|viewer| {
            self.each
                .get(viewer)
                .is_some_and(|seen| seen.solo == Some(id) && (!seen.agent || !people))
        })
    }

    /// Whether someone shows this window on its own, and so sizes it.
    pub(crate) fn owned(&self, id: SurfaceId) -> bool {
        self.owner(id).is_some()
    }

    /// Who is looking at a window: those showing it on their own, and those
    /// whose last click was on it.
    pub(crate) fn watching(&self, id: SurfaceId) -> Vec<String> {
        self.present
            .iter()
            .filter_map(|viewer| self.each.get(viewer))
            .filter(|seen| seen.solo == Some(id) || seen.focus == Some(id))
            .map(|seen| seen.name.clone())
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// Note a size-setting message: `Resize`, `RefreshRate`, `SetMaximized`
    /// or `SetSize`. True when it is to be applied now, which is when it came
    /// from the viewer the desktop is sized to, or is not one of those.
    ///
    /// A window shown on its own is sized by the viewer showing it and by
    /// nobody else, and that viewer sizes nothing more: not the desktop, nor
    /// any other window.
    pub(crate) fn sizes(&mut self, viewer: Viewer, message: &ClientMessage) -> bool {
        let owner = match message {
            ClientMessage::SetMaximized { id, .. } | ClientMessage::SetSize { id, .. } => {
                self.owner(*id)
            }
            _ => None,
        };
        let seen = self.seen(viewer);
        let solo = seen.solo;
        match message {
            ClientMessage::Resize { .. } => seen.screen = Some(message.clone()),
            // Kept, not applied: see [`Viewers::refresh`].
            // Outside 30 to 360 Hz is a measurement gone wrong, not a screen.
            ClientMessage::RefreshRate { millihertz } => {
                seen.refresh = Some(*millihertz).filter(|rate| (30_000..=360_000).contains(rate));
                return false;
            }
            ClientMessage::SetMaximized { id, .. } | ClientMessage::SetSize { id, .. } => {
                seen.windows.retain(|(window, _)| window != id);
                seen.windows.push((*id, message.clone()));
                if seen.windows.len() > MAX_REMEMBERED {
                    seen.windows.remove(0);
                }
                if solo.is_some() {
                    return owner == Some(viewer);
                }
                if owner.is_some() {
                    return false;
                }
            }
            _ => return true,
        }
        solo.is_none() && self.sizer == Some(viewer)
    }

    /// The refresh to draw at, in millihertz: the fastest screen a person
    /// watches on, or with nobody but agents watching, the fastest of theirs.
    ///
    /// Not the sizer's alone: someone looking at one window sizes nothing, and
    /// their screen is as much in need of frames as the sizer's. A slower
    /// screen gets more frames than it shows; a faster one held to the slower
    /// one's pace waits up to a whole frame of it for each change.
    pub(crate) fn refresh(&self) -> Option<u32> {
        let fastest = |agents: bool| {
            self.each
                .values()
                .filter(|seen| seen.agent == agents)
                .filter_map(|seen| seen.refresh)
                .max()
        };
        fastest(false).or_else(|| fastest(true))
    }

    /// Note whether this viewer shows a window.
    pub(crate) fn visible(&mut self, viewer: Viewer, id: SurfaceId, visible: bool) {
        let hidden = &mut self.seen(viewer).hidden;
        hidden.retain(|window| *window != id);
        if !visible {
            hidden.push(id);
            if hidden.len() > MAX_REMEMBERED {
                hidden.remove(0);
            }
        }
    }

    /// Whether nobody shows a window, so it need only be kept current.
    ///
    /// Every viewer's say, not the last one's: a page showing one window says
    /// every other is hidden, and the desktop beside it shows them all. One
    /// page's word for everybody throttled a window to two frames a second on
    /// the screen of someone looking straight at it.
    pub(crate) fn hidden(&self, id: SurfaceId) -> bool {
        !self.each.is_empty() && self.each.values().all(|seen| seen.hidden.contains(&id))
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
        if !self.may_size(viewer) || self.sizer == Some(viewer) || busy {
            return Vec::new();
        }
        self.sizer = Some(viewer);
        tracing::info!(viewer, "the desktop is sized to this viewer now");
        self.replay(viewer)
    }

    /// `viewer` went away. When it was the sizer, the oldest one left takes
    /// over, and what that one asked for is returned to apply.
    ///
    /// A viewer that showed one window on its own hands that window back: the
    /// sizer's last word on it is returned, unless someone else still shows it.
    pub(crate) fn left(&mut self, viewer: Viewer) -> Vec<ClientMessage> {
        self.present.retain(|&v| v != viewer);
        let gone = self.each.remove(&viewer);
        let mut apply = Vec::new();
        if let Some(window) = gone.and_then(|seen| seen.solo)
            && self.owner(window).is_none()
        {
            apply.extend(
                self.sizer
                    .and_then(|sizer| self.each.get(&sizer))
                    .and_then(|seen| seen.windows.iter().find(|(id, _)| *id == window))
                    .map(|(_, message)| message.clone()),
            );
        }
        if self.choose_sizer() {
            tracing::info!(viewer, next = ?self.sizer, "the viewer sizing the desktop left");
            apply.extend(self.sizer.map_or_default(|next| self.replay(next)));
        }
        apply
    }

    /// What a viewer that has just taken over sizing asked for, except for
    /// windows someone shows on their own, which stay theirs.
    fn replay(&self, viewer: Viewer) -> Vec<ClientMessage> {
        let Some(seen) = self.each.get(&viewer) else {
            return Vec::new();
        };
        seen.screen
            .iter()
            .chain(
                seen.windows
                    .iter()
                    .filter(|(id, _)| self.owner(*id).is_none())
                    .map(|(_, message)| message),
            )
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
    fn a_viewer_of_one_window_sizes_that_window_and_nothing_else() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("Owner"), None, false);
        assert!(viewers.sizes(1, &resize(1920)));
        viewers.joined(2, String::from("Helper"), Some(SurfaceId(7)), false);
        // Not the desktop, not another window; its own, yes.
        assert!(!viewers.sizes(2, &resize(800)));
        assert!(!viewers.sizes(2, &maximize(8, 800)));
        assert!(viewers.sizes(2, &maximize(7, 800)));
        // Nobody else sizes that window while it is shown on its own.
        assert!(!viewers.sizes(1, &maximize(7, 1920)));
        assert!(viewers.sizes(1, &maximize(8, 1920)));
        // Pressing never hands it the desktop, however long the sizer idles.
        let later = Instant::now() + IDLE + Duration::from_secs(1);
        assert_eq!(viewers.pressed(2, later), NOTHING);
        assert!(viewers.sizes(1, &resize(1600)));
        // Its keys go to its window from the start.
        assert_eq!(viewers.focus(2), Some(SurfaceId(7)));
        assert_eq!(viewers.watching(SurfaceId(7)), ["Helper"]);
        // Gone, the window goes back to what the sizer last asked for it.
        assert_eq!(viewers.left(2), vec![maximize(7, 1920)]);
        assert!(viewers.sizes(1, &maximize(7, 1600)));
    }

    #[test]
    fn a_viewer_of_one_window_never_sizes_the_desktop_even_first() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("Helper"), Some(SurfaceId(7)), false);
        assert!(!viewers.sizes(1, &resize(800)));
        viewers.joined(2, String::from("Owner"), None, false);
        assert!(viewers.sizes(2, &resize(1920)));
    }

    fn refresh(millihertz: u32) -> ClientMessage {
        ClientMessage::RefreshRate { millihertz }
    }

    #[test]
    fn an_agent_follows_the_people_and_sizes_nothing() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("Person"), None, false);
        assert!(viewers.sizes(1, &resize(1920)));
        viewers.sizes(1, &refresh(120_000));
        viewers.joined(2, String::from("agent"), None, true);
        // Not the desktop, not a window, not the frame rate.
        assert!(!viewers.sizes(2, &resize(800)));
        assert!(!viewers.sizes(2, &maximize(7, 800)));
        viewers.sizes(2, &refresh(60_000));
        assert_eq!(viewers.refresh(), Some(120_000));
        // Pressing does not take it over, however long the person idles.
        let later = Instant::now() + IDLE + Duration::from_secs(1);
        assert_eq!(viewers.pressed(2, later), NOTHING);
        // The person resizes, and goes on sizing.
        assert!(viewers.sizes(1, &resize(1600)));
        // With nobody else left, the agent may size, starting with what it
        // asked for.
        assert_eq!(viewers.left(1), vec![resize(800), maximize(7, 800)]);
        assert!(viewers.sizes(2, &resize(1024)));
        assert_eq!(viewers.refresh(), Some(60_000));
    }

    #[test]
    fn a_window_is_hidden_only_when_every_viewer_hides_it() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("Desktop"), None, false);
        viewers.joined(2, String::from("One window"), Some(SurfaceId(7)), false);
        assert!(!viewers.hidden(SurfaceId(8)));
        // The one-window page hides the rest; the desktop still shows them.
        viewers.visible(2, SurfaceId(8), false);
        assert!(!viewers.hidden(SurfaceId(8)));
        viewers.visible(1, SurfaceId(8), false);
        assert!(viewers.hidden(SurfaceId(8)));
        viewers.visible(1, SurfaceId(8), true);
        assert!(!viewers.hidden(SurfaceId(8)));
        // Whoever shows it leaving leaves it hidden.
        viewers.visible(1, SurfaceId(8), false);
        viewers.visible(1, SurfaceId(8), true);
        viewers.left(1);
        assert!(viewers.hidden(SurfaceId(8)));
    }

    #[test]
    fn the_fastest_screen_a_person_watches_sets_the_pace() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("Desktop"), None, false);
        viewers.joined(2, String::from("One window"), Some(SurfaceId(7)), false);
        viewers.joined(3, String::from("agent"), None, true);
        assert_eq!(viewers.refresh(), None);
        viewers.sizes(3, &refresh(240_000));
        assert_eq!(viewers.refresh(), Some(240_000));
        viewers.sizes(1, &refresh(60_000));
        viewers.sizes(2, &refresh(120_000));
        // The one-window viewer sizes nothing, and still sets the pace; the
        // agent, whatever its screen, does not while people watch.
        assert_eq!(viewers.refresh(), Some(120_000));
        viewers.left(2);
        assert_eq!(viewers.refresh(), Some(60_000));
    }

    #[test]
    fn a_person_takes_the_size_from_an_agent_at_once() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("agent"), None, true);
        assert!(viewers.sizes(1, &resize(800)));
        viewers.joined(2, String::from("Person"), None, false);
        assert!(!viewers.sizes(1, &resize(800)));
        assert!(viewers.sizes(2, &resize(1920)));
    }

    #[test]
    fn an_agent_on_one_window_leaves_it_to_the_people() {
        let mut viewers = Viewers::default();
        viewers.joined(1, String::from("Person"), None, false);
        viewers.joined(2, String::from("agent"), Some(SurfaceId(7)), true);
        assert!(!viewers.sizes(2, &maximize(7, 800)));
        assert!(viewers.sizes(1, &maximize(7, 1920)));
        // Its keys still go to its window.
        assert_eq!(viewers.focus(2), Some(SurfaceId(7)));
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
