//! The scene itself: the window list, the per-surface views that paint it, and
//! the frame path from wire to canvas to ack.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::HtmlCanvasElement;
use webland_core::SurfaceId;
use webland_protocol::{
    Application, Codec, CursorShape, ServerMessage, SurfaceCreated, SurfaceFrame, TrayItem,
    TrayMenuItem, UNSCALED, WindowRequest,
};

use crate::compositor::SurfaceRenderer;
use crate::decode::Decoder;

use super::geometry;
use super::remembered::{self, Placement};
use crate::latency::Latency;

use super::{ActiveResize, AltTabState, Grab, Settings, SnapZone, Toast, WindowState};

/// Pixels each new window is offset from the last, so windows opening at the
/// same size do not land exactly on top of each other.
const CASCADE: i32 = 34;

/// One pointer shape ready for the stylesheet: the theme's picture as a data
/// URL, with the hotspot to hang it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorArt {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
}

impl CursorArt {
    /// Paint a shape's pixels into a throwaway canvas and keep the PNG it
    /// encodes, which is the only form CSS will take a picture in.
    fn draw(shape: &CursorShape) -> Option<Self> {
        let canvas: HtmlCanvasElement = web_sys::window()?
            .document()?
            .create_element("canvas")
            .ok()?
            .dyn_into()
            .ok()?;
        canvas.set_width(shape.width);
        canvas.set_height(shape.height);
        let ctx = canvas
            .get_context("2d")
            .ok()??
            .dyn_into::<web_sys::CanvasRenderingContext2d>()
            .ok()?;
        let image = web_sys::ImageData::new_with_u8_clamped_array_and_sh(
            wasm_bindgen::Clamped(&shape.rgba),
            shape.width,
            shape.height,
        )
        .ok()?;
        ctx.put_image_data(&image, 0, 0).ok()?;
        Some(Self {
            url: canvas.to_data_url().ok()?,
            width: shape.width,
            height: shape.height,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
        })
    }
}

/// Told that a surface's frame is on screen, and whether that surface is one
/// the user can see. See [`Scene::on_presented`].
type Ack = Box<dyn Fn(SurfaceId, bool)>;
/// Asks the compositor for a keyframe.
type Keyframes = Box<dyn Fn()>;

/// What actually paints a surface, once its canvas exists in the DOM.
pub(super) struct View {
    canvas: HtmlCanvasElement,
    renderer: Rc<RefCell<SurfaceRenderer>>,
    decoder: Option<Decoder>,
}

/// The set of open windows.
#[derive(Clone)]
pub struct Scene {
    /// Drives the rendered window list.
    pub windows: RwSignal<Vec<WindowState>>,
    /// What the launcher may start, as the compositor reported it.
    pub applications: RwSignal<Vec<Application>>,
    /// The system tray's icons, as their applications publish them.
    pub tray: RwSignal<Vec<TrayItem>>,
    /// The tray menu on screen: which item it belongs to, and its rows. Asked
    /// for when the user opens it, so it says what the application is doing now.
    pub tray_menu: RwSignal<Option<(String, Vec<TrayMenuItem>)>>,
    /// The workspace on screen. Windows on any other one are hidden.
    pub workspace: RwSignal<u32>,
    /// The pointer's look over a client's surface, as a CSS cursor keyword;
    /// the shell's own chrome keeps the cursors its stylesheet gives it.
    pub cursor: RwSignal<String>,
    /// A gesture a client made on its own titlebar, waiting for the window it
    /// names to act on it. One at a time: a pointer makes one gesture, and the
    /// window that takes it clears this.
    pub requests: RwSignal<Option<(u64, WindowRequest)>>,
    /// The window following the pointer because its client asked to be moved.
    /// The shell's own titlebar drag does not use this; it has the pointer
    /// events already, and this is for the case where the client has them.
    pub dragging: RwSignal<Option<u64>>,
    /// Whether the browser currently has pointer lock active (VM capture mode).
    pub captured: RwSignal<bool>,
    /// Whether the browser is currently in fullscreen mode.
    pub fullscreen: RwSignal<bool>,
    /// The desktop background this browser was given, as a data URL.
    pub wallpaper: RwSignal<Option<String>>,
    /// The virtual cursor position on screen (when captured and not hidden).
    pub virtual_cursor: RwSignal<Option<(f64, f64)>>,
    /// The currently active / focused window ID.
    pub focused: RwSignal<Option<u64>>,
    /// The snap preview zone currently targeted during a window drag.
    pub snap_preview: RwSignal<Option<SnapZone>>,
    /// Active state of the Alt+Tab window switcher modal.
    pub alt_tab: RwSignal<Option<AltTabState>>,
    /// Active system toast notifications.
    pub toasts: RwSignal<Vec<Toast>>,
    /// What the viewer chose in the settings panel.
    pub settings: Settings,
    /// The active cursor icon shape (default, ns-resize, ew-resize, pointer, grab, etc.)
    pub cursor_icon: RwSignal<String>,
    /// The host's cursor theme, keyed by the same shape names: what the shell
    /// draws its own pointer with while a client holds the real one. Empty
    /// until the compositor sends the theme, and empty for good on a host that
    /// has none, which is what the stylesheet's fallback arrow is for.
    pub cursors: RwSignal<Arc<HashMap<String, CursorArt>>>,
    /// Active window resize gesture: (`window_id`, `ActiveResize`)
    pub resizing: RwSignal<Option<(u64, ActiveResize)>>,
    /// Bumped whenever this page's own size changes, and set while it is
    /// changing: see `desktop::style::fit`.
    pub page_size: RwSignal<(u64, bool)>,
    /// Active window titlebar drag gesture: (`window_id`, Grab)
    pub titlebar_drag: RwSignal<Option<(u64, Grab)>>,
    /// Active window titlebar context menu: (`window_id`, `client_x`, `client_y`)
    pub titlebar_menu: RwSignal<Option<(u64, f64, f64)>>,
    /// Whether the application launcher menu is open.
    pub launcher_open: RwSignal<bool>,
    pub(super) views: Rc<RefCell<HashMap<u64, View>>>,
    /// The latest frame for a surface whose canvas Leptos has not mounted yet.
    ///
    /// Leptos mounts on its own schedule, so a surface's first frame regularly
    /// arrives before there is anywhere to put it. Asking for another keyframe
    /// works only if the timing happens to suit; keeping the frame always does,
    /// and one frame per surface is a bounded thing to hold.
    pub(super) pending: Rc<RefCell<HashMap<u64, SurfaceFrame>>>,
    /// Told when a surface's frame has actually been put on screen, and whether
    /// that surface is one the user can see. This is what acks a frame to the
    /// compositor, so it must fire on presentation and not on arrival: see
    /// [`Scene::paint`].
    pub(super) acks: Rc<RefCell<Option<Ack>>>,
    /// Asks the compositor for a keyframe. A decoder that has just been rebuilt
    /// has no reference frame, and every delta until the next keyframe is so
    /// much black.
    pub(super) keyframes: Rc<RefCell<Option<Keyframes>>>,
    /// Where the windows of this tab sat before it was last reloaded.
    pub(super) remembered: Rc<RefCell<HashMap<u64, Placement>>>,
    pub latency: Rc<Latency>,
    pub(super) top: Rc<Cell<i32>>,
    pub(super) opened: Rc<Cell<i32>>,
}

impl Scene {
    #[must_use]
    pub fn new(latency: Rc<Latency>) -> Self {
        let scene = Self::empty(latency);
        // Every change to the window list is a change worth surviving a reload,
        // and there is no one moment to hook: a move, a workspace send and a
        // minimize are three different call sites. Watching the list catches
        // all of them and anything added later.
        //
        // ponytail: that includes every frame of a drag. It is a few dozen
        // bytes into `sessionStorage`; throttle it if a profile ever says so.
        let windows = scene.windows;
        Effect::new(move |_| windows.with(|open| remembered::save(open)));
        scene
    }

    fn empty(latency: Rc<Latency>) -> Self {
        Self {
            windows: RwSignal::new(Vec::new()),
            applications: RwSignal::new(Vec::new()),
            tray: RwSignal::new(Vec::new()),
            tray_menu: RwSignal::new(None),
            workspace: RwSignal::new(0),
            cursor: RwSignal::new(String::from("default")),
            requests: RwSignal::new(None),
            dragging: RwSignal::new(None),
            captured: RwSignal::new(false),
            fullscreen: RwSignal::new(false),
            wallpaper: RwSignal::new(None),
            virtual_cursor: RwSignal::new(None),
            focused: RwSignal::new(None),
            snap_preview: RwSignal::new(None),
            alt_tab: RwSignal::new(None),
            toasts: RwSignal::new(Vec::new()),
            settings: Settings::load(),
            cursor_icon: RwSignal::new(String::from("default")),
            cursors: RwSignal::new(Arc::default()),
            resizing: RwSignal::new(None),
            page_size: RwSignal::new((0, false)),
            titlebar_drag: RwSignal::new(None),
            titlebar_menu: RwSignal::new(None),
            launcher_open: RwSignal::new(false),
            views: Rc::new(RefCell::new(HashMap::new())),
            pending: Rc::new(RefCell::new(HashMap::new())),
            acks: Rc::new(RefCell::new(None)),
            keyframes: Rc::new(RefCell::new(None)),
            remembered: Rc::new(RefCell::new(remembered::load())),
            latency,
            top: Rc::new(Cell::new(1)),
            opened: Rc::new(Cell::new(0)),
        }
    }

    /// Apply a message from the compositor to the window it names.
    pub fn handle(&self, message: ServerMessage) {
        match message {
            ServerMessage::SurfaceCreated(created) => self.opened(created),
            ServerMessage::Applications(applications) => self.applications.set(applications),
            ServerMessage::Tray { items } => {
                // A menu whose item has gone would hang there with nothing to
                // send its clicks to.
                if let Some((id, _)) = self.tray_menu.get_untracked()
                    && !items.iter().any(|item| item.id == id)
                {
                    self.tray_menu.set(None);
                }
                self.tray.set(items);
            }
            ServerMessage::TrayMenu { id, items } => self.tray_menu.set(Some((id, items))),
            ServerMessage::SurfaceTitle { id, title } => {
                self.windows.update(|ws| {
                    if let Some(window) = ws.iter_mut().find(|w| w.id == id.0) {
                        window.title = title;
                    }
                });
            }
            ServerMessage::SurfaceAppId { id, app_id } => {
                self.windows.update(|ws| {
                    if let Some(window) = ws.iter_mut().find(|w| w.id == id.0) {
                        window.app_id = Some(app_id);
                    }
                });
            }
            ServerMessage::SurfaceFrame(frame) => {
                let views = self.views.borrow();
                let Some(view) = views.get(&frame.id.0) else {
                    self.pending.borrow_mut().insert(frame.id.0, frame);
                    return;
                };
                self.paint(view, frame);
            }
            ServerMessage::Cursor { name } => self.cursor.set(name),
            ServerMessage::Cursors { shapes } => {
                let art = shapes
                    .iter()
                    .filter_map(|shape| Some((shape.name.clone(), CursorArt::draw(shape)?)))
                    .collect();
                self.cursors.set(Arc::new(art));
            }
            // Straight onto the browser's clipboard: nothing in the shell wants
            // to hold a copy of it, and the point is to paste it elsewhere.
            ServerMessage::Clipboard { data } => self.copied(data),
            ServerMessage::SurfaceRequest { id, request } => {
                self.requests.set(Some((id.0, request)));
            }
            ServerMessage::PointerConstraint { id, locked } => {
                self.windows.update(|ws| {
                    if let Some(window) = ws.iter_mut().find(|w| w.id == id.0) {
                        window.pointer_locked = locked;
                    }
                });
                // The game's lock is taken on its canvas and the user's own on
                // the desktop, which is how the two are told apart: a game
                // letting go (Minecraft's pause menu) gives the real pointer
                // back, while a desktop the user captured stays captured and
                // simply routes the motion to the game while it holds it.
                let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
                    return;
                };
                let held = doc.pointer_lock_element();
                if locked {
                    if held.is_none()
                        && let Some(view) = self.views.borrow().get(&id.0)
                    {
                        view.canvas.request_pointer_lock();
                    }
                } else if held.is_some_and(|el| el.is_instance_of::<HtmlCanvasElement>()) {
                    doc.exit_pointer_lock();
                }
            }
            // Played by the page, handled before this (see `desktop::connect`):
            // no window owns it and nothing about it is drawn.
            // Answered by the shell, which has the transport: see `connect`.
            ServerMessage::Audio { .. } | ServerMessage::Screenshot => {}
            ServerMessage::Wallpaper { url } => {
                self.wallpaper.set(url);
            }
            ServerMessage::Notification(notification) => self.notified(notification),
            ServerMessage::NotificationClosed { id } => {
                self.toasts
                    .update(|ts| ts.retain(|t| t.notification != Some(id)));
            }
            ServerMessage::SurfaceDestroyed { id } => {
                self.views.borrow_mut().remove(&id.0);
                self.windows.update(|ws| ws.retain(|w| w.id != id.0));
                // A window that vanished mid-drag takes the drag with it.
                if self.dragging.get_untracked() == Some(id.0) {
                    self.dragging.set(None);
                }
                if self.focused.get_untracked() == Some(id.0) {
                    let current_ws = self.workspace.get_untracked();
                    let next_top = self.windows.with(|ws| {
                        ws.iter()
                            .filter(|w| w.workspace == current_ws && !w.minimized)
                            .max_by_key(|w| w.z)
                            .map(|w| w.id)
                    });
                    self.focused.set(next_top);
                }
            }
        }
    }

    /// Say that a surface's frame is now on screen, and ask for the next one.
    ///
    /// Called on presentation rather than on arrival. The browser drives the
    /// frame clock (Decision 3), and it can only do that by acking what it has
    /// actually drawn: acking on receipt told the compositor to send more while
    /// the decoder was still working through the last batch, which is an
    /// unbounded decode queue and exactly the backlog the clock exists to stop.
    pub(super) fn presented(&self, id: SurfaceId) {
        let visible = self.is_visible(id);
        if let Some(ack) = self.acks.borrow().as_ref() {
            ack(id, visible);
        }
    }

    /// A client copied something: onto the browser's own clipboard, so it can
    /// be pasted anywhere on this machine.
    fn copied(&self, data: webland_protocol::ClipboardData) {
        let scene = self.clone();
        crate::input::set_clipboard(data, move || {
            scene.show_toast(
                "Copy did not reach your clipboard",
                Some(String::from(
                    "browsers only allow it on https or localhost, so pasting elsewhere gives what was there before",
                )),
            );
        });
    }

    /// Be told when a surface can make no use of anything but a keyframe.
    pub fn on_keyframe_wanted(&self, request: impl Fn() + 'static) {
        *self.keyframes.borrow_mut() = Some(Box::new(request));
    }

    /// Be told when a frame has been presented, so it can be acked.
    ///
    /// The second argument is whether the surface is on screen: a hidden window
    /// is still decoded and still acked, only far more slowly, and the pacing
    /// that decides how slowly belongs with the transport.
    pub fn on_presented(&self, ack: impl Fn(SurfaceId, bool) + 'static) {
        *self.acks.borrow_mut() = Some(Box::new(ack));
    }

    /// Draw one frame into the view that owns it.
    fn paint(&self, view: &View, frame: SurfaceFrame) {
        let id = frame.id;
        if frame.codec == Codec::H264 {
            // Decoding is asynchronous and finishes on the GPU later, so the
            // ack comes from the decoder's own callback; except when the chunk
            // was never queued, which produces no callback and would leave the
            // surface waiting forever.
            let queued = view
                .decoder
                .as_ref()
                .is_some_and(|decoder| decoder.decode(&frame.payload));
            if !queued {
                // A decoder with no configuration drops everything until a
                // keyframe, and the compositor sends one only when asked.
                if view
                    .decoder
                    .as_ref()
                    .is_some_and(Decoder::take_keyframe_request)
                    && let Some(request) = self.keyframes.borrow().as_ref()
                {
                    request();
                }
                self.presented(id);
            }
        } else {
            view.renderer
                .borrow_mut()
                .handle(ServerMessage::SurfaceFrame(frame));
            self.latency.frame_drawn(self.in_focus(id.0));
            self.presented(id);
        }
    }

    /// Whether a surface is the focused window or hangs off it (a menu of it),
    /// which is where keys and clicks go.
    fn in_focus(&self, id: u64) -> bool {
        // A page for one window sends its keys there, whatever it raised.
        let Some(focused) = super::solo_window().or_else(|| self.focused.get_untracked()) else {
            return false;
        };
        self.windows.with_untracked(|windows| {
            let mut at = id;
            for _ in 0..16 {
                if at == focused {
                    return true;
                }
                let Some(parent) = windows.iter().find(|w| w.id == at).and_then(|w| w.parent)
                else {
                    return false;
                };
                at = parent.parent.0;
            }
            false
        })
    }

    /// Give a window's canvas a renderer, once Leptos has mounted it.
    ///
    /// Returns `true` the first time a surface is attached, which is the moment
    /// to ask for a keyframe: frames that arrived before this had nowhere to go.
    pub fn attach(&self, id: u64, canvas: &HtmlCanvasElement) -> bool {
        if self.views.borrow().contains_key(&id) {
            return false;
        }
        // Size the bitmap here rather than from the view. Assigning `width` or
        // `height` clears a canvas even when the value does not change, and a
        // reactive attribute would do exactly that on the next render, wiping
        // the frame just drawn, with no new frame coming for an idle client.
        if let Some((width, height)) = self
            .windows
            .with_untracked(|ws| ws.iter().find(|w| w.id == id).map(|w| (w.width, w.height)))
        {
            canvas.set_width(width);
            canvas.set_height(height);
        }
        let Ok(canvas2d) = SurfaceRenderer::new(canvas.clone()) else {
            return false;
        };
        let renderer = Rc::new(RefCell::new(canvas2d));
        let drawing = renderer.clone();
        let drawn = self.latency.clone();
        // A clone of the scene, held by the view it is about. The cycle is
        // broken where the view is: `SurfaceDestroyed` drops it, and with it the
        // decoder, its callback and this.
        let scene = self.clone();
        let decoder = Decoder::new(move |frame| {
            drawing.borrow_mut().draw_video_frame(frame);
            drawn.frame_drawn(scene.in_focus(id));
            // On screen now, and only now: this is the ack that asks the
            // compositor for the next frame of this surface.
            scene.presented(SurfaceId(id));
        })
        .ok();
        let view = View {
            canvas: canvas.clone(),
            renderer,
            decoder,
        };
        // Anything that arrived while this canvas was still being mounted.
        if let Some(frame) = self.pending.borrow_mut().remove(&id) {
            self.paint(&view, frame);
        }
        self.views.borrow_mut().insert(id, view);
        true
    }

    /// A surface was announced: a new window, or one that changed size.
    fn opened(&self, created: SurfaceCreated) {
        let id = created.id.0;
        let (width, height) = (created.size.width, created.size.height);
        // The window's box is in device pixels and the content rectangle in
        // the image's, which differ for a client that drew at 1x on a denser
        // screen: its box is that much bigger than its pixels.
        let shown = |pixels: u32| pixels * created.scale / UNSCALED;
        if self.windows.with(|ws| ws.iter().any(|w| w.id == id)) {
            // A resize, not a new window: the canvas follows the
            // surface, and this is the only moment its bitmap should be
            // reallocated, which also clears it, hence the keyframe
            // that always accompanies a resize.
            self.windows.update(|ws| {
                if let Some(window) = ws.iter_mut().find(|w| w.id == id) {
                    window.image = (width, height);
                    window.content = created.content;
                    // A menu that was repositioned is announced again
                    // at the same size, and hangs somewhere new.
                    window.parent = created.parent;
                    window.width = shown(created.content.width);
                    window.height = shown(created.content.height);
                    // Re-sent with every announce, and worth taking: a
                    // client that bound the decoration protocol late
                    // would otherwise keep the chrome it opened with.
                    window.decorated = created.decorated;
                    window.overlay = created.overlay;
                }
            });
            if let Some(view) = self.views.borrow().get(&id)
                && (view.canvas.width() != width || view.canvas.height() != height)
            {
                view.canvas.set_width(width);
                view.canvas.set_height(height);
            }
            return;
        }
        // A popup is placed by its client, against the window that
        // opened it, so it takes no place in the cascade and none in
        // the stack: it draws above its parent, wherever that is.
        let offset = if created.parent.is_some() || created.floating {
            0
        } else {
            let offset = self.opened.get() * CASCADE;
            self.opened.set(self.opened.get() + 1);
            offset
        };
        self.top.set(self.top.get() + 1);
        // A window the tab has seen before goes back where it was, which is
        // what makes a reload a redraw rather than a reshuffle.
        let remembered = created
            .parent
            .is_none()
            .then(|| self.remembered.borrow().get(&id).copied())
            .flatten();
        // A dialog opens centred over the window it belongs to, or over the
        // desktop if it belongs to none. The cascade only ever grew, so after
        // a few windows a dialog opened half off the bottom right corner.
        let centre = (created.parent.is_none() && created.floating).then(|| {
            let bounds = geometry::desktop_bounds();
            let over = created
                .transient_for
                .and_then(|parent| {
                    self.windows.with_untracked(|ws| {
                        ws.iter().find(|w| w.id == parent.0).map(|w| {
                            let (width, height) =
                                geometry::frame_size(w.width, w.height, w.decorated);
                            (f64::from(w.x), f64::from(w.y), width, height)
                        })
                    })
                })
                .unwrap_or((0.0, 0.0, bounds.0, bounds.1));
            let size = geometry::frame_size(
                shown(created.content.width),
                shown(created.content.height),
                created.decorated,
            );
            geometry::centered(size, over, bounds)
        });
        let (x, y) = remembered.map_or_else(
            || centre.unwrap_or((40 + offset, 40 + offset)),
            |placement| (placement.x, placement.y),
        );
        self.windows.update(|ws| {
            ws.push(WindowState {
                id,
                width: shown(created.content.width),
                height: shown(created.content.height),
                image: (width, height),
                content: created.content,
                title: String::from("…"),
                app_id: None,
                x,
                y,
                z: 0,
                minimized: remembered.is_some_and(|placement| placement.minimized),
                parent: created.parent,
                transient_for: created.transient_for.map(|parent| parent.0),
                decorated: created.decorated,
                // Where the user is looking. Launching something from
                // workspace 3 and having it open on 1 is the behaviour
                // nobody wants.
                workspace: remembered
                    .map_or_else(|| self.workspace.get_untracked(), |p| p.workspace),
                restore: None,
                pointer_locked: false,
                snap: None,
                floating: None,
                overlay: created.overlay,
            });
        });
        if created.parent.is_none() {
            self.raise(created.id);
        }
    }
}
