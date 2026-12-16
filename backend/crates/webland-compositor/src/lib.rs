//! Wayland compositor for Webland.
//!
//! Built on [`smithay`]. Wayland-first, but not Wayland-only: X11 clients run
//! through `XWayland`, which lives in [`xwayland`] and reaches the rest of this
//! module as surfaces like any other.
//!
//! [`run_winit`] renders mapped surfaces into a window on the host desktop, so
//! a real Wayland client can connect and be seen without a browser.
//!
//! Adapted from smithay's `minimal` example, routed through
//! `smithay::reexports::*` and kept free of `unsafe` (the workspace denies it,
//! which is why child environments are set per-`Command` rather than via the
//! now-`unsafe` `std::env::set_var`).

// This crate is a thin integration layer over smithay, whose API forces casts
// and unwraps that pedantic would otherwise flag on our side.
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::default_trait_access,
    clippy::needless_pass_by_value,
    // `Webland` is the compositor's state, and the flags in it are independent
    // facts about independent protocols. Folding them into an enum would say
    // they are alternatives, which they are not.
    clippy::struct_excessive_bools
)]

/// Re-exported so downstream crates pin one Wayland stack.
pub use smithay;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::os::unix::io::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use webland_core::{Rect, Size, SurfaceId};
use webland_protocol::{
    Anchor, ClientMessage, ClipboardData, Codec, InputEvent, Press, ServerMessage, SurfaceCreated,
    SurfaceFrame, WindowRequest,
};

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::gbm::GbmDevice;
pub mod apps;
mod clipboard;
mod cursors;
pub mod encode;
mod keys;
mod screencopy;
pub mod spawn;
mod viewers;
mod xwayland;

use smithay::backend::allocator::{Buffer, Fourcc, Modifier};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::input::{
    Axis, AxisSource, ButtonState, InputEvent as BackendInputEvent, KeyState, KeyboardKeyEvent,
    Keycode,
};
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::{
    CommitCounter, RendererSurfaceStateUserData, draw_render_elements, on_commit_buffer_handler,
    with_renderer_surface_state,
};
use smithay::backend::renderer::{
    Bind, Color32F, ExportMem, Frame, ImportDma, Offscreen, Renderer,
};
use smithay::backend::winit::{self, WinitEvent};
use smithay::input::keyboard::{FilterResult, KeyboardHandle, XkbConfig};
use smithay::desktop::{
    LayerSurface, PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab,
    WindowSurfaceType, find_popup_root_surface, layer_map_for_output,
    utils::{bbox_from_surface_tree, under_from_surface_tree},
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorImageStatus, Focus, MotionEvent, PointerHandle,
    RelativeMotionEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{
    ClientData, ClientId, DisconnectReason, ObjectId,
};
use smithay::reexports::wayland_server::protocol::wl_buffer;
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::reexports::wayland_server::protocol::wl_seat;
use smithay::reexports::wayland_server::protocol::wl_surface::{self, WlSurface};
use smithay::reexports::wayland_server::{Client, Display, ListeningSocket, Resource};
use smithay::reexports::winit::platform::pump_events::PumpStatus;
use smithay::utils::{
    Clock, Logical, Monotonic, Physical, Point, Rectangle, SERIAL_COUNTER, Serial, Transform,
};
use smithay::wayland::presentation::{
    PresentationFeedbackCachedState, PresentationState, Refresh,
};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes, TraversalAction,
    get_children, send_surface_state, with_surface_tree_downward,
};
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf,
};
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
    set_data_device_focus,
};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::compositor::SubsurfaceCachedState;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XDG_TOPLEVEL_ROLE,
    XdgShellHandler, XdgShellState,
};
use smithay::wayland::shell::xdg::decoration::{
    XdgDecorationHandler, XdgDecorationState,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::xdg_foreign::{XdgForeignHandler, XdgForeignState};
use smithay::wayland::fractional_scale::{
    FractionalScaleHandler, FractionalScaleManagerState, with_fractional_scale,
};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::pointer_constraints::{
    PointerConstraint, PointerConstraintsHandler, PointerConstraintsState, with_pointer_constraint,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::reexports::calloop::{EventLoop, LoopHandle};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode as Trigger, PostAction};
pub use smithay::reexports::calloop::ping::{PingSource, make_ping};
pub use viewers::{FromViewer, Viewer};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::shell::wlr_layer::{
    Layer, LayerSurface as WlrLayerSurface, LayerSurfaceData, WlrLayerShellHandler,
    WlrLayerShellState,
};
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::wayland::shm::{ShmHandler, ShmState, with_buffer_contents};
use smithay::wayland::xwayland_shell::XWaylandShellState;
use smithay::xwayland::{X11Surface, X11Wm, XWaylandClientData};
use smithay::{
    delegate_compositor, delegate_cursor_shape, delegate_data_device, delegate_dmabuf,
    delegate_fractional_scale, delegate_layer_shell, delegate_output, delegate_pointer_constraints,
    delegate_presentation, delegate_primary_selection, delegate_relative_pointer, delegate_seat,
    delegate_shm,
    delegate_viewporter, delegate_xdg_decoration, delegate_xdg_foreign, delegate_xdg_shell,
    delegate_xwayland_shell,
};

/// Set to end the main loop at its next pass.
///
/// A signal used to kill the process where it stood, so nothing `main` held was
/// dropped: the session's `dbus-daemon` outlived every server stopped with
/// Ctrl+C, one orphan per run. Returning from the loop instead lets `main`
/// unwind and take the bus and the audio sink down with it.
static STOP: AtomicBool = AtomicBool::new(false);

/// Ask the compositor to stop. Safe from any thread; the loop sees it within a
/// frame, since it never waits longer than one tick.
pub fn stop() {
    STOP.store(true, Ordering::Relaxed);
}

/// Compositor state. Holds the protocol globals and the seat; owns everything a
/// Wayland client interacts with.
#[derive(Debug)]
pub struct Webland {
    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    dmabuf_state: DmabufState,
    seat_state: SeatState<Self>,
    data_device_state: DataDeviceState,
    primary_selection_state: PrimarySelectionState,
    _relative_pointer_state: RelativePointerManagerState,
    _pointer_constraints_state: PointerConstraintsState,
    pointer_location: Point<f64, Logical>,
    /// The browser's window, told to clients as a monitor. See [`browser_output`].
    output: Output,
    /// The desktop the browser shows, in logical pixels: the output's size.
    /// Not `size`, which is what a new window opens at.
    screen: (i32, i32),
    /// Surfaces drawn over the desktop rather than in a window: slurp's
    /// selection, a launcher. Laid out on `output` by smithay's `LayerMap`.
    layer_shell_state: WlrLayerShellState,
    /// grim's captures, waiting on the browser for the picture.
    screencopy: screencopy::Screencopy,
    /// The `xwayland_shell_v1` global, which is how `XWayland` tells the
    /// compositor that a `wl_surface` is the one an X window draws into.
    xwayland_shell_state: XWaylandShellState,
    /// `zxdg_exporter_v2` and `zxdg_importer_v2`: how a dialog from another
    /// connection names the window it belongs to. Chrome's GTK dialogs ("Save
    /// as", "Open") are such dialogs: GTK has a connection of its own, and is
    /// given Chrome's window as an exported handle.
    xdg_foreign_state: XdgForeignState,
    /// `wp_presentation`: when a client's frame went out, and at what refresh.
    /// Chrome paces its drawing to it; without it, it assumes 60 Hz (see
    /// [`presented`]).
    _presentation: PresentationState,
    /// The clock `wp_presentation` reports in.
    clock: Clock<Monotonic>,
    /// Frames reported presented, for `wp_presentation_feedback.presented`.
    presented: u64,
    /// The window manager for the X server, once it is up. `None` without one,
    /// which is a desktop that runs Wayland clients and no X ones.
    xwm: Option<X11Wm>,
    /// The X display number, for `DISPLAY` in what the browser launches.
    xdisplay: Option<u32>,
    /// Set once the X server has reported that it died. Startup reads it so a
    /// server that failed on the way up is not waited out to the timeout.
    xwayland_gone: bool,
    /// Mapped X windows. Kept apart from `xdg_shell_state` because X windows are
    /// not `xdg_toplevel`s: they are captured and streamed the same way, but
    /// everything the compositor says back to one is said in X.
    x11: Vec<X11Surface>,
    seat: Seat<Self>,
    /// Set by the browser on connect: send whole surfaces on the next frame,
    /// because a joiner has nothing for a damage rectangle to land on.
    keyframe: bool,
    /// How often frame callbacks fire: the browser's refresh, once it says.
    frame_interval: std::time::Duration,
    /// The browser's refresh, in millihertz, which the output reports.
    refresh: i32,
    /// The surface the browser last raised, which is where input goes.
    focus: Option<SurfaceId>,
    /// The size to configure toplevels at, as the browser last reported it,
    /// in logical pixels: the browser's device pixels over `scale`.
    size: (i32, i32),
    /// What the browser maximizes a window to, in logical pixels: a client
    /// that draws its own titlebar, and one the shell frames. A new window
    /// opens at one of these.
    maximized: (i32, i32),
    framed: (i32, i32),
    /// Whether `size` came from a browser yet, rather than from `WEBLAND_SIZE`.
    measured: bool,
    /// The browser's `devicePixelRatio`, which is the output's scale.
    scale: f64,
    /// Send the launcher's list on the next pass.
    announce_applications: bool,
    /// Toplevels that asked the compositor to decorate them, and so must not be
    /// given a second titlebar by the shell. See [`Webland::decorates_itself`].
    server_decorated: HashSet<ObjectId>,
    /// Move, maximize and minimize asked for by a client's own titlebar, waiting
    /// to go to the browser, which owns where windows sit.
    requests: Vec<(ObjectId, WindowRequest)>,
    /// An X window just raised, and until when to wait for X to say it has
    /// restacked it: see [`Webland::raise_x11`].
    x11_restack: Option<(X11Surface, std::time::Instant)>,
    /// Browser input waiting behind `x11_restack`, oldest first.
    held_input: Vec<(Viewer, InputEvent)>,
    /// Who is watching, which of them sizes the desktop, and where each one
    /// last put the keyboard.
    viewers: viewers::Viewers,
    /// Who has the keyboard while more than one person types: see [`keys`].
    keys: keys::KeyLease,
    /// When the key now on its way through the client went in, and when the
    /// commit after it arrived: the stages `RUST_LOG=latency=debug` times.
    /// Rough by design: the first commit and the first packet of any surface
    /// after the key, which on a quiet desktop are the ones it caused.
    traced_key: Option<std::time::Instant>,
    traced_commit: Option<std::time::Instant>,
    /// The layout and variant the seat's keymap was built from: see
    /// [`use_keymap`].
    keymap: (String, String),
    /// Open popups (menus, tooltips, combobox lists) oldest first, so a
    /// submenu always follows the menu it came from.
    popups: Vec<PopupSurface>,
    /// The same popups as smithay tracks them, which is what a grab is taken
    /// against. Kept alongside the list above rather than instead of it: that
    /// list is what gets streamed and anchored, this is what owns the seat.
    popup_manager: PopupManager,
    /// The size each open popup's window had when the popup was last placed:
    /// see [`reconstrain_popups`].
    popup_windows: HashMap<ObjectId, smithay::utils::Size<i32, Logical>>,
    /// Needed to hand the seat a selection the browser owns.
    dh: DisplayHandle,
    /// The browser's clipboard, which is what clients are given when they paste.
    clipboard: ClipboardData,
    /// Something a client copied, on its way to the browser. A pipe read cannot
    /// happen inline (the client writes when it feels like it) so the read
    /// runs on a thread and the answer arrives here.
    copied: std::sync::mpsc::Sender<ClipboardData>,
    pastes: std::sync::mpsc::Receiver<ClipboardData>,
    /// The compositor's own event loop, which X11 selection transfers and the
    /// deferred selection reads are run on.
    loop_handle: LoopHandle<'static, Webland>,
    /// What the pointer currently looks like, as a CSS cursor keyword.
    cursor: String,
    /// Tell the browser about the cursor on the next pass.
    announce_cursor: bool,
    /// Send the host's cursor theme on the next pass. Once per browser: the
    /// pictures are the same all session, and only a browser that has just
    /// arrived is without them.
    announce_cursors: bool,
}

impl BufferHandler for Webland {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for Webland {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    /// The X server is a client the compositor never inserted, smithay does it,
    /// with client data of smithay's own, so there are two places the state can
    /// live and neither is a safe assumption.
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<XWaylandClientData>() {
            return &data.compositor_state;
        }
        &client
            .get_data::<ClientState>()
            .expect("client inserted without compositor state")
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        if let Some(key) = self.traced_key.take() {
            let now = std::time::Instant::now();
            tracing::debug!(target: "latency", key_to_commit_us = now.duration_since(key).as_micros(), "key → commit");
            self.traced_commit = Some(now);
        }
        // This also moves the commit's damage into the surface's renderer
        // state, converted to buffer coordinates, which is where
        // `damage_since` reads it, so nothing else needs doing here.
        on_commit_buffer_handler::<Self>(surface);
        // A popup counts as mapped on its first commit, and a grab taken
        // against one that is not mapped yet is refused.
        self.popup_manager.commit(surface);
        // A layer surface is configured once its first commit has said what it
        // wants, its anchors and its size, and laid out again on every one
        // after, in case that changed.
        let mut layers = layer_map_for_output(&self.output);
        if let Some(layer) = layers
            .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
            .cloned()
        {
            layers.arrange();
            let configured = smithay::wayland::compositor::with_states(surface, |states| {
                states
                    .data_map
                    .get::<LayerSurfaceData>()
                    .and_then(|data| Some(data.lock().ok()?.initial_configure_sent))
            });
            if configured == Some(false) {
                layer.layer_surface().send_configure();
            }
        }
        drop(layers);
        if let Some(toplevel) = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .find(|toplevel| toplevel.wl_surface() == surface)
            && !toplevel.is_initial_configure_sent()
        {
            self.open(toplevel);
        }
    }
}

impl WlrLayerShellHandler for Webland {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    /// Mapped now and configured on its first commit (see `commit`), which is
    /// when its anchors and size are known. Whatever output it named, there
    /// is only the one.
    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        _output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        self.output.enter(surface.wl_surface());
        tell_scale(surface.wl_surface(), self.scale);
        if let Err(err) =
            layer_map_for_output(&self.output).map_layer(&LayerSurface::new(surface, namespace))
        {
            tracing::warn!(%err, "could not map a layer surface");
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let mut layers = layer_map_for_output(&self.output);
        let layer = layers
            .layers()
            .find(|layer| *layer.layer_surface() == surface)
            .cloned();
        if let Some(layer) = layer {
            layers.unmap_layer(&layer);
        }
    }
}

impl XdgShellHandler for Webland {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // Headless has no output, so clients have no size to render at and pick
        // a small default. Tell them the browser's, which `ClientMessage::Resize`
        // keeps current; `WEBLAND_SIZE` is only the value before one arrives.
        tracing::info!("new xdg toplevel");
        // Without this a client knows the output exists but not that it is on
        // it, which is the half of the answer GTK reads the scale from.
        self.output.enter(surface.wl_surface());
        tell_scale(surface.wl_surface(), self.scale);
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Activated);
            // Tiled on all four edges, which is a lie about the layout told for
            // its side effect: a self-decorating client drops its drop shadow
            // and its rounded corners when an edge is tiled, because neither
            // makes sense against a neighbour. Without it the client's shadow
            // margin is part of the buffer, and a margin that is transparent to
            // the client is opaque black once encoded, a black band around
            // every GTK window. Tiling compositors use exactly this trick.
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                state.states.set(edge);
            }
        });
        // Configured on its first commit (see `commit`), once it has said
        // whether it is a dialog and who draws its titlebar.
    }

    /// A menu, a tooltip, a combobox list: a surface the client places itself,
    /// against the window that opened it.
    ///
    /// The positioner does the placing, anchor rectangle, gravity and offset,
    /// all of it relative to the parent's window geometry, and smithay works
    /// the rectangle out. As a rule nothing here constrains it to the screen:
    /// the browser knows where the parent window actually sits and the
    /// compositor does not.
    ///
    /// A popup of a maximized window is kept inside that window, by the
    /// positioner's own rules: the window is the desktop, so a menu past its
    /// edge is a menu past the screen's. Chrome's main menu, longer than a
    /// short browser window, ran off the bottom of the page and its last items
    /// could not be reached. Any other window may sit anywhere in the browser,
    /// which only the browser knows, so its popups go where the client asked.
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        tell_scale(surface.wl_surface(), self.scale);
        let geometry = match popup_bounds(self, &surface) {
            Some((target, _)) if on_maximized_window(self, &surface) => {
                positioner.get_unconstrained_geometry(target)
            }
            _ => positioner.get_geometry(),
        };
        surface.with_pending_state(|state| {
            state.geometry = geometry;
        });
        // An error means the popup is already mapped, which is not ours to
        // configure a second time.
        if surface.send_configure().is_err() {
            return;
        }
        if let Err(err) = self
            .popup_manager
            .track_popup(PopupKind::Xdg(surface.clone()))
        {
            tracing::warn!(%err, "could not track a popup");
        }
        self.popups.push(surface);
    }

    /// A popup asking for the pointer means a menu, and the grab is the whole
    /// difference between a menu and a picture of one.
    ///
    /// Granting it is what puts the seat on the popup. A client that asks for a
    /// grab and is given nothing reads the first button press as a press
    /// somewhere else and rolls the menu up instead of activating what was
    /// clicked: which is exactly what Firefox did here, the press landing on the
    /// menu, the menu closing, and the item never running.
    ///
    /// The browser still says what is focused and [`dismiss_popups`] still
    /// closes menus when it names something else. This is the client's half of
    /// the same story, and the two stay consistent because a popup that goes
    /// away ends the grab.
    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Self>::from_resource(&seat) else {
            return;
        };
        let popup = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        let grab = match self
            .popup_manager
            .grab_popup(root.into(), popup, &seat, serial)
        {
            Ok(grab) => grab,
            Err(err) => {
                tracing::debug!(%err, "a popup was refused its grab");
                return;
            }
        };
        // Never over a grab already in progress: the button that opened the menu
        // is still down, and smithay holds the pointer for it until it comes
        // back up. Taking the pointer here would drop that release.
        if let Some(pointer) = seat.get_pointer()
            && !pointer.is_grabbed()
        {
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Clear);
        }
        if let Some(keyboard) = seat.get_keyboard()
            && !keyboard.is_grabbed()
        {
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
    }

    /// The gestures a self-decorating client makes on its own titlebar.
    ///
    /// The shell owns window position, stacking and which windows are hidden, so
    /// none of this can be answered here: it is forwarded to the browser, which
    /// does the same thing it does when its own chrome is clicked. Queued rather
    /// than sent, because the transport is only in reach once a frame goes out.
    fn move_request(&mut self, surface: ToplevelSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        self.requests
            .push((surface.wl_surface().id(), WindowRequest::Move));
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.requests
            .push((surface.wl_surface().id(), WindowRequest::Maximize));
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.requests
            .push((surface.wl_surface().id(), WindowRequest::Unmaximize));
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        self.requests
            .push((surface.wl_surface().id(), WindowRequest::Minimize));
    }

    /// The client moved a popup that is already up: a menu that would have run
    /// off the screen, usually.
    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        surface.send_repositioned(token);
    }
}

/// Webland draws window chrome itself, in the browser (see
/// `frontend/src/desktop`), and a client that will go either way is told to
/// leave it to the shell: one that falls back to client-side decorations puts a
/// second titlebar, with a second set of buttons, inside the one the shell
/// already drew.
///
/// A client that asks to draw its own frame is let, though. Chrome draws its
/// tab strip, with its own window buttons, where the titlebar goes, and up to
/// at least version 158 it did so whatever mode it was configured with, so
/// overruling it only stacked the shell's titlebar on top of Chrome's. The
/// protocol leaves the choice to the compositor; granting the request gives
/// the window the look it has on any desktop that lets clients decorate, and
/// its titlebar gestures arrive as move and maximize requests, which the shell
/// already answers.
impl XdgDecorationHandler for Webland {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.decorate(&toplevel, DecorationMode::ServerSide);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        self.decorate(&toplevel, mode);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.decorate(&toplevel, DecorationMode::ServerSide);
    }
}

impl Webland {
    /// Whether this toplevel draws its own titlebar.
    ///
    /// A client that never creates a decoration object has no way to be told the
    /// compositor decorates, and xdg-decoration says to assume it decorates
    /// itself, which is exactly what GTK does, since it does not implement the
    /// protocol at all. The shell skips its chrome for these, or the window
    /// wears two titlebars.
    fn decorates_itself(&self, surface: &WlSurface) -> bool {
        // An X client never implements `xdg-decoration`; it says the same thing
        // through `_MOTIF_WM_HINTS`, which is what `is_decorated` reads, and it
        // reads it as "this window is client-side decorated", already the way
        // round this asks. Not negated: an X client says nothing about motif
        // hints far more often than not, and that silence means it wants the
        // window manager's frame, which is the shell's to draw.
        if let Some(window) = self.x11_for(surface) {
            return window.is_decorated();
        }
        !self.server_decorated.contains(&surface.id())
    }

    /// Tell a toplevel who draws its decorations: the client only when it
    /// asked to. Before its first commit this rides along with the initial
    /// configure instead.
    ///
    /// A maximized window that changes sides gains or loses the shell's
    /// titlebar, so it is given the room it has now.
    fn decorate(&mut self, toplevel: &ToplevelSurface, requested: DecorationMode) {
        let id = toplevel.wl_surface().id();
        let (mode, changed, room) = if matches!(requested, DecorationMode::ClientSide) {
            let changed = self.server_decorated.remove(&id);
            (DecorationMode::ClientSide, changed, self.maximized)
        } else {
            let changed = self.server_decorated.insert(id);
            (DecorationMode::ServerSide, changed, self.framed)
        };
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
            if changed && state.states.contains(xdg_toplevel::State::Maximized) {
                state.size = Some(room.into());
            }
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    /// Configure a window the browser has not placed yet: maximized, as the
    /// browser will maximize it on sight, so the client draws once at the
    /// size it keeps. A dialog or a fixed-size window opens at `size`.
    fn open(&self, toplevel: &ToplevelSurface) {
        let surface = toplevel.wl_surface();
        let floating = floats(self, surface);
        let size = match (floating, self.decorates_itself(surface)) {
            (true, _) => self.size,
            (false, true) => self.maximized,
            (false, false) => self.framed,
        };
        toplevel.with_pending_state(|pending| {
            pending.size = Some(size.into());
            if !floating {
                pending.states.set(xdg_toplevel::State::Maximized);
            }
        });
        toplevel.send_configure();
    }
}

impl ShmHandler for Webland {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl DmabufHandler for Webland {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    // Limitation: accepts without importing. The renderer lives in `run_headless`,
    // not in this state, and the formats we advertise came from that same
    // renderer, so a buffer that fails here would be a surprise. A failed
    // import at capture time just skips the frame. Import here (and hold the
    // renderer in `Webland`) if clients ever start seeing silent black windows.
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        _dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let _ = notifier.successful::<Self>();
    }
}

impl SeatHandler for Webland {
    type KeyboardFocus = xwayland::KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&xwayland::KeyboardFocus>) {
        let client = focused
            .and_then(WaylandFocus::wl_surface)
            .and_then(|s| self.dh.get_client(s.id()).ok());
        set_data_device_focus(&self.dh, seat, client.clone());
        set_primary_focus(&self.dh, seat, client);
    }

    /// The client under the pointer has said what the pointer should look like.
    ///
    /// Named shapes only, which is what `wp_cursor_shape_manager_v1` gets from a
    /// client and what a browser can draw without being sent a picture: the
    /// names are CSS's names.
    ///
    /// Limitation: a client that sets a cursor surface instead, an older toolkit,
    /// or one drawing a custom cursor, gets the arrow. Streaming that surface
    /// is another window's worth of machinery for a 24-pixel image; do it if a
    /// real application turns out to need it.
    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        let name = match image {
            CursorImageStatus::Hidden => "none",
            CursorImageStatus::Named(icon) => icon.name(),
            CursorImageStatus::Surface(_) => "default",
        };
        if self.cursor != name {
            self.cursor = name.to_string();
            self.announce_cursor = true;
        }
    }
}

/// Cursor shapes cover tablet tools as well as pointers, and the protocol's
/// delegate asks for both. There is no tablet here (the browser has a mouse)
/// so the defaults, which do nothing, are the whole implementation.
impl smithay::wayland::tablet_manager::TabletSeatHandler for Webland {}

impl PointerConstraintsHandler for Webland {
    /// Only the focused window may take the pointer. A game in the background
    /// that locks would otherwise blank the cursor out from under whatever the
    /// user is using; its lock waits, and `stream_dirty` activates it if and
    /// when the window is focused.
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        let focused = self.seat.get_keyboard().and_then(|k| k.current_focus());
        if focused
            .and_then(|f| f.wl_surface().map(Cow::into_owned))
            .as_ref()
            != Some(surface)
        {
            return;
        }
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(c) = constraint
                && !c.is_active()
            {
                c.activate();
            }
        });
    }

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        self.pointer_location = location;
    }
}

impl DataDeviceHandler for Webland {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl PrimarySelectionHandler for Webland {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}

impl ClientDndGrabHandler for Webland {}
impl ServerDndGrabHandler for Webland {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}

/// Per-client state stored behind each `wl_client`.
#[derive(Default)]
struct ClientState {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {
        tracing::debug!("client initialized");
    }

    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        tracing::debug!("client disconnected");
    }
}

/// The Wayland object behind a surface id the browser named.
///
/// The browser only ever knows [`SurfaceId`]s, which are ours, so every message
/// naming a window arrives needing this translation.
fn object_for(known: &HashMap<ObjectId, Tracked>, id: SurfaceId) -> Option<ObjectId> {
    known
        .iter()
        .find(|(_, tracked)| tracked.id == id)
        .map(|(object, _)| object.clone())
}

/// The toplevel a surface id names, if it is still around.
fn toplevel_for(
    state: &Webland,
    known: &HashMap<ObjectId, Tracked>,
    id: SurfaceId,
) -> Option<ToplevelSurface> {
    let object = object_for(known, id)?;
    state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .find(|toplevel| toplevel.wl_surface().id() == object)
        .cloned()
}

/// Put an X window at a size, or back to the browser's when there is none.
fn configure_x11(state: &Webland, window: &X11Surface, size: Option<Size>) {
    let (width, height) = size.map_or(state.size, |size| state.logical(size));
    if let Err(err) = window.configure(Rectangle::from_size((width, height).into())) {
        tracing::warn!(%err, "could not configure an X11 window");
    }
}

/// The X window a surface id names, if it came from X.
fn x11_for_id(
    state: &Webland,
    known: &HashMap<ObjectId, Tracked>,
    id: SurfaceId,
) -> Option<X11Surface> {
    let object = object_for(known, id)?;
    state
        .x11
        .iter()
        .find(|window| window.wl_surface().map(|s| s.id()) == Some(object.clone()))
        .cloned()
}

/// True when a surface is a menu: an `xdg_popup`, or the X11 equivalent, an
/// override-redirect window the client places and takes down itself.
///
/// A menu must never hold the seat, whichever kind it is. The browser asks for
/// the focus wherever the user clicks, menus included, and handing it over is
/// what closed them:
///
/// - a Wayland client's toplevel gets `wl_keyboard.leave` the moment its own
///   menu is clicked, reads that as its window being deactivated, and rolls the
///   menu up before the release that would have run the item;
/// - an X11 client fares no better, since Xwayland moves the X input focus with
///   the seat and the `FocusOut` that follows means the same thing to a menu.
///
/// Nothing is lost by refusing: a menu belongs to the window that opened it and
/// that window is already focused. Clicking one still raises it in the browser,
/// and clicking anything else still closes it through [`dismiss_popups`].
fn is_menu(state: &Webland, surface: &ObjectId) -> bool {
    state
        .popups
        .iter()
        .any(|popup| popup.wl_surface().id() == *surface)
        || state.x11.iter().any(|window| {
            window.is_override_redirect()
                && window.wl_surface().map(|s| s.id()).as_ref() == Some(surface)
        })
        || state
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .any(|toplevel| {
                overhanging(toplevel.wl_surface())
                    .iter()
                    .any(|child| child.id() == *surface)
            })
}

/// Another window of the browser `WEBLAND_SPAWN` names, on `url` if there is
/// one: the program and its arguments, with no shell to read anything into
/// the address. The server only passes on `http(s)` addresses.
fn open_browser_window(url: Option<&str>, env: &spawn::Env) {
    let Some(program) = std::env::var_os("WEBLAND_SPAWN") else {
        tracing::warn!("asked to open a window, but WEBLAND_SPAWN names no browser");
        return;
    };
    let mut command = env.command(&program);
    command.arg("--new-window");
    if let Some(url) = url {
        command.arg(url);
    }
    match spawn::start(&mut command) {
        Ok(()) => tracing::info!(with_address = url.is_some(), "opened a browser window"),
        Err(err) => tracing::warn!(%err, "could not open a browser window"),
    }
}

/// A window, as the server lists them for pages that are not the desktop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowInfo {
    /// The id the browser knows it by, which a link to it carries.
    pub id: u64,
    pub title: String,
    pub app_id: String,
    /// In the browser's pixels, as last sent.
    pub width: u32,
    pub height: u32,
    /// Who is looking at it: see `Viewers::watching`.
    pub viewers: Vec<String>,
}

/// The windows as of the compositor's last pass.
static WINDOWS: Mutex<Vec<WindowInfo>> = Mutex::new(Vec::new());

/// The desktop's windows, with no menus, panels or anything else that hangs
/// off one, as of the compositor's last pass.
#[must_use]
pub fn windows() -> Vec<WindowInfo> {
    WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Write down what [`windows`] answers with, from what the browser has been
/// told.
fn publish_windows(state: &Webland, known: &HashMap<ObjectId, Tracked>) {
    let list: Vec<WindowInfo> = streamed_surfaces(state)
        .iter()
        .filter_map(|surface| {
            let tracked = known.get(&surface.id())?;
            if tracked.anchor.is_some()
                || tracked.overlay.is_some()
                || is_menu(state, &surface.id())
            {
                return None;
            }
            let size = tracked.size?;
            Some(WindowInfo {
                id: tracked.id.0,
                title: surface_title(state, surface).unwrap_or_default(),
                app_id: surface_app_id(state, surface).unwrap_or_default(),
                width: size.width,
                height: size.height,
                viewers: state.viewers.watching(tracked.id),
            })
        })
        .collect();
    let mut published = WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *published != list {
        *published = list;
    }
}

/// The subsurfaces of a window that reach past its edge.
///
/// Chrome draws its profile and extension menus as subsurfaces of the browser
/// window, placed to fit the screen as Chrome knows it, and in a window smaller
/// than the screen they hang out of the window. Composited into the window's
/// picture, which is cut to the window, the overhang was lost: a menu with its
/// last items missing. These are streamed on their own instead, anchored to the
/// window as a popup is, and the browser draws them over the window and past
/// its edge.
///
/// Only a toplevel's own children, each with everything on it; a popup's
/// subsurfaces stay in the popup's picture.
fn overhanging(root: &WlSurface) -> Vec<WlSurface> {
    if smithay::wayland::compositor::get_role(root) != Some(XDG_TOPLEVEL_ROLE) {
        return Vec::new();
    }
    let Some(window) = window_geometry(root) else {
        return Vec::new();
    };
    get_children(root)
        .into_iter()
        .filter(|child| {
            let reach = bbox_from_surface_tree(child, subsurface_location(child));
            !reach.is_empty() && !window.contains_rect(reach)
        })
        .collect()
}

/// Where a subsurface sits in its parent's coordinates.
fn subsurface_location(surface: &WlSurface) -> Point<i32, Logical> {
    smithay::wayland::compositor::with_states(surface, |states| {
        states
            .cached_state
            .get::<SubsurfaceCachedState>()
            .current()
            .location
    })
}

/// The window an overhanging subsurface hangs from (see [`overhanging`]).
fn overhang_root(surface: &WlSurface) -> Option<WlSurface> {
    let parent = smithay::wayland::compositor::get_parent(surface)?;
    overhanging(&parent).contains(surface).then_some(parent)
}

/// Inject one browser-originated input event into the seat, targeting `surface`.
fn inject_input(
    state: &mut Webland,
    pointer: &PointerHandle<Webland>,
    keyboard: &KeyboardHandle<Webland>,
    surface: &WlSurface,
    event: InputEvent,
    time: u32,
) {
    let serial = SERIAL_COUNTER.next_serial();
    // X picks the window a pointer event goes to by its own stacking, not by
    // the surface it arrived on: see [`Webland::raise_x11`].
    if matches!(
        event,
        InputEvent::PointerMotion { .. } | InputEvent::PointerScroll { .. }
    ) && pointer.current_focus().as_ref() != Some(surface)
    {
        state.raise_x11(surface);
    }
    match event {
        InputEvent::PointerMotion { position, .. } => {
            // The browser points at a pixel of the image it was sent; the client
            // is owed a point in its own surface. Those differ by wherever the
            // image was cut from: nothing for a client sent its whole buffer,
            // the shadow margin for one that was cropped to its window, which is
            // a pointer landing a margin's width from where it was pointed.
            //
            // And by the scale: the image is in the client's pixels, the point
            // it is owed in logical ones.
            let (origin_x, origin_y) = image_origin(surface);
            let scale = image_scale(surface, state.scale);
            let location = Point::from((
                position.x / scale + f64::from(origin_x),
                position.y / scale + f64::from(origin_y),
            ));
            let dx = location.x - state.pointer_location.x;
            let dy = location.y - state.pointer_location.y;
            let grabbed = pointer.is_grabbed();
            let focus = Some(pointer_target(surface, location));
            // The browser sends one ahead of every click and wheel notch, mostly
            // where the pointer already is. Passed on, Xwayland sends it from
            // its absolute pointer device and the scroll from its relative one,
            // and GTK takes each switch as a new start and drops the notch.
            if dx == 0.0
                && dy == 0.0
                && !grabbed
                && pointer.current_focus() == focus.as_ref().map(|(target, _)| target.clone())
            {
                return;
            }
            state.pointer_location = location;
            let motion = MotionEvent {
                location,
                serial,
                time,
            };
            pointer.motion(state, focus.clone(), &motion);
            // A menu's grab outlives the menu until the next motion, which ends
            // it and is dropped, the pointer put back where it last was: the
            // click after a menu closed landed there instead of where aimed.
            if grabbed && !pointer.is_grabbed() {
                pointer.motion(state, focus.clone(), &motion);
            }
            if dx != 0.0 || dy != 0.0 {
                pointer.relative_motion(
                    state,
                    focus,
                    &RelativeMotionEvent {
                        delta: (dx, dy).into(),
                        delta_unaccel: (dx, dy).into(),
                        utime: u64::from(time) * 1000,
                    },
                );
            }
            pointer.frame(state);
        }
        InputEvent::PointerMotionRelative { dx, dy } => {
            let is_locked = with_pointer_constraint(surface, pointer, |constraint| {
                constraint
                    .is_some_and(|c| c.is_active() && matches!(*c, PointerConstraint::Locked(_)))
            });
            if is_locked {
                pointer.relative_motion(
                    state,
                    Some((surface.clone(), (0.0, 0.0).into())),
                    &RelativeMotionEvent {
                        delta: (dx, dy).into(),
                        delta_unaccel: (dx, dy).into(),
                        utime: u64::from(time) * 1000,
                    },
                );
            } else {
                let mut next = state.pointer_location;
                next.x += dx;
                next.y += dy;
                state.pointer_location = next;
                pointer.motion(
                    state,
                    Some((surface.clone(), (0.0, 0.0).into())),
                    &MotionEvent {
                        location: next,
                        serial,
                        time,
                    },
                );
                pointer.relative_motion(
                    state,
                    Some((surface.clone(), (0.0, 0.0).into())),
                    &RelativeMotionEvent {
                        delta: (dx, dy).into(),
                        delta_unaccel: (dx, dy).into(),
                        utime: u64::from(time) * 1000,
                    },
                );
            }
            pointer.frame(state);
        }
        InputEvent::PointerButton {
            button,
            state: press,
        } => {
            pointer.button(
                state,
                &ButtonEvent {
                    serial,
                    time,
                    button,
                    state: to_button_state(press),
                },
            );
            pointer.frame(state);
        }
        InputEvent::Key {
            keycode,
            state: press,
        } => {
            // The browser sends evdev codes; xkb keycodes are evdev + 8.
            // Past `KEY_MAX` is no key, and evdev + 8 could not be one either.
            if keycode > KEY_MAX {
                return;
            }
            let code: Keycode = (keycode + 8).into();
            // Only when it actually changes. xkb refcounts a modifier's press,
            // so a second `Down` for a key already held leaves the modifier set
            // after the matching `Up`, and with no pressed key left to show for
            // it, nothing can see it, let alone clear it. The result is a shift
            // or a control that is on for the rest of the compositor's life:
            // letters turn into chords the client answers with a shortcut, and
            // return stops running the command in a terminal.
            //
            // Duplicates are ordinary, not exotic: the browser auto-repeats a
            // held key, and it re-reports a modifier the page missed the release
            // of. Neither is wanted; repeat is the client's own job, from the
            // `wl_keyboard.repeat_info` it was given.
            if keyboard.pressed_keys().contains(&code) == (press == Press::Down) {
                return;
            }
            if press == Press::Down {
                state.traced_key.get_or_insert_with(std::time::Instant::now);
            }
            keyboard.input::<(), _>(state, code, to_key_state(press), serial, time, |_, _, _| {
                FilterResult::Forward
            });
        }
        InputEvent::PointerScroll { dx, dy, .. } => {
            // An axis event has no surface of its own: it goes wherever the
            // pointer's focus is. A wheel turned over a window the pointer has
            // not moved across since it was last raised, parked there, or over
            // a window that just appeared underneath it, would otherwise land
            // in whatever was focused before, so the focus is taken first.
            let (target, origin) = pointer_target(surface, state.pointer_location);
            if pointer.current_focus().as_ref() != Some(&target) {
                pointer.motion(
                    state,
                    Some((target, origin)),
                    &MotionEvent {
                        location: state.pointer_location,
                        serial,
                        time,
                    },
                );
            }
            // The browser sends pixels. Clients want both: the continuous value
            // for smooth scrolling, and v120 steps for the ones that only move
            // by whole notches: 120 being one notch, as the wheel protocol has
            // it. Sending neither is why nothing scrolled at all.
            let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
            for (axis, delta) in [(Axis::Horizontal, dx), (Axis::Vertical, dy)] {
                if delta == 0.0 {
                    continue;
                }
                frame = frame
                    .value(axis, delta)
                    .v120(axis, (delta / WHEEL_NOTCH * 120.0) as i32);
            }
            pointer.axis(state, frame);
            pointer.frame(state);
        }
    }
}

/// The surface of `root`'s tree under `location`, and where it sits, as the
/// pointer focus.
///
/// Everything a window streams is composited into one picture, so the browser
/// can only name the window; which of its surfaces the pointer is over is for
/// the compositor to work out. Chrome draws its profile and extensions menus
/// as subsurfaces of the browser window: given to the window, the pointer
/// never entered the menu, nothing in it lit up, and a click went to the page
/// underneath, which Chrome takes as a click outside and closes the menu.
fn pointer_target(
    root: &WlSurface,
    location: Point<f64, Logical>,
) -> (WlSurface, Point<f64, Logical>) {
    under_from_surface_tree(root, location, (0, 0), WindowSurfaceType::ALL).map_or_else(
        || (root.clone(), Point::from((0.0, 0.0))),
        |(surface, at)| (surface, at.to_f64()),
    )
}

/// Pixels of scroll one wheel notch stands for, which is what a browser reports
/// for one physical click of a mouse wheel.
const WHEEL_NOTCH: f64 = 120.0;

fn to_button_state(press: Press) -> ButtonState {
    match press {
        Press::Down => ButtonState::Pressed,
        Press::Up => ButtonState::Released,
    }
}

fn to_key_state(press: Press) -> KeyState {
    match press {
        Press::Down => KeyState::Pressed,
        Press::Up => KeyState::Released,
    }
}

/// How many frames may be in flight before the browser has to catch up. >1 so a
/// client is not stalled by a single round trip.
const INITIAL_FRAME_CREDIT: i32 = 2;

/// Fire callbacks this often even with the pipe full, so clients still make progress
/// when no browser is attached (otherwise nothing ever renders, nothing is ever
/// sent, and no ack can arrive, a deadlock).
const IDLE_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// How often a hidden surface (minimized, on another workspace, or left out of
/// a page that shows one window) is sent a frame: each page says which it
/// hides (`ClientMessage::SurfaceVisible`), a surface is hidden when every
/// page hides it, and then it idles at two a second, enough to stay current without costing the
/// encoder, the socket or the decoder what a visible window does.
const HIDDEN_FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// The frame interval the pipe is sized against, and the tick until the
/// browser measures its own (`ClientMessage::RefreshRate`): 60Hz.
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_micros(16_667);

/// The most frames allowed in flight, however long the round trip.
///
/// This is the latency bound expressed as a number: at 60Hz it
/// is a fifth of a second of queued frames, and a link slower than that should
/// drop frames rather than build a queue nobody wants to watch.
const MAX_FRAME_CREDIT: i32 = 12;

/// How long a sent frame may go unacknowledged before it stops counting as in
/// flight. Frames sent with no browser attached, or to one that has since gone,
/// are never acked; kept, they would hold the pipe shut and pair every later ack
/// with the wrong send, which read a loopback round trip as seconds.
const STALE_FRAME: std::time::Duration = std::time::Duration::from_secs(1);

/// Paces `wl_surface.frame` callbacks against the browser.
///
/// Wayland clients redraw only when the compositor fires their frame callback.
/// Firing on the compositor's own loop rate lets a client run ahead of a browser
/// that cannot keep up: it renders into frames the pacer then discards, and
/// latency grows without bound. So only so many frames may be in flight, and a
/// frame leaves flight when the browser says it presented.
///
/// Counted by frames sent rather than callbacks fired: a callback the client
/// answers with no frame (it had nothing to draw, or the encoder is holding the
/// picture) never gets an ack, and counting it leaked the pipe down to one frame
/// per round trip, 30 frames a second on loopback.
struct FrameClock {
    /// How many frames may be in flight at once. Adaptive: see [`FrameClock::on_ack`].
    ceiling: i32,
    last_tick: std::time::Instant,
    /// When each unacknowledged frame was sent, oldest first.
    ///
    /// Acks arrive in the order the frames were sent, so pairing them off gives
    /// an exact round trip rather than an estimate.
    sent: std::collections::VecDeque<std::time::Instant>,
    /// Smoothed round trip to the browser and back.
    round_trip: std::time::Duration,
    /// Nobody can see this surface: see [`HIDDEN_FRAME_INTERVAL`].
    hidden: bool,
    /// When the last frame went out, for pacing a hidden surface.
    last_send: Option<std::time::Instant>,
}

impl FrameClock {
    fn new() -> Self {
        Self {
            ceiling: INITIAL_FRAME_CREDIT,
            last_tick: std::time::Instant::now(),
            sent: std::collections::VecDeque::new(),
            round_trip: std::time::Duration::ZERO,
            hidden: false,
            last_send: None,
        }
    }

    /// A frame went out; remember when, so its ack can be timed.
    fn on_send(&mut self, now: std::time::Instant) {
        self.last_send = Some(now);
        // Bounded: a browser that stops acking must not grow this without end.
        if self.sent.len() >= MAX_FRAME_CREDIT as usize * 4 {
            self.sent.pop_front();
        }
        self.sent.push_back(now);
    }

    /// The browser presented a frame, so one more redraw is warranted.
    ///
    /// The ceiling on in-flight frames is the round trip divided by the frame
    /// interval: the number of frames that fit in the pipe before the first ack
    /// can possibly return. A fixed ceiling of two is right on loopback and
    /// crippling anywhere else: over a tunnel with an 80ms round trip it caps
    /// the desktop at 25 frames a second however fast the encoder runs, because
    /// the clock cannot advance until an ack completes the trip.
    fn on_ack(&mut self, now: std::time::Instant) {
        if let Some(sent) = self.sent.pop_front() {
            let sample = now.saturating_duration_since(sent);
            // Smoothed, so one slow frame does not move the ceiling far.
            self.round_trip = if self.round_trip.is_zero() {
                sample
            } else {
                (self.round_trip * 3 + sample) / 4
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let fits = (self.round_trip.as_micros() / FRAME_INTERVAL.as_micros()) as i32;
            self.ceiling = fits
                .saturating_add(INITIAL_FRAME_CREDIT)
                .clamp(INITIAL_FRAME_CREDIT, MAX_FRAME_CREDIT);
        }
    }

    /// Stop waiting on frames already sent: whoever they went to is starting
    /// over from a keyframe and will not ack them.
    fn restart(&mut self) {
        self.sent.clear();
    }

    /// Whether the browser has room for another frame of this surface.
    fn has_room(&mut self, now: std::time::Instant) -> bool {
        // Whatever the acks say, a surface nobody sees is paced by the clock.
        if self.hidden
            && self
                .last_send
                .is_some_and(|sent| now.saturating_duration_since(sent) < HIDDEN_FRAME_INTERVAL)
        {
            return false;
        }
        while self
            .sent
            .front()
            .is_some_and(|sent| now.saturating_duration_since(*sent) > STALE_FRAME)
        {
            self.sent.pop_front();
        }
        #[allow(clippy::cast_sign_loss)]
        let ceiling = self.ceiling as usize;
        self.sent.len() < ceiling
    }

    /// Whether to fire frame callbacks this iteration.
    fn should_tick(&mut self, now: std::time::Instant) -> bool {
        if self.has_room(now) {
            self.last_tick = now;
            return true;
        }
        // No browser, or one that has gone quiet: keep clients alive slowly.
        if now.duration_since(self.last_tick) >= IDLE_FRAME_INTERVAL {
            self.last_tick = now;
            return true;
        }
        false
    }
}

/// The bounding box of the pixels that actually differ, or `None` if none do.
///
/// Client-declared damage would be cheaper, but it cannot be relied on: a
/// client rendering through Mesa's EGL→`wl_shm` fallback declares the whole
/// surface every frame, which is exactly the case in front of us. Comparing
/// what we captured against what the browser already has costs one pass over
/// the buffer and is true for every client.
fn changed_region(old: &[u8], new: &[u8], size: Size) -> Option<Rect> {
    let stride = size.width as usize * 4;
    if old.len() != new.len() || stride == 0 {
        return None;
    }
    let differs = |y: usize| old[y * stride..(y + 1) * stride] != new[y * stride..(y + 1) * stride];

    let rows = size.height as usize;
    let top = (0..rows).find(|&y| differs(y))?;
    let bottom = (top..rows).rfind(|&y| differs(y))?;
    // Narrow horizontally too: a blinking cursor is one cell, not one line.
    let (mut left, mut right) = (stride, 0);
    for y in top..=bottom {
        let (a, b) = (&old[y * stride..(y + 1) * stride], &new[y * stride..]);
        if let Some(first) = a.iter().zip(b).position(|(x, y)| x != y) {
            left = left.min(first / 4 * 4);
        }
        if let Some(last) = a.iter().zip(b).rposition(|(x, y)| x != y) {
            right = right.max(last / 4 * 4 + 4);
        }
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    Some(Rect {
        x: (left / 4) as i32,
        y: top as i32,
        width: ((right - left) / 4) as u32,
        height: (bottom - top + 1) as u32,
    })
}

/// The size to ask clients to render at, from `WEBLAND_SIZE=WxH` (default 1280x800).
/// The keyboard layout to interpret keys with.
///
/// The browser reports `KeyboardEvent.code`, which is a physical key position
/// and says nothing about what is printed on it: the key labelled A on an AZERTY
/// keyboard reports `KeyQ`. Turning that into a letter is xkb's job, and it can
/// only do it with the right layout, with the default it silently assumes US
/// and every French keyboard types `q` for `a`.
///
/// Taken from the host, because the keyboard is a real one plugged into this
/// machine even though the display is a browser. `WEBLAND_LAYOUT` and
/// `WEBLAND_VARIANT` override it; empty means libxkbcommon's own default.
fn xkb_config() -> XkbConfig<'static> {
    fn leak(value: String) -> &'static str {
        // Leaked deliberately: one small string for the process's lifetime,
        // versus threading a lifetime through the seat for no benefit.
        Box::leak(value.into_boxed_str())
    }

    let (layout, variant) = default_layout();
    if !layout.is_empty() {
        tracing::info!(%layout, %variant, "keyboard layout");
    }
    XkbConfig {
        layout: leak(layout),
        variant: leak(variant),
        ..XkbConfig::default()
    }
}

/// The layout and variant to use when the browser has not chosen one.
///
/// Read once: it is asked for with every key of a viewer that never picked a
/// layout.
fn default_layout() -> (String, String) {
    static DEFAULT: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            let layout = std::env::var("WEBLAND_LAYOUT")
                .ok()
                .or_else(host_layout)
                .unwrap_or_default();
            let variant = std::env::var("WEBLAND_VARIANT").unwrap_or_default();
            (layout, variant)
        })
        .clone()
}

/// Put the seat on this viewer's keyboard layout before its key goes in.
///
/// There is one seat and so one keymap, switched when a key comes from a
/// viewer on another layout; clients get the new keymap with that key, as they
/// do when anyone switches layouts. A layout xkb refuses leaves the old one in
/// place and the viewer on the default, rather than being compiled again for
/// every key.
fn use_keymap(state: &mut Webland, keyboard: &KeyboardHandle<Webland>, viewer: Viewer) {
    let wanted = state
        .viewers
        .keymap(viewer)
        .cloned()
        .unwrap_or_else(default_layout);
    if state.keymap == wanted {
        return;
    }
    let config = XkbConfig {
        layout: &wanted.0,
        variant: &wanted.1,
        ..XkbConfig::default()
    };
    match keyboard.set_xkb_config(state, config) {
        Ok(()) => {
            tracing::info!(viewer, layout = %wanted.0, variant = %wanted.1, "keyboard layout");
            state.keymap = wanted;
        }
        Err(err) => {
            tracing::warn!(?err, viewer, layout = %wanted.0, variant = %wanted.1, "keyboard layout refused");
            state.viewers.set_keymap(viewer, default_layout());
        }
    }
}

/// The host's configured X11/xkb layout, as systemd records it.
fn host_layout() -> Option<String> {
    let conf = std::fs::read_to_string("/etc/vconsole.conf").ok()?;
    conf.lines()
        .filter_map(|line| line.strip_prefix("XKBLAYOUT="))
        .map(|value| value.trim().trim_matches('"').to_string())
        .find(|value| !value.is_empty())
}

/// The one output clients are told about: the browser's window.
///
/// A compositor with no `wl_output` is legal on the wire and useless in
/// practice. GTK draws anyway, but `WebKit` asks GDK which monitor its window is
/// on before it will composite, gets none, and never paints; a Tauri or GNOME
/// Web window that loads and runs its page into a blank rectangle. The mode is
/// whatever size the browser last reported, so a resize moves the monitor with
/// it.
fn browser_output(dh: &DisplayHandle, size: (i32, i32)) -> Output {
    let output = Output::new(
        String::from("webland"),
        PhysicalProperties {
            // Zero: there is no physical screen, and a made-up millimetre size
            // would only give clients a false DPI to scale by.
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::from("Webland"),
            model: String::from("Browser"),
        },
    );
    let _global = output.create_global::<Webland>(dh);
    set_output_mode(&output, size, 1.0, 60_000);
    output
}

/// Point the output at a new size, as a monitor changing mode. The size is
/// logical, as everything configured is; the mode is in device pixels.
fn set_output_mode(output: &Output, (width, height): (i32, i32), scale: f64, refresh: i32) {
    #[allow(clippy::cast_possible_truncation)]
    let (width, height) = (
        (f64::from(width) * scale).round() as i32,
        (f64::from(height) * scale).round() as i32,
    );
    // The refresh of the screens watching ([`apply_refresh`]), for a client
    // that paces its drawing to the output's mode. Chrome's current source does
    // when it has no presentation feedback (`GetOutputRefreshInterval` in its
    // `wayland_frame_manager.cc`); the feedback is what it goes by first
    // ([`presented`]).
    let mode = Mode {
        size: (width, height).into(),
        refresh,
    };
    output.change_current_state(
        Some(mode),
        Some(Transform::Normal),
        Some(Scale::Fractional(scale)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
}

fn configured_size() -> (i32, i32) {
    std::env::var("WEBLAND_SIZE")
        .ok()
        .and_then(|value| {
            let (w, h) = value.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
        .unwrap_or((1280, 800))
}

/// Bring up a GLES renderer on the render node, for clients that hand us GPU
/// buffers instead of shared memory.
///
/// Returns the renderer and the node's device id, or `None`, with a warning,
/// not an error, if there is no usable render node: `wl_shm` clients still work
/// without one, they are just the slow path. `--example gpu_probe` is the quick
/// way to find out why this failed.
fn open_gpu() -> Option<(GlesRenderer, u64)> {
    let path = render_node();
    let open = || -> Result<(GlesRenderer, u64), Box<dyn std::error::Error>> {
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)?;
        // Read before the file moves into gbm: dmabuf feedback names the device
        // by its dev_t, and that is how Mesa knows which node to open.
        let device = std::os::unix::fs::MetadataExt::rdev(&file.metadata()?);
        let gbm = GbmDevice::new(file)?;
        // SAFETY: the display owns the gbm device for the rest of the process,
        // and we hand its fd to nothing else.
        #[allow(unsafe_code)]
        let egl = unsafe { EGLDisplay::new(gbm) }?;
        let context = EGLContext::new(&egl)?;
        // SAFETY: called once, on the thread that owns the context, and this
        // renderer never leaves that thread.
        #[allow(unsafe_code)]
        let renderer = unsafe { GlesRenderer::new(context) }?;
        Ok((renderer, device))
    };
    match open() {
        Ok(gpu) => {
            tracing::info!(node = %path, "GPU up; offering linux-dmabuf-v1");
            Some(gpu)
        }
        Err(err) => {
            tracing::warn!(node = %path, %err, "no GPU; clients fall back to wl_shm");
            None
        }
    }
}

/// What a client's dmabuf looks like to the encoder: fds and their layout, and
/// nothing that requires reading a single pixel.
struct Planes {
    size: Size,
    fourcc: u32,
    modifier: u64,
    /// `(fd, offset, stride)`, one per plane.
    layout: Vec<(i32, u32, u32)>,
}

/// A window's current title, wherever it keeps one.
///
/// An X client sets `WM_NAME` on its X window rather than through `xdg_shell`,
/// so the two have to be asked separately for the same answer.
/// Which application a surface belongs to.
///
/// `app_id` for a Wayland client and `WM_CLASS` for an X11 one: both are meant
/// to name the `.desktop` file the window came from, which is what lets the
/// panel find its icon.
fn surface_app_id(state: &Webland, surface: &WlSurface) -> Option<String> {
    if let Some(window) = state.x11_for(surface) {
        let class = window.class();
        return (!class.is_empty()).then_some(class);
    }
    smithay::wayland::compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok()?.app_id.clone())
    })
}

/// Whether a window opens at its own size rather than maximized: a dialog,
/// which names the window it belongs to, or one that cannot be resized, its
/// smallest size being its largest.
fn floats(state: &Webland, surface: &WlSurface) -> bool {
    if let Some(window) = state.x11_for(surface) {
        return xwayland::floats(window);
    }
    smithay::wayland::compositor::with_states(surface, |states| {
        let dialog = states
            .data_map
            .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            .is_some_and(|data| data.lock().is_ok_and(|data| data.parent.is_some()));
        let mut cached = states.cached_state.get::<SurfaceCachedState>();
        let limits = cached.current();
        dialog || (limits.min_size.w > 0 && limits.min_size == limits.max_size)
    })
}

fn surface_title(state: &Webland, surface: &WlSurface) -> Option<String> {
    if let Some(window) = state.x11_for(surface) {
        let title = window.title();
        return (!title.is_empty()).then_some(title);
    }
    toplevel_title(surface)
}

/// A toplevel's current title, as the client last set it.
fn toplevel_title(surface: &WlSurface) -> Option<String> {
    smithay::wayland::compositor::with_states(surface, |states| {
        states
            .data_map
            .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok()?.title.clone())
    })
}

/// Describe a surface's committed dmabuf, if it committed one.
fn dmabuf_planes(surface: &WlSurface) -> Option<Planes> {
    // Only a client that draws its whole window into one buffer can hand that
    // buffer straight to the encoder. One with subsurfaces has to be composited
    // first, and `capture` does that, as it crops one that shows only part.
    if !get_children(surface).is_empty() || cropped(surface) {
        return None;
    }
    let buffer = with_renderer_surface_state(surface, |s| s.buffer().cloned())??;
    let dmabuf = get_dmabuf(&buffer).ok()?;
    let format = dmabuf.format();
    let planes = dmabuf
        .handles()
        .map(|fd| std::os::fd::AsRawFd::as_raw_fd(&fd))
        .zip(dmabuf.offsets())
        .zip(dmabuf.strides())
        .map(|((fd, offset), stride)| (fd, offset, stride))
        .collect();
    Some(Planes {
        size: Size {
            width: dmabuf.width(),
            height: dmabuf.height(),
        },
        fourcc: format.code as u32,
        modifier: u64::from(format.modifier),
        layout: planes,
    })
}

/// Copy a surface's committed contents, tightly packed, whichever kind of buffer
/// the client committed.
fn capture(
    renderer: Option<&mut GlesRenderer>,
    surface: &WlSurface,
    scale: f64,
) -> Option<(Size, Vec<u8>)> {
    // A client with subsurfaces has to be composited, which needs a renderer,
    // so under winit, which has none to spare here, such a window sends nothing.
    // So does one that shows only part of its buffer.
    if !get_children(surface).is_empty() || cropped(surface) {
        let renderer = renderer?;
        let captured = capture_tree(renderer, surface, scale);
        release_readback(renderer);
        return captured;
    }
    if let Some(captured) = capture_shm(surface) {
        return Some(captured);
    }
    let renderer = renderer?;
    let captured = capture_dmabuf(renderer, surface);
    release_readback(renderer);
    captured
}

/// Whether a client shows only part of its buffer (`wp_viewport.set_source`).
///
/// Chrome does, shrinking a window: it draws the smaller window into the
/// corner of a buffer of the old size and crops to it, until it gets round
/// to buffers of the new size. Copied whole, that buffer showed the window
/// shrunk into its corner with the stale rest around it, and the page then
/// scaled that down too: smaller than the page, and back to normal only some
/// time later.
fn cropped(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| {
        let (Some(view), Some(size)) = (state.view(), state.buffer_size()) else {
            return false;
        };
        view.src.loc.x.abs() > 0.5
            || view.src.loc.y.abs() > 0.5
            || (view.src.size.w - f64::from(size.w)).abs() > 0.5
            || (view.src.size.h - f64::from(size.h)).abs() > 0.5
    })
    .unwrap_or(false)
}

/// Free what a readback left behind: the pixel buffer and its mapping, the
/// framebuffer it read through, the textures, and imports of client buffers
/// that are gone.
///
/// `GlesRenderer` only queues these when they drop, and deletes the queue when
/// a frame finishes. A readback renders no frame, so without this every
/// captured dmabuf frame kept a whole window's worth of driver memory, and a
/// browser playing anything ran the server out of memory in minutes. The
/// pixels are already copied out by the time this runs.
fn release_readback(renderer: &mut GlesRenderer) {
    if let Err(err) = renderer.cleanup_texture_cache() {
        tracing::debug!(%err, "renderer cleanup failed");
    }
}

/// The window's own rectangle within its surface tree, which a decorated client
/// sets to exclude the shadow it draws around itself.
///
/// Falls back to the toplevel's whole buffer for a client that sets no geometry:
/// that brings the shadow along, which still beats a black window.
fn window_geometry(surface: &WlSurface) -> Option<Rectangle<i32, Logical>> {
    let geometry = smithay::wayland::compositor::with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
    });
    if let Some(geometry) = geometry {
        return Some(geometry);
    }
    let size = with_renderer_surface_state(surface, |s| s.buffer_size())??;
    Some(Rectangle::from_size((size.w, size.h).into()))
}

/// Where a surface hangs, if it is a popup rather than a window.
///
/// The offset is the popup's own geometry, which the positioner already
/// expressed relative to the parent's window geometry, the same rectangle the
/// browser clips the parent to, so the two agree about where the corner is.
fn popup_anchor(
    state: &Webland,
    known: &HashMap<ObjectId, Tracked>,
    surface: &WlSurface,
) -> Option<Anchor> {
    // In the browser's device pixels, which is what it places windows in.
    #[allow(clippy::cast_possible_truncation)]
    let device = |logical: i32| (f64::from(logical) * state.scale).round() as i32;
    // A subsurface that hangs out of its window hangs from the window's corner.
    if let Some(root) = overhang_root(surface) {
        let parent = known.get(&root.id())?.id;
        let window = window_geometry(&root)?;
        let at = subsurface_location(surface);
        return Some(Anchor {
            parent,
            x: device(at.x - window.loc.x),
            y: device(at.y - window.loc.y),
        });
    }
    let Some(popup) = state
        .popups
        .iter()
        .find(|popup| popup.wl_surface().id() == surface.id())
    else {
        return x11_menu_anchor(state, known, surface, device);
    };
    let parent = known.get(&popup.get_parent_surface()?.id())?.id;
    let geometry = popup.with_pending_state(|state| state.geometry);
    Some(Anchor {
        parent,
        x: device(geometry.loc.x),
        y: device(geometry.loc.y),
    })
}

/// The window a dialog belongs to, if the browser knows it.
fn transient_parent(
    state: &Webland,
    known: &HashMap<ObjectId, Tracked>,
    surface: &WlSurface,
) -> Option<SurfaceId> {
    let parent = if let Some(window) = state.x11_for(surface) {
        let parent = window.is_transient_for()?;
        state
            .x11
            .iter()
            .find(|w| w.window_id() == parent)?
            .wl_surface()?
    } else {
        smithay::wayland::compositor::with_states(surface, |states| {
            states
                .data_map
                .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()?
                .lock()
                .ok()?
                .parent
                .clone()
        })?
    };
    known.get(&parent.id()).map(|tracked| tracked.id)
}

/// Tell the clients drawing a surface tree that what they committed has gone
/// out, at the pace of the screens watching.
///
/// Chrome takes the refresh it draws at from this: with no presentation
/// feedback, the one it makes up for itself carries no interval and it
/// stays at 60 Hz (`SetFakeFeedback` in its `wayland_frame_manager.cc`), so
/// a 120 Hz screen got 60 frames a second however the output was described.
/// "Gone out" is as near to "shown" as the compositor can see: the browser
/// shows it a decode later.
fn presented(state: &mut Webland, surface: &WlSurface) {
    let mut feedback = Vec::new();
    with_surface_tree_downward(
        surface,
        (),
        |_, _, ()| TraversalAction::DoChildren(()),
        |_, states, ()| {
            feedback.append(
                &mut states
                    .cached_state
                    .get::<PresentationFeedbackCachedState>()
                    .current()
                    .callbacks,
            );
        },
        |_, _, ()| true,
    );
    if feedback.is_empty() {
        return;
    }
    state.presented += 1;
    let time = std::time::Duration::from(state.clock.now());
    for callback in feedback {
        callback.presented(
            &state.output,
            time,
            Refresh::fixed(state.frame_interval),
            state.presented,
            wp_presentation_feedback::Kind::empty(),
        );
    }
}

/// Whether window `id` is a dialog of `of`, or a dialog of one of its dialogs:
/// what a page showing `of` alone shows with it.
fn dialog_of(
    state: &Webland,
    known: &HashMap<ObjectId, Tracked>,
    id: SurfaceId,
    of: SurfaceId,
) -> bool {
    let surface_for = |id| {
        toplevel_for(state, known, id)
            .map(|toplevel| toplevel.wl_surface().clone())
            .or_else(|| x11_for_id(state, known, id)?.wl_surface())
    };
    let mut at = id;
    // A cycle is the client's mistake, and must not hang the compositor.
    for _ in 0..8 {
        let Some(parent) =
            surface_for(at).and_then(|surface| transient_parent(state, known, &surface))
        else {
            return false;
        };
        if parent == of {
            return true;
        }
        at = parent;
    }
    false
}

/// Where an X menu hangs: an override-redirect window, which X places on the
/// screen itself. Every X window sits at the origin (see `x11_rect`), so its
/// position on the screen is its offset into the window it opened from: the
/// one it is transient for, or else the focused X window, or else any.
fn x11_menu_anchor(
    state: &Webland,
    known: &HashMap<ObjectId, Tracked>,
    surface: &WlSurface,
    device: impl Fn(i32) -> i32,
) -> Option<Anchor> {
    let menu = state
        .x11_for(surface)
        .filter(|window| window.is_override_redirect())?;
    let tracked = |window: &X11Surface| known.get(&window.wl_surface()?.id()).map(|t| t.id);
    let windows = || {
        state
            .x11
            .iter()
            .filter(|window| !window.is_override_redirect())
            .filter_map(|window| Some((window, tracked(window)?)))
    };
    let parent = windows()
        .find(|(window, _)| Some(window.window_id()) == menu.is_transient_for())
        .or_else(|| windows().find(|&(_, id)| Some(id) == state.focus))
        .or_else(|| windows().next())?
        .1;
    let at = menu.geometry().loc;
    Some(Anchor {
        parent,
        x: device(at.x),
        y: device(at.y),
    })
}

/// The rectangle a popup is kept inside, in the coordinates its positioner
/// works in: its window's, as seen from the popup's parent, which for a
/// submenu is the menu it came from, somewhere inside the window. With it, the
/// window's size, which is what decides when to place the popup again.
fn popup_bounds(
    state: &Webland,
    popup: &PopupSurface,
) -> Option<(Rectangle<i32, Logical>, smithay::utils::Size<i32, Logical>)> {
    let root = find_popup_root_surface(&PopupKind::Xdg(popup.clone())).ok()?;
    let window = window_geometry(&root)?;
    let parents = ancestry(popup.get_parent_surface(), |surface| {
        state
            .popups
            .iter()
            .find(|p| p.wl_surface() == surface)
            .and_then(PopupSurface::get_parent_surface)
    });
    let offset = parents
        .iter()
        .filter_map(|surface| state.popups.iter().find(|p| p.wl_surface() == surface))
        .fold(Point::<i32, Logical>::from((0, 0)), |at, parent| {
            at + parent.with_pending_state(|s| s.geometry.loc)
        });
    Some((
        Rectangle::new(Point::from((-offset.x, -offset.y)), window.size),
        window.size,
    ))
}

/// Whether a popup belongs to a maximized window, which fills the desktop, so
/// that keeping the popup inside the window keeps it on the screen.
fn on_maximized_window(state: &Webland, popup: &PopupSurface) -> bool {
    let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
        return false;
    };
    state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .find(|toplevel| toplevel.wl_surface() == &root)
        .is_some_and(|toplevel| {
            toplevel.with_pending_state(|s| s.states.contains(xdg_toplevel::State::Maximized))
        })
}

/// Place open popups again when their window changes size.
///
/// A popup is placed once, against its window as it was when it opened, and
/// nothing here keeps it on screen: Chrome's main menu, opened at the right
/// edge of a maximized window, stayed where it was when the window got
/// narrower, hanging off the window entirely. The client does not move a menu
/// it has open, so the compositor has to, as any compositor does: by the
/// positioner's own rules, flipping, sliding or shrinking it to fit inside
/// the window. A client with a reactive positioner is told the new placement;
/// for the rest it is only where the browser shows the menu, and a menu that
/// would have to shrink is closed instead.
///
/// Only once the window changed: when it opens, a menu is kept inside its
/// window only if that window fills the desktop (see `new_popup`).
fn reconstrain_popups(state: &mut Webland) {
    state
        .popup_windows
        .retain(|id, _| state.popups.iter().any(|p| p.wl_surface().id() == *id));
    let mut moved = Vec::new();
    for popup in &state.popups {
        let Some((target, window)) = popup_bounds(state, popup) else {
            continue;
        };
        moved.push((popup.clone(), target, window));
    }
    let mut closed = Vec::new();
    for (popup, target, window) in moved {
        let placed = state.popup_windows.insert(popup.wl_surface().id(), window);
        if placed.is_none_or(|size| size == window) {
            continue;
        }
        let (current, fitted, reactive) = popup.with_pending_state(|s| {
            (
                s.geometry,
                s.positioner.get_unconstrained_geometry(target),
                s.positioner.reactive,
            )
        });
        match refit(current, fitted, reactive) {
            Refit::Configure(geometry) => {
                popup.with_pending_state(|s| s.geometry = geometry);
                let _ = popup.send_configure();
            }
            Refit::Move(geometry) => popup.with_pending_state(|s| s.geometry = geometry),
            Refit::Close => {
                tracing::info!("closing a menu its window shrank under");
                closed.push(popup.wl_surface().id());
            }
        }
    }
    if !closed.is_empty() {
        state.popups.retain(|popup| {
            if closed.contains(&popup.wl_surface().id()) {
                popup.send_popup_done();
                return false;
            }
            true
        });
    }
}

/// What becomes of an open popup whose window changed size.
#[derive(Debug, PartialEq)]
enum Refit {
    /// Told to a client with a reactive positioner, which draws it there.
    Configure(Rectangle<i32, Logical>),
    /// Moved where the browser shows it; the client, not told, keeps drawing
    /// it at the size it was given.
    Move(Rectangle<i32, Logical>),
    /// Closed: it would have to be smaller, which only the client can draw,
    /// and a client that did not ask to be told cannot be. Desktops close
    /// menus when the window beneath them is resized too; opened again, it is
    /// placed to fit. Chrome's main menu, which is not reactive, otherwise ran
    /// off the bottom of a window that got shorter.
    Close,
}

/// See [`Refit`]: `current` is where the popup is, `fitted` where its
/// positioner's rules put it inside the window as it is now.
fn refit(
    current: Rectangle<i32, Logical>,
    fitted: Rectangle<i32, Logical>,
    reactive: bool,
) -> Refit {
    if reactive {
        return Refit::Configure(fitted);
    }
    if fitted.size.w < current.size.w || fitted.size.h < current.size.h {
        return Refit::Close;
    }
    Refit::Move(Rectangle::new(fitted.loc, current.size))
}

/// Close every popup that the newly focused surface does not belong to.
///
/// This is what a pointer grab would do in a compositor that took one: a menu
/// stays up until something outside it is clicked, and then it goes. The chain
/// matters (clicking a submenu must not close the menu it opened from) so
/// what survives is the focused surface and its ancestors.
fn dismiss_popups(state: &mut Webland, focused: Option<ObjectId>) {
    let keep = ancestry(focused, |id| {
        state
            .popups
            .iter()
            .find(|popup| popup.wl_surface().id() == *id)
            .and_then(PopupSurface::get_parent_surface)
            .map(|parent| parent.id())
    });
    state.popups.retain(|popup| {
        if keep.contains(&popup.wl_surface().id()) {
            return true;
        }
        popup.send_popup_done();
        false
    });
}

/// A surface and everything it hangs from, nearest first.
///
/// The chain is the client's to describe, so it is not to be trusted with a
/// loop: a popup that claims to be its own ancestor would spin here forever,
/// taking the compositor with it.
fn ancestry<T: Clone + PartialEq>(start: Option<T>, parent_of: impl Fn(&T) -> Option<T>) -> Vec<T> {
    let mut chain: Vec<T> = Vec::new();
    let mut current = start;
    while let Some(id) = current {
        if chain.contains(&id) {
            break;
        }
        current = parent_of(&id);
        chain.push(id);
    }
    chain
}

/// Where the streamed image's top-left sits in the surface's own coordinates.
///
/// The two capture paths disagree, and everything that maps between browser
/// pixels and client pixels has to know which one ran: a surface with
/// subsurfaces is composited by [`capture_tree`], which crops to the window
/// rectangle, while one that draws into a single buffer is sent whole, shadow
/// margin and all. Same rule as [`capture`] picks by, in one place so a pointer
/// cannot land somewhere the picture never showed.
fn image_origin(surface: &WlSurface) -> (i32, i32) {
    if get_children(surface).is_empty() {
        return (0, 0);
    }
    window_geometry(surface).map_or((0, 0), |geometry| (geometry.loc.x, geometry.loc.y))
}

/// The window itself within the streamed image: what the browser should show,
/// and nothing the client drew around it.
///
/// A client's shadow margin is transparent to the client and black once
/// encoded, so a browser that drew the whole image would frame every window in
/// black. Clamped to the image, because a client is free to declare a geometry
/// larger than what it committed.
fn content_rect(surface: &WlSurface, image: Size, scale: f64) -> Rect {
    let Some(geometry) = window_geometry(surface) else {
        return Rect {
            x: 0,
            y: 0,
            width: image.width,
            height: image.height,
        };
    };
    let origin = image_origin(surface);
    #[allow(clippy::cast_possible_truncation)]
    let pixels = |logical: i32| (f64::from(logical) * scale).round() as i32;
    clip(
        (
            pixels(geometry.loc.x - origin.0),
            pixels(geometry.loc.y - origin.1),
        ),
        (pixels(geometry.size.w), pixels(geometry.size.h)),
        image,
    )
}

/// Image pixels per logical pixel: whatever the client drew at, for a surface
/// sent as its own buffer, and the output's scale for one composited here.
fn image_scale(surface: &WlSurface, scale: f64) -> f64 {
    if !get_children(surface).is_empty() || cropped(surface) {
        return scale;
    }
    with_renderer_surface_state(surface, |state| {
        let buffer = state.buffer_size()?;
        let shown = state.surface_size()?;
        (shown.w > 0).then(|| f64::from(buffer.w * state.buffer_scale()) / f64::from(shown.w))
    })
    .flatten()
    .unwrap_or(1.0)
}

/// The window rectangle as the browser can actually use it: inside the image,
/// never empty, never negative.
fn clip(offset: (i32, i32), size: (i32, i32), image: Size) -> Rect {
    #[allow(clippy::cast_sign_loss)]
    let (x, y) = (
        offset.0.max(0).unsigned_abs().min(image.width),
        offset.1.max(0).unsigned_abs().min(image.height),
    );
    #[allow(clippy::cast_sign_loss)]
    let (width, height) = (size.0.max(0).unsigned_abs(), size.1.max(0).unsigned_abs());
    Rect {
        x: i32::try_from(x).unwrap_or(0),
        y: i32::try_from(y).unwrap_or(0),
        width: width.min(image.width - x).max(1),
        height: height.min(image.height - y).max(1),
    }
}

/// Composite a surface and its subsurfaces into one image.
///
/// A client with client-side decorations (every GTK app, Firefox among them)
/// commits only the shadow frame to its toplevel and puts the window's actual
/// contents in a subsurface. Reading the toplevel's own buffer therefore gives
/// a black window, so render the whole tree and read that back instead.
///
/// Limitation: a texture allocated per frame, then read back to the CPU, which
/// costs such a client the zero-copy path, landing it on the CPU encoder like an
/// shm client. Rendering into one gbm-allocated dmabuf held across frames and
/// handing the encoder its fds is the upgrade.
///
/// Rendered at `scale`, the output's, so the image is in the browser's device
/// pixels whatever each surface in the tree drew at.
fn capture_tree(
    renderer: &mut GlesRenderer,
    surface: &WlSurface,
    scale: f64,
) -> Option<(Size, Vec<u8>)> {
    let geometry = window_geometry(surface)?;
    #[allow(clippy::cast_possible_truncation)]
    let device = |logical: i32| (f64::from(logical) * scale).round() as i32;
    let (width, height) = (device(geometry.size.w), device(geometry.size.h));
    if width <= 0 || height <= 0 {
        return None;
    }

    let elements = tree_elements(
        renderer,
        surface,
        (device(-geometry.loc.x), device(-geometry.loc.y)),
        scale,
        &overhanging(surface),
    );

    let mut texture: GlesTexture = renderer
        .create_buffer(Fourcc::Argb8888, (width, height).into())
        .ok()?;
    // Scoped so the framebuffer releases the texture before it is read back.
    {
        let damage = [Rectangle::from_size((width, height).into())];
        let mut framebuffer = renderer.bind(&mut texture).ok()?;
        let mut frame = renderer
            .render(&mut framebuffer, (width, height).into(), Transform::Normal)
            .ok()?;
        frame
            .clear(Color32F::new(0.0, 0.0, 0.0, 0.0), &damage)
            .ok()?;
        draw_render_elements(&mut frame, scale, &elements, &damage).ok()?;
        // Waited on, not dropped: the readback below must see finished pixels.
        frame.finish().ok()?.wait().ok()?;
    }
    let mapping = renderer
        .copy_texture(
            &texture,
            Rectangle::from_size((width, height).into()),
            Fourcc::Argb8888,
        )
        .ok()?;
    let size = Size {
        width: width as u32,
        height: height as u32,
    };
    Some((size, renderer.map_texture(&mapping).ok()?.to_vec()))
}

/// The render elements of a surface tree, as `render_elements_from_surface_tree`
/// makes them, leaving out the subsurfaces in `apart` and everything on them.
fn tree_elements(
    renderer: &mut GlesRenderer,
    root: &WlSurface,
    location: (i32, i32),
    scale: f64,
    apart: &[WlSurface],
) -> Vec<WaylandSurfaceRenderElement<GlesRenderer>> {
    if apart.is_empty() {
        return render_elements_from_surface_tree(
            renderer,
            root,
            location,
            scale,
            1.0,
            Kind::Unspecified,
        );
    }
    let scale = smithay::utils::Scale::from(scale);
    // A surface's own offset, read here rather than through
    // `with_renderer_surface_state`, which would take the lock the traversal
    // already holds.
    let offset = |states: &smithay::wayland::compositor::SurfaceData| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|data| data.lock().ok()?.view())
            .map(|view| view.offset.to_f64().to_physical(scale))
    };
    let mut elements = Vec::new();
    with_surface_tree_downward(
        root,
        Point::<i32, Physical>::from(location).to_f64(),
        |surface, states, location| match offset(states) {
            Some(offset) if !apart.contains(surface) => {
                TraversalAction::DoChildren(*location + offset)
            }
            _ => TraversalAction::SkipChildren,
        },
        |surface, states, location| {
            if apart.contains(surface) {
                return;
            }
            let Some(offset) = offset(states) else {
                return;
            };
            match WaylandSurfaceRenderElement::from_surface(
                renderer,
                surface,
                states,
                *location + offset,
                1.0,
                Kind::Unspecified,
            ) {
                Ok(Some(element)) => elements.push(element),
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "could not import a surface"),
            }
        },
        |_, _, _| true,
    );
    elements
}

/// Every commit counter in a surface tree.
///
/// A desynchronised subsurface, which is how a decorated client draws its next
/// frame, commits without touching the toplevel, so watching the toplevel's own
/// counter would freeze the window on whatever it showed first.
fn tree_commits(root: &WlSurface) -> Vec<CommitCounter> {
    // Streamed on their own, so their frames are not the window's.
    let apart = overhanging(root);
    let mut commits = Vec::new();
    with_surface_tree_downward(
        root,
        (),
        |surface, _, &()| {
            if apart.contains(surface) {
                TraversalAction::SkipChildren
            } else {
                TraversalAction::DoChildren(())
            }
        },
        |surface, states, &()| {
            if apart.contains(surface) {
                return;
            }
            // Read the state here rather than through `with_renderer_surface_state`:
            // that re-enters the lock this traversal already holds, and deadlocks.
            if let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>()
                && let Ok(state) = data.lock()
            {
                commits.push(state.current_commit());
            }
        },
        |_, _, &()| true,
    );
    commits
}

/// Copy a surface's committed dmabuf contents by way of the GPU.
///
/// Limitation: this reads the buffer back to the CPU, which is what VA-API's
/// zero-copy path avoids. It is how a dmabuf client is seen where that path is
/// not there: the pixels go to NVENC where there is one, and are deflated
/// where there is no encoder at all.
fn capture_dmabuf(renderer: &mut GlesRenderer, surface: &WlSurface) -> Option<(Size, Vec<u8>)> {
    let buffer = with_renderer_surface_state(surface, |s| s.buffer().cloned())??;
    let dmabuf = get_dmabuf(&buffer).ok()?;
    let size = Size {
        width: dmabuf.width(),
        height: dmabuf.height(),
    };
    #[allow(clippy::cast_possible_wrap)]
    let region = Rectangle::from_size((size.width as i32, size.height as i32).into());
    let texture = renderer.import_dmabuf(dmabuf, None).ok()?;
    let mapping = renderer
        .copy_texture(&texture, region, Fourcc::Argb8888)
        .ok()?;
    Some((size, renderer.map_texture(&mapping).ok()?.to_vec()))
}

/// Copy a surface's committed `wl_shm` contents, tightly packed.
///
/// Returns `None` if the surface has no buffer, or a buffer that is not shm:
/// `capture_dmabuf` handles the latter.
fn capture_shm(surface: &WlSurface) -> Option<(Size, Vec<u8>)> {
    with_renderer_surface_state(surface, |renderer_state| {
        let buffer = renderer_state.buffer()?;
        with_buffer_contents(buffer, |ptr, len, data| {
            #[allow(clippy::cast_sign_loss)]
            let size = Size {
                width: data.width.max(0) as u32,
                height: data.height.max(0) as u32,
            };
            let whole = Rect {
                x: 0,
                y: 0,
                width: size.width,
                height: size.height,
            };
            // SAFETY: smithay guarantees `ptr` addresses `len` initialized bytes
            // of the shm pool mapping for the duration of this callback.
            #[allow(unsafe_code)]
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
            (size, crop(bytes, data.offset, data.stride, whole))
        })
        .ok()
    })
    .flatten()
}

/// Pack `region` out of a strided BGRA buffer into tightly-packed rows.
///
/// Returns empty if the buffer is shorter than the region implies, rather than
/// reading past it; the pool is client-controlled memory.
#[allow(clippy::cast_sign_loss)]
fn crop(bytes: &[u8], offset: i32, stride: i32, region: Rect) -> Vec<u8> {
    let (offset, stride) = (offset.max(0) as usize, stride.max(0) as usize);
    let row_bytes = region.width as usize * 4;
    let mut pixels = Vec::with_capacity(row_bytes * region.height as usize);
    for row in 0..region.height as usize {
        let start = offset + (region.y as usize + row) * stride + region.x as usize * 4;
        let Some(source) = bytes.get(start..start + row_bytes) else {
            return Vec::new();
        };
        pixels.extend_from_slice(source);
    }
    pixels
}

/// Fire the frame callbacks on a surface tree so clients render their next frame.
fn send_frames_surface_tree(surface: &wl_surface::WlSurface, time: u32) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |_surf, states, &()| {
            for callback in states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .frame_callbacks
                .drain(..)
            {
                callback.done(time);
            }
        },
        |_, _, &()| true,
    );
}

/// Drain browser messages: inject input into the seat, and credit the frame
/// clock for every frame the browser reports presented.
/// What `drain_client` needs that does not change from one pass to the next.
struct Session<'a> {
    keyboard: &'a KeyboardHandle<Webland>,
    pointer: &'a PointerHandle<Webland>,
    start_time: std::time::Instant,
    applications: &'a apps::Applications,
    env: &'a spawn::Env,
}

fn drain_client(
    state: &mut Webland,
    poll_client: &mut Option<Box<dyn FnMut() -> Option<FromViewer>>>,
    known: &mut HashMap<ObjectId, Tracked>,
    session: &Session<'_>,
) {
    let Session {
        keyboard,
        pointer,
        start_time,
        applications,
        env,
    } = session;
    let start_time = *start_time;
    let Some(poll) = poll_client.as_mut() else {
        return;
    };
    let mut events = std::mem::take(&mut state.held_input);
    let mut focus_changed = false;
    let mut sizes = Sizes::default();
    let mut closing = Vec::new();
    let mut launching = Vec::new();
    let mut running = Vec::new();
    let mut opening = Vec::new();
    // A bounded share of each pass: a page sending as fast as it can must not
    // hold the loop and starve the clients and everyone else's frames.
    for _ in 0..MAX_DRAINED {
        let Some(incoming) = poll() else {
            break;
        };
        let (viewer, message) = match incoming {
            FromViewer::Message(viewer, message) => (viewer, message),
            FromViewer::Joined {
                viewer,
                name,
                window,
                agent,
            } => {
                tracing::info!(viewer, %name, ?window, agent, "viewer joined");
                state.viewers.joined(viewer, name, window, agent);
                continue;
            }
            FromViewer::Close(id) => {
                closing.push(id);
                continue;
            }
            FromViewer::Open(url) => {
                opening.push(url);
                continue;
            }
            FromViewer::Left(viewer) => {
                state.keys.left(viewer);
                for message in state.viewers.left(viewer) {
                    size_request(&mut sizes, message);
                }
                continue;
            }
        };
        // Only one viewer sizes the desktop; what the rest ask for is kept
        // for when one of them takes over. See [`viewers`].
        if !state.viewers.sizes(viewer, &message) {
            continue;
        }
        match message {
            ClientMessage::Input(event) => events.push((viewer, event)),
            ClientMessage::FramePresented { id } => {
                if let Some(tracked) = known.values_mut().find(|tracked| tracked.id == id) {
                    tracked.clock.on_ack(std::time::Instant::now());
                }
            }
            ClientMessage::SurfaceVisible { id, visible } => {
                state.viewers.visible(viewer, id, visible);
            }
            ClientMessage::RequestKeyframe => {
                state.keyframe = true;
                // Asked for by a page that has just connected, more often than
                // not, and the frames sent to the one before it will never be
                // acked. Left to go stale they shut the pipe for most of a
                // second after every reconnect.
                for tracked in known.values_mut() {
                    tracked.clock.restart();
                }
                // "Send me everything" includes what the launcher can start: a
                // browser that just connected has no list yet.
                state.announce_applications = true;
                // And what the pointer looks like: the browser's own default is
                // an arrow, whatever the client last asked for.
                state.announce_cursor = true;
                state.announce_cursors = true;
            }
            // Handled here, in the drain, rather than with the input below:
            // the paste keystroke is in this same batch and is injected after
            // it, so the client asks for the selection only once the selection
            // is the one the user meant.
            ClientMessage::Clipboard { data } => state.set_browser_clipboard(data),
            ClientMessage::Focus { id } => {
                // Clicking a menu raises it in the browser and leaves the seat
                // where it was: see [`is_menu`]. A viewer showing one window
                // moves the seat to that window and nowhere else: its page
                // raises every window it hears of, and shows only the one.
                let own = state
                    .viewers
                    .solo(viewer)
                    .is_none_or(|solo| solo == id || dialog_of(state, known, id, solo));
                if own && !object_for(known, id).is_some_and(|object| is_menu(state, &object)) {
                    state.viewers.focused(viewer, id);
                    // Someone else typing keeps the keyboard; this viewer's
                    // keys go to its window when its turn comes.
                    if !state.keys.held_by_other(viewer, std::time::Instant::now()) {
                        state.focus = Some(id);
                        focus_changed = true;
                    }
                }
            }
            ClientMessage::Resize { .. }
            | ClientMessage::SetMaximized { .. }
            | ClientMessage::SetSize { .. } => size_request(&mut sizes, message),
            ClientMessage::Screenshot {
                width,
                height,
                pixels,
            } => {
                // No more than the picture it says it is, and no picture
                // bigger than an 8K screen.
                let size = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|pixels| pixels.checked_mul(4))
                    .filter(|&size| size <= MAX_SCREENSHOT);
                match size.map(|size| webland_protocol::inflate_limited(&pixels, size)) {
                    Some(Ok(rgba)) => state.screencopy.fulfill(width, height, &rgba),
                    Some(Err(err)) => tracing::warn!(%err, "unreadable screenshot"),
                    None => tracing::warn!(width, height, "screenshot too big"),
                }
            }
            // One showing a single window closes that one or nothing.
            ClientMessage::CloseSurface { id } => {
                if state.viewers.solo(viewer).is_none_or(|solo| solo == id) {
                    closing.push(id);
                }
            }
            ClientMessage::Launch { id } => launching.push(id),
            ClientMessage::Run { command } => running.push(command),
            // Kept for this viewer and put on the seat with its keys (see
            // [`use_keymap`]): two people on different keyboards each type in
            // their own layout, not in whichever one was picked last.
            ClientMessage::SetKeymap { layout, variant } => {
                if !xkb_name(&layout) || !xkb_name(&variant) {
                    tracing::warn!(viewer, "a keyboard layout that is not one ignored");
                    continue;
                }
                let keymap = if layout.is_empty() {
                    default_layout()
                } else {
                    (layout, variant)
                };
                tracing::info!(viewer, layout = %keymap.0, variant = %keymap.1, "viewer keyboard layout");
                state.viewers.set_keymap(viewer, keymap);
            }
            // The tray lives on the session bus and is the server's business;
            // these are answered before they ever reach the compositor.
            ClientMessage::TrayActivate { .. }
            | ClientMessage::TrayMenuOpen { .. }
            | ClientMessage::TrayMenuClick { .. }
            | ClientMessage::NotificationClose { .. }
            // Kept per viewer and applied once the batch is in: see [`apply_refresh`].
            | ClientMessage::RefreshRate { .. } => {}
        }
    }
    if focus_changed {
        let focused = state.focus.and_then(|id| object_for(known, id));
        dismiss_popups(state, focused.clone());
        state.activate_x11(focused.as_ref());
    }

    for id in launching {
        applications.launch(id, env);
    }
    for command in running {
        apps::run(&command, env);
    }
    for url in opening {
        open_browser_window(url.as_deref(), env);
    }

    for id in closing {
        if let Some(toplevel) = toplevel_for(state, known, id) {
            toplevel.send_close();
        } else if let Some(window) = x11_for_id(state, known, id)
            && let Err(err) = window.close()
        {
            tracing::warn!(%err, "could not ask an X11 window to close");
        }
    }

    apply_sizes(state, known, sizes);
    apply_refresh(state);
    for tracked in known.values_mut() {
        tracked.clock.hidden = state.viewers.hidden(tracked.id);
    }

    // Input goes to the surface the browser raised; before it has raised
    // anything, to whichever surface exists.
    //
    // Over everything that is streamed, not over the toplevels: a popup and an
    // X window are both surfaces the browser shows and the user clicks, and
    // looking only where `xdg_shell` keeps its windows meant an X client was
    // sent every frame and handed no click or keystroke back, Steam, and
    // everything else that never grew a Wayland backend, drawn but dead.
    let focused = state.focus.and_then(|id| object_for(known, id));
    let surfaces = streamed_surfaces(state);
    let mut target = surfaces
        .iter()
        .find(|surface| Some(surface.id()) == focused)
        .or_else(|| surfaces.iter().find(|s| !is_menu(state, &s.id())))
        .cloned();
    if state.focus.is_none()
        && let Some(surface) = &target
        && let Some(tracked) = known.get(&surface.id())
    {
        state.focus = Some(tracked.id);
        state.activate_x11(Some(&surface.id()));
    }
    // Keys that waited for someone else to stop typing, ahead of anything
    // new: they were typed first. Marked as let through already.
    let mut events: Vec<(Viewer, InputEvent, bool)> = events
        .into_iter()
        .map(|(viewer, event)| (viewer, event, false))
        .collect();
    if let Some((viewer, keys)) = state.keys.due(std::time::Instant::now()) {
        events.splice(0..0, keys.into_iter().map(|key| (viewer, key, true)));
    }
    // And before those, the keys of whoever had the keyboard last.
    events.splice(0..0, released_keys(state));
    if events.is_empty() {
        return;
    }
    let now = start_time.elapsed().as_millis() as u32;
    // The keyboard follows the focus, and only when it actually changes:
    // re-focusing what is already focused makes smithay resend `enter` and
    // `modifiers` for nothing.
    if let Some(surface) = &target {
        let focus = state.keyboard_focus(surface);
        if keyboard.current_focus().as_ref() != Some(&focus) {
            keyboard.set_focus(state, Some(focus), SERIAL_COUNTER.next_serial());
        }
    }
    let mut taken_over = None;
    let mut events: std::collections::VecDeque<_> = events.into();
    while let Some((viewer, event, admitted)) = events.pop_front() {
        // X hands a click to whichever X window is on top at that point, and it
        // reads input it already has before the restack the raise asked for:
        // the click that came with a pointer onto another X window went to the
        // one that had been on top. So input waits for X to confirm.
        if state
            .x11_restack
            .as_ref()
            .is_some_and(|(_, until)| std::time::Instant::now() < *until)
        {
            state.held_input.push((viewer, event));
            state
                .held_input
                .extend(events.drain(..).map(|(viewer, event, _)| (viewer, event)));
            break;
        }
        // One person types at a time, in turns: see [`keys`].
        if matches!(event, InputEvent::Key { .. })
            && !admitted
            && !state.keys.key(
                viewer,
                state.viewers.agent(viewer),
                &event,
                std::time::Instant::now(),
            )
        {
            continue;
        }
        // The keyboard moved on from someone with keys down: those go up first.
        let released = released_keys(state);
        if !released.is_empty() {
            events.push_front((viewer, event, true));
            for release in released.into_iter().rev() {
                events.push_front(release);
            }
            continue;
        }
        // A press or a key is someone working, not watching: the desktop may
        // be sized to their screen from here on (see [`viewers`]), once this
        // input is delivered against the layout they were looking at.
        if matches!(
            event,
            InputEvent::PointerButton {
                state: Press::Down,
                ..
            } | InputEvent::Key {
                state: Press::Down,
                ..
            }
        ) {
            let replay = state.viewers.pressed(viewer, std::time::Instant::now());
            if !replay.is_empty() {
                taken_over = Some(replay);
            }
        }
        // Keys go where this viewer last clicked, which is the window its own
        // page shows as focused, not wherever another viewer clicked since.
        if matches!(event, InputEvent::Key { .. })
            && let Some(id) = state.viewers.focus(viewer)
            && state.focus != Some(id)
            && let Some(surface) = object_for(known, id)
                .and_then(|object| surfaces.iter().find(|s| s.id() == object))
                .cloned()
        {
            // Not closing the other window's menus: the keyboard moving on
            // between two people's turns is not a click elsewhere.
            state.focus = Some(id);
            state.activate_x11(Some(&surface.id()));
            let focus = state.keyboard_focus(&surface);
            if keyboard.current_focus().as_ref() != Some(&focus) {
                keyboard.set_focus(state, Some(focus), SERIAL_COUNTER.next_serial());
            }
            target = Some(surface);
        }
        // The pointer follows the cursor. A motion or a wheel names the
        // surface the browser delivered it to, which is the window under the
        // cursor and not necessarily the focused one, sending it to the focus
        // instead meant an unfocused window never saw `pointer.enter`, never
        // highlighted anything under the cursor and never scrolled, while the
        // focused one was silently pointed at coordinates from another window.
        let surface = match pointer_surface(&event) {
            Some(id) => {
                let object = object_for(known, id);
                surfaces
                    .iter()
                    .find(|surface| Some(surface.id()) == object)
                    .cloned()
            }
            None => target.clone(),
        };
        if matches!(event, InputEvent::Key { .. }) {
            use_keymap(state, keyboard, viewer);
        }
        // A surface the browser still holds and the compositor has already
        // dropped: skip it rather than deliver it somewhere it was not aimed.
        if let Some(surface) = surface {
            inject_input(state, pointer, keyboard, &surface, event, now);
        }
    }
    if let Some(replay) = taken_over {
        let mut sizes = Sizes::default();
        for message in replay {
            size_request(&mut sizes, message);
        }
        apply_sizes(state, known, sizes);
    }
}

/// How many messages from the browsers one pass of the loop takes in; the
/// rest wait for the next.
const MAX_DRAINED: usize = 1024;

/// The largest screenshot a browser may send, in bytes of RGBA: an 8K screen.
const MAX_SCREENSHOT: usize = 7680 * 4320 * 4;

/// The last evdev key code (`KEY_MAX` in `linux/input-event-codes.h`).
const KEY_MAX: u32 = 0x2ff;

/// Whether a browser's xkb layout or variant name is one xkb could have:
/// a short list of names. xkbcommon hands the names to C as strings and
/// panics on one with a NUL in it, which would take the compositor down.
fn xkb_name(name: &str) -> bool {
    name.len() <= 128
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b',' | b'(' | b')' | b'+' | b':')
        })
}

/// Releases for the keys the lease took from whoever had them down, as input
/// already let through.
fn released_keys(state: &mut Webland) -> Vec<(Viewer, InputEvent, bool)> {
    state
        .keys
        .released()
        .into_iter()
        .map(|keycode| {
            let release = InputEvent::Key {
                keycode,
                state: Press::Up,
            };
            (0, release, true)
        })
        .collect()
}

/// Draw at the pace of the fastest screen watching ([`viewers::Viewers::refresh`]),
/// and tell clients so through the output's mode.
fn apply_refresh(state: &mut Webland) {
    // Whole hertz: each page measures its screen a little differently, and a
    // mode change goes out to every client.
    let Some(millihertz) = state
        .viewers
        .refresh()
        .map(|millihertz| (millihertz + 500) / 1000 * 1000)
    else {
        return;
    };
    #[allow(clippy::cast_possible_wrap)]
    let refresh = millihertz as i32;
    if state.refresh == refresh {
        return;
    }
    state.refresh = refresh;
    state.frame_interval =
        std::time::Duration::from_nanos(1_000_000_000_000 / u64::from(millihertz));
    tracing::info!(millihertz, "refresh rate");
    set_output_mode(&state.output, state.screen, state.scale, refresh);
}

/// What the browser asked the desktop's size to be, in one pass.
#[derive(Default)]
struct Sizes {
    resize: Option<(Size, f64, Size, Size, Size)>,
    maximizing: Vec<(SurfaceId, Option<Size>)>,
    sizing: Vec<(SurfaceId, Size)>,
}

/// Take in one of the messages that size the desktop: `Resize`, `SetMaximized`
/// and `SetSize` are collected to apply together. Anything else is not one of
/// them and is ignored.
fn size_request(sizes: &mut Sizes, message: ClientMessage) {
    match message {
        ClientMessage::Resize {
            size,
            scale,
            screen,
            maximized,
            framed,
        } => sizes.resize = Some((size, scale, screen, maximized, framed)),
        ClientMessage::SetMaximized { id, size } => sizes.maximizing.push((id, size)),
        ClientMessage::SetSize { id, size } => sizes.sizing.push((id, size)),
        _ => {}
    }
}

fn apply_sizes(state: &mut Webland, known: &HashMap<ObjectId, Tracked>, sizes: Sizes) {
    // Maximizing is the client's job: it is told the size and the state, and
    // redraws itself to fit. The shell only moves the window to the corner.
    for (id, size) in sizes.maximizing {
        let Some(toplevel) = toplevel_for(state, known, id) else {
            // An X window is told a size and nothing else. `set_maximized`
            // exists, but it sets a hint the client reads back; the size is
            // what actually makes it redraw, and restoring means the size the
            // browser is showing rather than one the client remembers.
            if let Some(window) = x11_for_id(state, known, id) {
                configure_x11(state, &window, size);
            }
            continue;
        };
        toplevel.with_pending_state(|pending| {
            // `None` leaves the size to the client, which is how it gets back
            // to whatever it was before being maximized.
            pending.size = size.map(|size| state.logical(size).into());
            if size.is_some() {
                pending.states.set(xdg_toplevel::State::Maximized);
            } else {
                pending.states.unset(xdg_toplevel::State::Maximized);
            }
        });
        toplevel.send_configure();
    }

    // A resize grip is the same configure, minus the state: the client is told
    // a size and redraws at it. Maximized comes off, because a window the user
    // has just dragged to a size of their own is not maximized any more, and a
    // client left flagged maximized would keep drawing as if it were.
    for (id, size) in sizes.sizing {
        let Some(toplevel) = toplevel_for(state, known, id) else {
            if let Some(window) = x11_for_id(state, known, id) {
                configure_x11(state, &window, Some(size));
            }
            continue;
        };
        toplevel.with_pending_state(|pending| {
            pending.size = Some(state.logical(size).into());
            pending.states.unset(xdg_toplevel::State::Maximized);
        });
        toplevel.send_configure();
    }

    // A browser resize is a monitor changing mode: the output follows it and
    // windows keep their size, as on any desktop. The browser re-fits the ones
    // it has maximized or snapped. Only the first report reaches the windows,
    // which were opened at `WEBLAND_SIZE` for want of anything better.
    if let Some((size, scale, screen, maximized, framed)) = sizes.resize {
        // Anything outside this is a browser reporting nonsense, not a screen.
        let rescaled = (0.5..=8.0).contains(&scale) && (scale - state.scale).abs() > f64::EPSILON;
        if rescaled {
            state.scale = scale;
            // Every surface's density in device pixels has changed, including
            // one whose client ignores the scale and never redraws for it, so
            // all of them are announced again.
            state.keyframe = true;
            for surface in streamed_surfaces(state) {
                tell_scale(&surface, scale);
            }
        }
        let screen = state.logical(screen);
        if state.screen != screen || rescaled {
            state.screen = screen;
            set_output_mode(&state.output, screen, state.scale, state.refresh);
            layer_map_for_output(&state.output).arrange();
        }
        state.maximized = state.logical(maximized);
        state.framed = state.logical(framed);
        let wanted = state.logical(size);
        if state.size != wanted || rescaled {
            state.size = wanted;
            if !state.measured {
                state.resize_x11();
                for toplevel in state.xdg_shell_state.toplevel_surfaces() {
                    // A window someone shows on its own is theirs to size,
                    // whoever sizes the desktop: opened again at the desktop's
                    // size, it shrank under the person working in it.
                    let owned = known
                        .get(&toplevel.wl_surface().id())
                        .is_some_and(|tracked| state.viewers.owned(tracked.id));
                    if !owned {
                        state.open(toplevel);
                    }
                }
            }
        }
        state.measured = true;
    }
}

/// The surface a pointer event was delivered to, for the events that name one.
///
/// Buttons are absent on purpose: a `wl_pointer.button` has no surface of its
/// own and goes to whatever the pointer's focus is, which the motion that put
/// the cursor there has already set.
fn pointer_surface(event: &InputEvent) -> Option<SurfaceId> {
    match *event {
        InputEvent::PointerMotion { id, .. } | InputEvent::PointerScroll { id, .. } => Some(id),
        _ => None,
    }
}

/// What the browser has been told about one surface.
struct Tracked {
    id: SurfaceId,
    size: Option<Size>,
    /// The commits the browser's pixels came from, one per surface in the
    /// tree, so an untouched window costs nothing to skip.
    commits: Vec<CommitCounter>,
    /// The pixels the browser is holding, to diff the next capture against.
    /// Only the deflate path needs these; H.264 keeps its own reference frames.
    pixels: Vec<u8>,
    /// Built on first use and thrown away on resize, since both the filter graph
    /// and the encoder bake the dimensions in.
    encoder: Option<encode::Encoder>,
    /// What an encoder last failed to be built for: buffer size, input, fourcc
    /// and modifier. Not retried until one of those changes, since building one
    /// opens a VA-API device and a filter graph, and doing that on every commit
    /// of a surface that will never encode cost more than the deflate it fell
    /// back to.
    unencodable: Option<(Size, encode::Input, u32, u64)>,
    /// This surface's own pacing. One clock for the whole desktop would let a
    /// busy window spend the frame callbacks owed to the quiet ones.
    clock: FrameClock,
    /// The size of the buffer the client last committed, which is not always
    /// the size the browser is shown: an encoded surface is announced at whole
    /// macroblocks. Kept so a real resize can be told from a re-announce.
    buffer: Option<Size>,
    /// The title the browser has been told, so an unchanged one costs nothing.
    title: Option<String>,
    /// The application id the browser has been told, likewise.
    app_id: Option<String>,
    /// Where a popup was last said to hang. A menu the client repositions keeps
    /// its size, so a size change alone would not notice one moving.
    anchor: Option<Anchor>,
    /// Where a layer surface was last said to sit, likewise.
    overlay: Option<(i32, i32)>,
    /// Whether the browser was told to draw this window's titlebar. A client
    /// that changes who decorates it redraws at the same size when it is not
    /// maximized, and the browser would keep the chrome it opened with.
    decorated: Option<bool>,
    /// Whether the surface has an active pointer lock constraint.
    locked: bool,
}

/// Capture changed surfaces and emit their frames to the browser transport.
///
/// Only pixels that actually changed go on the wire, so an idle surface costs
/// nothing at all. A browser joining mid-stream has nothing for a damage
/// rectangle to land on, so it asks for a keyframe and gets whole surfaces once.
fn stream_dirty(
    state: &mut Webland,
    applications: &apps::Applications,
    mut renderer: Option<&mut GlesRenderer>,
    on_frame: Option<&dyn Fn(ServerMessage)>,
    known: &mut HashMap<ObjectId, Tracked>,
    next_surface_id: &mut u64,
) {
    state.screencopy.expire();
    let Some(emit) = on_frame else {
        return;
    };
    if std::mem::take(&mut state.screencopy.ask) {
        emit(ServerMessage::Screenshot);
    }
    let keyframe = std::mem::take(&mut state.keyframe);
    if std::mem::take(&mut state.announce_applications) {
        emit(ServerMessage::Applications(applications.listing()));
    }
    // Anything a client copied since the last pass. The browser puts it on the
    // real clipboard, which is what makes a copy here paste anywhere else.
    while let Ok(data) = state.pastes.try_recv() {
        emit(ServerMessage::Clipboard { data });
    }
    if std::mem::take(&mut state.announce_cursors) {
        let shapes = cursors::theme();
        if !shapes.is_empty() {
            emit(ServerMessage::Cursors {
                shapes: shapes.to_vec(),
            });
        }
    }
    if std::mem::take(&mut state.announce_cursor) {
        emit(ServerMessage::Cursor {
            name: state.cursor.clone(),
        });
    }
    // A request names a surface the browser has never heard of until that
    // surface has been announced; one arriving that early is dropped rather than
    // queued, since the gesture it belongs to is over by the time a window
    // exists to apply it to.
    for (surface, request) in std::mem::take(&mut state.requests) {
        if let Some(tracked) = known.get(&surface) {
            emit(ServerMessage::SurfaceRequest {
                id: tracked.id,
                request,
            });
        }
    }
    // Popups are surfaces like any other: they are captured, encoded and sent
    // down the same path a window is. What makes one a popup is where the
    // browser puts it, which is the anchor announced with it.
    state.popup_manager.cleanup();
    state.popups.retain(PopupSurface::alive);
    reconstrain_popups(state);
    let focused = state.focus.and_then(|id| object_for(known, id));
    let toplevels = streamed_surfaces(state);
    for surface in &toplevels {
        // Read before the surface is tracked, because both want `known` and the
        // parent's id has to be in it already; it is, since a popup cannot be
        // mapped before the surface it hangs from.
        let anchor = popup_anchor(state, known, surface);
        let transient_for = transient_parent(state, known, surface);
        let overlay = overlay_at(state, surface);
        let mut is_new = false;
        let tracked = known.entry(surface.id()).or_insert_with(|| {
            is_new = true;
            let id = SurfaceId(*next_surface_id);
            *next_surface_id += 1;
            Tracked {
                id,
                size: None,
                buffer: None,
                commits: Vec::new(),
                pixels: Vec::new(),
                encoder: None,
                unencodable: None,
                clock: FrameClock::new(),
                title: None,
                app_id: None,
                anchor: None,
                overlay: None,
                decorated: None,
                locked: false,
            }
        });
        if is_new && anchor.is_none() && !is_menu(state, &surface.id()) {
            state.focus = Some(tracked.id);
            state.activate_x11(Some(&surface.id()));
        }

        if let Some(pointer) = state.seat.get_pointer() {
            if focused.as_ref() == Some(&surface.id()) {
                with_pointer_constraint(surface, &pointer, |constraint| {
                    if let Some(c) = constraint
                        && !c.is_active()
                    {
                        c.activate();
                    }
                });
            } else {
                with_pointer_constraint(surface, &pointer, |constraint| {
                    if let Some(c) = constraint
                        && c.is_active()
                    {
                        c.deactivate();
                    }
                });
            }
        }
        let is_locked = state.seat.get_pointer().is_some_and(|pointer| {
            with_pointer_constraint(surface, &pointer, |constraint| {
                constraint
                    .is_some_and(|c| c.is_active() && matches!(*c, PointerConstraint::Locked(_)))
            })
        });
        if tracked.locked != is_locked {
            tracked.locked = is_locked;
            emit(ServerMessage::PointerConstraint {
                id: tracked.id,
                locked: is_locked,
            });
        }

        let commits = tree_commits(surface);
        // A popup moves without drawing anything new: a client repositioning
        // its menu after its window was resized acks the configure and commits
        // no new picture, and waiting for one left the menu where it had been.
        let moving = tracked.anchor != anchor || tracked.overlay != overlay;
        if commits.is_empty() || (tracked.commits == commits && !keyframe && !moving) {
            continue;
        }
        // A client that commits without waiting for its frame callback (a game
        // presenting in mailbox or immediate mode) would otherwise have every
        // commit encoded and queued, and the queue is seconds of input lag.
        // Skipped, not dropped: the commits stay unseen, so the newest picture
        // goes out once the browser acks, and H.264 still references the last
        // frame it actually sent.
        if !keyframe && !moving && !tracked.clock.has_room(std::time::Instant::now()) {
            continue;
        }
        // Prefer the client's own GPU buffer: its dimensions are known without
        // reading it, so an encodable surface never gets copied at all. Only
        // VA-API imports one; without it the buffer is read back like any other
        // and the frame goes to the CPU-fed encoder.
        let dmabuf = if encode::imports_dmabufs() {
            dmabuf_planes(surface)
        } else {
            None
        };
        let mut pixels = None;
        let mut captured_us = 0;
        let size = if let Some(planes) = &dmabuf {
            planes.size
        } else {
            let started = std::time::Instant::now();
            let captured = capture(renderer.as_deref_mut(), surface, state.scale);
            captured_us = started.elapsed().as_micros();
            match captured {
                Some((size, captured)) if !captured.is_empty() => {
                    pixels = Some(captured);
                    size
                }
                _ => continue,
            }
        };
        tracked.commits = commits;
        presented(state, surface);

        // Asked every announce rather than once: a client creates its decoration
        // object early, but nothing in the protocol makes it do so before its
        // first buffer, and a resize or a keyframe re-sends this anyway.
        let decorates_itself = state.decorates_itself(surface);

        // The encoder is built before the announce, not after, because what it
        // can encode decides what the browser is told: an H.264 surface is
        // whole macroblocks, and announcing the client's own size instead would
        // leave the browser holding a canvas wider than any frame that arrives.
        //
        // H.264 first: it is the only codec that gets a scrolling terminal into
        // a sane bitrate (gate 4).
        let wanted = if dmabuf.is_some() {
            encode::Input::Dmabuf
        } else {
            encode::Input::Cpu
        };
        // A client that switches buffer kinds needs a different graph entirely,
        // and one that resizes needs the dimensions rebaked into both the
        // filter graph and the codec.
        let resized_buffer = tracked.buffer != Some(size);
        tracked.buffer = Some(size);
        if resized_buffer
            || tracked
                .encoder
                .as_ref()
                .is_some_and(|encoder| encoder.input() != wanted)
        {
            tracked.encoder = None;
        }
        // Never a popup. A menu is the one surface the browser cannot size: it
        // is whatever the client drew, so the encoder's rounding down to whole
        // macroblocks would eat up to fifteen pixels of a menu's own edge, and
        // H.264 has no alpha to carry the transparent margin a client leaves
        // for its shadow, which arrives as a black frame around the menu.
        // The pixel path has neither problem, and a menu is small and still.
        let (fourcc, modifier) = dmabuf
            .as_ref()
            .map_or((0, 0), |planes| (planes.fourcc, planes.modifier));
        let attempt = (size, wanted, fourcc, modifier);
        // Nor a layer surface, which is drawn over the desktop and so needs the
        // alpha H.264 drops: slurp's selection is a tint, not a black screen.
        if tracked.encoder.is_none()
            && anchor.is_none()
            && overlay.is_none()
            && tracked.unencodable != Some(attempt)
        {
            match encode::Encoder::new(
                &render_node(),
                size.width,
                size.height,
                bitrate(),
                wanted,
                fourcc,
                modifier,
            ) {
                Ok(encoder) => {
                    tracked.encoder = Some(encoder);
                    tracked.unencodable = None;
                }
                Err(err) => {
                    tracked.unencodable = Some(attempt);
                    tracing::debug!(
                        %err,
                        fourcc = %String::from_utf8_lossy(&fourcc.to_le_bytes()),
                        modifier = format_args!("{modifier:#x}"),
                        "no H.264 encoder; sending deflate"
                    );
                }
            }
        }
        // What the browser will actually be shown: the encoder's picture where
        // there is one, and the client's buffer where the pixel codecs take it.
        let size = tracked.encoder.as_ref().map_or(size, |encoder| {
            let (width, height) = encoder.size();
            Size { width, height }
        });

        // A resize invalidates whatever the browser is holding, and so does a
        // browser that has just joined: both take the whole surface.
        let resized = tracked.size != Some(size);
        let moved = tracked.anchor != anchor || tracked.overlay != overlay;
        tracked.anchor = anchor;
        tracked.overlay = overlay;
        let redecorated = tracked.decorated.replace(!decorates_itself) != Some(!decorates_itself);
        let announced = keyframe || resized || moved || redecorated;
        if announced {
            tracked.size = Some(size);
            emit(ServerMessage::SurfaceCreated(SurfaceCreated {
                id: tracked.id,
                size,
                content: content_rect(surface, size, image_scale(surface, state.scale)),
                parent: anchor,
                decorated: !decorates_itself,
                floating: overlay.is_some() || floats(state, surface),
                transient_for,
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                scale: (state.scale / image_scale(surface, state.scale) * 120.0).round() as u32,
                overlay,
            }));
        }
        // After `SurfaceCreated`, never before: the browser hangs a title on a
        // window it already knows about, and one for a surface it has not been
        // told about yet is dropped. Cleared on announce for the same reason a
        // keyframe resends pixels; a browser that just arrived has heard
        // nothing, whatever the last one was told.
        if announced {
            tracked.title = None;
            tracked.app_id = None;
        }
        let app_id = surface_app_id(state, surface);
        if app_id.is_some() && tracked.app_id != app_id {
            tracked.app_id.clone_from(&app_id);
            if let Some(app_id) = app_id {
                emit(ServerMessage::SurfaceAppId {
                    id: tracked.id,
                    app_id,
                });
            }
        }
        let title = surface_title(state, surface);
        if title.is_some() && tracked.title != title {
            tracked.title.clone_from(&title);
            if let Some(title) = title {
                emit(ServerMessage::SurfaceTitle {
                    id: tracked.id,
                    title,
                });
            }
        }

        // Damage is empty on the encoded path; the encoder decides for itself
        // what changed, and says so far better than a bounding box can.
        if let Some(encoder) = tracked.encoder.as_mut() {
            let encoding = std::time::Instant::now();
            let encoded = match (&dmabuf, pixels.as_ref()) {
                (Some(p), _) => encoder.encode_dmabuf(&p.layout, p.fourcc, p.modifier, announced),
                (None, Some(bgra)) => encoder.encode(bgra, announced),
                (None, None) => encode::Encoded::Failed,
            };
            let encoded_us = encoding.elapsed().as_micros();
            match encoded {
                encode::Encoded::Packet(payload) => {
                    if let Some(commit) = state.traced_commit.take() {
                        tracing::debug!(
                            target: "latency",
                            commit_to_send_us = commit.elapsed().as_micros(),
                            captured_us,
                            encoded_us,
                            bytes = payload.len(),
                            "commit → sent"
                        );
                    }
                    emit(ServerMessage::SurfaceFrame(SurfaceFrame {
                        id: tracked.id,
                        codec: Codec::H264,
                        damage: Vec::new(),
                        payload,
                    }));
                    tracked.clock.on_send(std::time::Instant::now());
                    continue;
                }
                // The encoder has the frame and will emit it with the next one.
                // Sending the same picture by another codec would duplicate it
                // and leave the video stream missing what it already consumed.
                encode::Encoded::Pending => continue,
                encode::Encoded::Failed => {}
            }
        }

        // The encoder could not take this frame. Fall back to reading the buffer
        // back and deflating what changed, which works for anything.
        let Some(pixels) = pixels.or_else(|| {
            capture(renderer.as_deref_mut(), surface, state.scale).map(|(_, captured)| captured)
        }) else {
            continue;
        };
        if pixels.is_empty() {
            continue;
        }
        // These pixels are the client's buffer, which is the size the client
        // chose, not necessarily the size the browser was told about, since an
        // encoded surface is announced at whole macroblocks. Rows are found at
        // the buffer's own stride; rectangles are clipped to what the browser
        // holds.
        let buffer = tracked.buffer.unwrap_or(size);
        let whole = Rect {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        };
        let region = if announced {
            whole
        } else {
            match changed_region(&tracked.pixels, &pixels, buffer).and_then(|region| {
                // Nothing to send if everything that changed lies in the strip
                // the browser was never told about.
                let (left, top) = (
                    region.x.max(0).unsigned_abs(),
                    region.y.max(0).unsigned_abs(),
                );
                let width = region.width.min(size.width.saturating_sub(left));
                let height = region.height.min(size.height.saturating_sub(top));
                (width > 0 && height > 0).then_some(Rect {
                    width,
                    height,
                    ..region
                })
            }) {
                Some(region) => region,
                // Committed, but the pixels are identical: nothing to send.
                None => continue,
            }
        };

        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let payload = crop(&pixels, 0, (buffer.width * 4) as i32, region);
        tracked.pixels = pixels;
        emit(ServerMessage::SurfaceFrame(SurfaceFrame {
            id: tracked.id,
            codec: Codec::Deflate,
            damage: vec![region],
            payload: webland_protocol::deflate(&payload),
        }));
        tracked.clock.on_send(std::time::Instant::now());
    }

    // Tell the browser about anything that has gone. A closed window would
    // otherwise sit on screen for good: from the far end an idle surface and a
    // dead one look identical, both being simply an absence of frames.
    let live: Vec<ObjectId> = toplevels.iter().map(Resource::id).collect();
    known.retain(|id, tracked| {
        let alive = live.contains(id);
        if !alive {
            emit(ServerMessage::SurfaceDestroyed { id: tracked.id });
            if state.focus == Some(tracked.id) {
                state.focus = None;
            }
        }
        alive
    });
    state.server_decorated.retain(|id| live.contains(id));
    publish_windows(state, known);
}

/// The render node to open, for both the dmabuf global and the encoder.
fn render_node() -> String {
    std::env::var("WEBLAND_RENDER_NODE").unwrap_or_else(|_| String::from("/dev/dri/renderD128"))
}

/// Encoder target bitrate. A desktop is mostly still, so the encoder spends far
/// less than this in practice; it is a ceiling for the worst case.
fn bitrate() -> i64 {
    std::env::var("WEBLAND_BITRATE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8_000_000)
}

/// Every surface the browser is shown: windows, the menus they open, and the
/// windows that came from X.
///
/// One list, because two things walk it, the capture that sends pixels and the
/// frame clock that asks for the next ones, and a surface in one but not the
/// other is a window that either freezes or is never drawn.
fn streamed_surfaces(state: &Webland) -> Vec<WlSurface> {
    let mut surfaces: Vec<WlSurface> = state
        .xdg_shell_state
        .toplevel_surfaces()
        .iter()
        .map(|toplevel| toplevel.wl_surface().clone())
        .collect();
    // After their windows, which have to be known to the browser first.
    let overhangs: Vec<WlSurface> = surfaces.iter().flat_map(overhanging).collect();
    surfaces.extend(overhangs);
    surfaces.extend(state.popups.iter().map(|popup| popup.wl_surface().clone()));
    // An X window is a window like any other once it has a surface: captured,
    // encoded and paced down the same path. Everything above it differs, it is
    // configured in X and told to close in X, but none of that is pixels.
    surfaces.extend(state.x11.iter().filter_map(X11Surface::wl_surface));
    surfaces.extend(
        layer_map_for_output(&state.output)
            .layers()
            .map(|layer| layer.wl_surface().clone()),
    );
    surfaces
}

/// Where a layer surface sits on the screen, in the browser's device pixels;
/// `None` for anything that is not one.
fn overlay_at(state: &Webland, surface: &WlSurface) -> Option<(i32, i32)> {
    let layers = layer_map_for_output(&state.output);
    let layer = layers.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)?;
    let at = layers.layer_geometry(layer)?.loc;
    #[allow(clippy::cast_possible_truncation)]
    let device = |logical: i32| (f64::from(logical) * state.scale).round() as i32;
    Some((device(at.x), device(at.y)))
}

/// Fire frame callbacks so every mapped client renders its next frame, but only
/// when [`FrameClock`] says the browser is ready for one.
fn tick_frame_callbacks(
    state: &Webland,
    known: &mut HashMap<ObjectId, Tracked>,
    start_time: std::time::Instant,
) {
    let now = start_time.elapsed().as_millis() as u32;
    let at = std::time::Instant::now();
    for surface in streamed_surfaces(state) {
        // A surface with no entry yet has never been captured, so nobody is
        // waiting on its frames; it gets one on the next pass.
        if let Some(tracked) = known.get_mut(&surface.id())
            && tracked.clock.should_tick(at)
        {
            send_frames_surface_tree(&surface, now);
        }
    }
}

/// Run the compositor with a winit-backed output: a window on the host desktop.
///
/// Binds a fresh `wayland-N` socket (never `wayland-0`, and distinct from the
/// session's own display), prints its name, and (if `WEBLAND_SPAWN` is set)
/// launches that command with `WAYLAND_DISPLAY` pointed at us.
///
/// # Errors
/// Returns an error if the Wayland display, socket, or winit/GL backend cannot
/// be created, or if client dispatch fails.
///
/// `on_frame`, when present, receives a [`ServerMessage`] for every surface that
/// appears and for every redraw, the seam that feeds the browser transport.
/// (The frame payloads are placeholders until per-surface capture lands; this
/// wiring proves the compositor → transport → browser path end to end.)
///
/// # Panics
/// Panics if the GL renderer fails to bind or render a frame; the winit backend
/// is assumed healthy for the lifetime of the window.
pub fn run_winit(
    on_frame: Option<Box<dyn Fn(ServerMessage)>>,
    mut poll_client: Option<Box<dyn FnMut() -> Option<FromViewer>>>,
    bus: Option<&spawn::Bus>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut display: Display<Webland> = Display::new()?;
    let dh = display.handle();
    // An event loop only for XWayland: smithay hands its X server and window
    // manager over as calloop sources, and the compositor's own loop is a plain
    // one. Pumped with a zero timeout each pass rather than run, so the shape of
    // the main loop stays what it was.
    let mut event_loop: EventLoop<'static, Webland> = EventLoop::try_new()?;
    let xwayland_starting = xwayland::start(&event_loop.handle(), &dh);

    let compositor_state = CompositorState::new::<Webland>(&dh);
    let shm_state = ShmState::new::<Webland>(&dh, vec![]);
    // The window renders through winit's own GL context; no dmabuf global here.
    let dmabuf_state = DmabufState::new();
    let xdg_shell_state = XdgShellState::new::<Webland>(&dh);
    // The global is registered on the display, not held by the returned value,
    // and nothing here reads it back; it exists so clients can ask, and are
    // told the shell decorates.
    let _decoration = XdgDecorationState::new::<Webland>(&dh);
    // Cursor shapes by name. Without this global a client has no way to ask for
    // one, and falls back to committing a themed image as a surface, which is
    // a picture the browser is never sent, so every application would be stuck
    // with the arrow the browser draws.
    let _cursor_shape = CursorShapeManagerState::new::<Webland>(&dh);
    // How a client draws at a fractional scale: told the scale by the one,
    // it renders that much bigger and shrinks it back to size by the other.
    let _viewporter = ViewporterState::new::<Webland>(&dh);
    let _fractional_scale = FractionalScaleManagerState::new::<Webland>(&dh);
    let relative_pointer_state = RelativePointerManagerState::new::<Webland>(&dh);
    let pointer_constraints_state = PointerConstraintsState::new::<Webland>(&dh);
    let data_device_state = DataDeviceState::new::<Webland>(&dh);
    let primary_selection_state = PrimarySelectionState::new::<Webland>(&dh);
    let mut seat_state = SeatState::new();
    let seat = seat_state.new_wl_seat(&dh, "winit");

    let (copied, pastes) = std::sync::mpsc::channel();
    let mut state = Webland {
        compositor_state,
        xdg_shell_state,
        shm_state,
        dmabuf_state,
        seat_state,
        data_device_state,
        primary_selection_state,
        _relative_pointer_state: relative_pointer_state,
        _pointer_constraints_state: pointer_constraints_state,
        pointer_location: Point::from((0.0, 0.0)),
        output: browser_output(&dh, configured_size()),
        screen: configured_size(),
        layer_shell_state: WlrLayerShellState::new::<Webland>(&dh),
        screencopy: screencopy::Screencopy::default(),
        xwayland_shell_state: XWaylandShellState::new::<Webland>(&dh),
        xdg_foreign_state: XdgForeignState::new::<Webland>(&dh),
        _presentation: PresentationState::new::<Webland>(
            &dh,
            Clock::<Monotonic>::new().id() as u32,
        ),
        clock: Clock::new(),
        presented: 0,
        xwm: None,
        xdisplay: None,
        xwayland_gone: false,
        x11: Vec::new(),
        seat,
        keyframe: false,
        frame_interval: FRAME_INTERVAL,
        refresh: 60_000,
        focus: None,
        size: configured_size(),
        maximized: configured_size(),
        framed: configured_size(),
        measured: false,
        scale: 1.0,
        announce_applications: false,
        server_decorated: HashSet::new(),
        requests: Vec::new(),
        x11_restack: None,
        held_input: Vec::new(),
        viewers: viewers::Viewers::default(),
        keys: keys::KeyLease::default(),
        traced_key: None,
        traced_commit: None,
        keymap: default_layout(),
        popups: Vec::new(),
        popup_manager: PopupManager::default(),
        popup_windows: HashMap::new(),
        dh: dh.clone(),
        clipboard: ClipboardData::default(),
        loop_handle: event_loop.handle(),
        copied,
        pastes,
        cursor: String::from("default"),
        announce_cursor: false,
        announce_cursors: false,
    };

    let keyboard = state
        .seat
        // 600ms before repeat, then 25 keys/s. These go to the client verbatim
        // as wl_keyboard.repeat_info and the client does the repeating, so the
        // numbers are not ours to be approximate about: the placeholder 200/200
        // asked for 200 keys a second, and a key-up that took a few frames to
        // arrive spelled out thirty characters.
        .add_keyboard(xkb_config(), 600, 25)
        .unwrap();
    let pointer = state.seat.add_pointer();

    let listener = ListeningSocket::bind_auto("wayland", 1..33)?;
    let socket_name = listener
        .socket_name()
        .map(std::ffi::OsStr::to_os_string)
        .ok_or("listening socket has no name")?;
    tracing::info!(display = ?socket_name, "Webland compositor is up; point clients here");

    // Before anything is launched: an X client reads `DISPLAY` once, at startup,
    // and a client started before the X server would never see it. Skipped
    // entirely when no X server was spawned, or the wait is a timeout nothing
    // can end, five seconds of nothing on every machine without XWayland.
    if xwayland_starting {
        xwayland::wait_ready(&mut event_loop, &mut display, &mut state);
    }

    // Everything launched from here on joins this session: our socket, our X
    // display, and a session bus that is ours rather than the host's.
    let env = spawn::Env::new(&socket_name, state.xdisplay, bus);

    if let Some(cmd) = std::env::var_os("WEBLAND_SPAWN") {
        match spawn::start(&mut env.command(&cmd)) {
            Ok(()) => tracing::info!(command = ?cmd, "spawned client"),
            Err(err) => tracing::warn!(command = ?cmd, %err, "failed to spawn client"),
        }
    }
    apps::autostart(&env);

    let (mut backend, mut winit) = winit::init::<GlesRenderer>()?;
    // Scanned now and re-scanned only when a directory changes: installing or
    // removing an application while the session runs has to reach the launcher,
    // but re-reading a hundred files every pass would be paying for nothing.
    let mut applications = apps::Applications::scan();
    tracing::info!(
        count = applications.listing().len(),
        "applications available"
    );

    let start_time = std::time::Instant::now();

    // Maps each live surface to its announced id and last announced size.
    let mut known: HashMap<_, Tracked> = HashMap::new();
    let mut next_surface_id: u64 = 0;
    loop {
        let status = winit.dispatch_new_events(|event| match event {
            WinitEvent::Input(BackendInputEvent::Keyboard { event }) => {
                keyboard.input::<(), _>(
                    &mut state,
                    event.key_code(),
                    event.state(),
                    0.into(),
                    0,
                    |_, _, _| FilterResult::Forward,
                );
            }
            WinitEvent::Input(BackendInputEvent::PointerMotionAbsolute { .. }) => {
                if let Some(surface) = state.xdg_shell_state.toplevel_surfaces().iter().next() {
                    let surface = surface.wl_surface().clone();
                    keyboard.set_focus(&mut state, Some(surface.into()), 0.into());
                }
            }
            _ => {}
        });

        if matches!(status, PumpStatus::Exit(_)) || STOP.load(Ordering::Relaxed) {
            return Ok(());
        }

        // An application installed or removed since the last pass: the browser
        // holds the listing, so it has to be told the new one.
        if applications.refresh() {
            state.announce_applications = true;
        }

        drain_client(
            &mut state,
            &mut poll_client,
            &mut known,
            &Session {
                keyboard: &keyboard,
                pointer: &pointer,
                start_time,
                applications: &applications,
                env: &env,
            },
        );

        let size = backend.window_size();
        let damage = Rectangle::from_size(size);

        // Scoped so `framebuffer` (and the renderer borrow) drop before submit.
        {
            let (renderer, mut framebuffer) = backend.bind().unwrap();
            let elements = state
                .xdg_shell_state
                .toplevel_surfaces()
                .iter()
                .flat_map(|surface| {
                    render_elements_from_surface_tree(
                        renderer,
                        surface.wl_surface(),
                        (0, 0),
                        1.0,
                        1.0,
                        Kind::Unspecified,
                    )
                })
                .collect::<Vec<WaylandSurfaceRenderElement<GlesRenderer>>>();

            let mut frame = renderer
                .render(&mut framebuffer, size, Transform::Flipped180)
                .unwrap();
            frame
                .clear(Color32F::new(0.1, 0.1, 0.12, 1.0), &[damage])
                .unwrap();
            draw_render_elements(&mut frame, 1.0, &elements, &[damage]).unwrap();
            let _sync = frame.finish().unwrap();
        }

        stream_dirty(
            &mut state,
            &applications,
            None,
            on_frame.as_deref(),
            &mut known,
            &mut next_surface_id,
        );
        tick_frame_callbacks(&state, &mut known, start_time);

        if let Some(stream) = listener.accept()? {
            // The handle is dropped: the display owns the connection, and the
            // `Vec` these used to be pushed into only ever grew, one entry per
            // client that had ever connected, live or long gone.
            display
                .handle()
                .insert_client(stream, Arc::new(ClientState::default()))?;
        }

        display.dispatch_clients(&mut state)?;
        event_loop.dispatch(Some(std::time::Duration::ZERO), &mut state)?;
        display.flush_clients()?;

        backend.submit(Some(&[damage])).unwrap();
    }
}

/// Run the compositor headless: no local window, the browser is the only display.
///
/// A renderer-free Wayland event loop; shm clients are captured directly and
/// streamed, so no GLES/EGL context is needed. Frame callbacks are driven at
/// ~60Hz, which is what paces client rendering in the absence of an output.
///
/// # Errors
/// Returns an error if the Wayland display or socket cannot be created, or if
/// client dispatch fails.
pub fn run_headless(
    on_frame: Option<Box<dyn Fn(ServerMessage)>>,
    mut poll_client: Option<Box<dyn FnMut() -> Option<FromViewer>>>,
    // Pinged whenever `poll_client` has something, so input is handled the
    // moment it arrives rather than at the next tick.
    wake: Option<PingSource>,
    bus: Option<&spawn::Bus>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut display: Display<Webland> = Display::new()?;
    let dh = display.handle();
    // XWayland's X server and window manager arrive as calloop sources, so they
    // live here, along with what the loop waits on between passes. Pumped each
    // pass rather than run, so the shape of the main loop stays what it was.
    let mut event_loop: EventLoop<'static, Webland> = EventLoop::try_new()?;
    let xwayland_starting = xwayland::start(&event_loop.handle(), &dh);
    // The loop waits on these instead of sleeping: browser input, and any
    // client request (a commit is one), each end the wait as they arrive.
    if let Some(wake) = wake {
        event_loop
            .handle()
            .insert_source(wake, |(), (), _| {})
            .map_err(|err| err.error)?;
    }
    event_loop
        .handle()
        .insert_source(
            Generic::new(
                display.backend().poll_fd().try_clone_to_owned()?,
                Interest::READ,
                Trigger::Level,
            ),
            |_, _, _| Ok(PostAction::Continue),
        )
        .map_err(|err| err.error)?;

    let compositor_state = CompositorState::new::<Webland>(&dh);
    let shm_state = ShmState::new::<Webland>(&dh, vec![]);
    let gpu = open_gpu();
    let mut dmabuf_state = DmabufState::new();
    // Must be the v4 global, built with default feedback. A v3 global advertises
    // formats but never names a device, and Mesa's EGL Wayland platform learns
    // which DRM node to open from exactly that: without feedback it gets fd -1,
    // gives up, and the client silently falls back to wl_shm.
    if let Some((renderer, device)) = gpu.as_ref() {
        // Advertise only what the encoder can actually take. Left to itself Mesa
        // picks a compressed AMD modifier, which arrives as two planes, pixels
        // plus DCC metadata, in two buffer objects, and VA-API will only map a
        // frame made from one. Offering LINEAR alone makes the client allocate
        // something importable, so the zero-copy path is available at all.
        //
        // Limitation: LINEAR is the one modifier certain to work everywhere, at
        // the cost of the client rendering into an untiled buffer. Querying
        // VA-API for the tiled modifiers it can import would be faster for the
        // client and is the upgrade path.
        //
        // That restriction only buys something when VA-API can encode at all.
        // Where it cannot (NVIDIA's VA-API driver decodes only), every buffer is
        // read back through the renderer anyway, and LINEAR-only is worse than
        // useless: the NVIDIA driver will not allocate a linear buffer a client
        // can also scan out, so Chromium's GPU process fails to create its
        // swapchain, crashes three times and falls back to software rendering,
        // WebGL included. Offer every modifier the renderer imports instead.
        let zero_copy = encode::vaapi_encodes(&render_node());
        if !zero_copy {
            tracing::info!(
                "VA-API cannot encode here; offering every dmabuf modifier the renderer imports"
            );
        }
        let formats: Vec<_> = renderer
            .dmabuf_formats()
            .iter()
            .filter(|format| {
                !zero_copy
                    || (format.modifier == Modifier::Linear && encode::imports(format.code as u32))
            })
            .copied()
            .collect();
        let feedback = DmabufFeedbackBuilder::new(*device, formats).build()?;
        dmabuf_state.create_global_with_default_feedback::<Webland>(&dh, &feedback);
    }
    let mut renderer = gpu.map(|(renderer, _)| renderer);
    let xdg_shell_state = XdgShellState::new::<Webland>(&dh);
    // The global is registered on the display, not held by the returned value,
    // and nothing here reads it back; it exists so clients can ask, and are
    // told the shell decorates.
    let _decoration = XdgDecorationState::new::<Webland>(&dh);
    // Cursor shapes by name. Without this global a client has no way to ask for
    // one, and falls back to committing a themed image as a surface, which is
    // a picture the browser is never sent, so every application would be stuck
    // with the arrow the browser draws.
    let _cursor_shape = CursorShapeManagerState::new::<Webland>(&dh);
    // How a client draws at a fractional scale: told the scale by the one,
    // it renders that much bigger and shrinks it back to size by the other.
    let _viewporter = ViewporterState::new::<Webland>(&dh);
    let _fractional_scale = FractionalScaleManagerState::new::<Webland>(&dh);
    let relative_pointer_state = RelativePointerManagerState::new::<Webland>(&dh);
    let pointer_constraints_state = PointerConstraintsState::new::<Webland>(&dh);
    let data_device_state = DataDeviceState::new::<Webland>(&dh);
    let primary_selection_state = PrimarySelectionState::new::<Webland>(&dh);
    // Where on the screen an output is, in logical pixels; grim and slurp read
    // it rather than guess from the mode and the scale.
    let _xdg_output = OutputManagerState::new_with_xdg_output::<Webland>(&dh);
    screencopy::create_global(&dh);
    let mut seat_state = SeatState::new();
    let seat = seat_state.new_wl_seat(&dh, "webland");

    let (copied, pastes) = std::sync::mpsc::channel();
    let mut state = Webland {
        compositor_state,
        xdg_shell_state,
        shm_state,
        dmabuf_state,
        seat_state,
        data_device_state,
        primary_selection_state,
        _relative_pointer_state: relative_pointer_state,
        _pointer_constraints_state: pointer_constraints_state,
        pointer_location: Point::from((0.0, 0.0)),
        output: browser_output(&dh, configured_size()),
        screen: configured_size(),
        layer_shell_state: WlrLayerShellState::new::<Webland>(&dh),
        screencopy: screencopy::Screencopy::default(),
        xwayland_shell_state: XWaylandShellState::new::<Webland>(&dh),
        xdg_foreign_state: XdgForeignState::new::<Webland>(&dh),
        _presentation: PresentationState::new::<Webland>(
            &dh,
            Clock::<Monotonic>::new().id() as u32,
        ),
        clock: Clock::new(),
        presented: 0,
        xwm: None,
        xdisplay: None,
        xwayland_gone: false,
        x11: Vec::new(),
        seat,
        keyframe: false,
        frame_interval: FRAME_INTERVAL,
        refresh: 60_000,
        focus: None,
        size: configured_size(),
        maximized: configured_size(),
        framed: configured_size(),
        measured: false,
        scale: 1.0,
        announce_applications: false,
        server_decorated: HashSet::new(),
        requests: Vec::new(),
        x11_restack: None,
        held_input: Vec::new(),
        viewers: viewers::Viewers::default(),
        keys: keys::KeyLease::default(),
        traced_key: None,
        traced_commit: None,
        keymap: default_layout(),
        popups: Vec::new(),
        popup_manager: PopupManager::default(),
        popup_windows: HashMap::new(),
        dh: dh.clone(),
        clipboard: ClipboardData::default(),
        loop_handle: event_loop.handle(),
        copied,
        pastes,
        cursor: String::from("default"),
        announce_cursor: false,
        announce_cursors: false,
    };

    let keyboard = state
        .seat
        // 600ms before repeat, then 25 keys/s. These go to the client verbatim
        // as wl_keyboard.repeat_info and the client does the repeating, so the
        // numbers are not ours to be approximate about: the placeholder 200/200
        // asked for 200 keys a second, and a key-up that took a few frames to
        // arrive spelled out thirty characters.
        .add_keyboard(xkb_config(), 600, 25)
        .unwrap();
    let pointer = state.seat.add_pointer();

    let listener = ListeningSocket::bind_auto("wayland", 1..33)?;
    let socket_name = listener
        .socket_name()
        .map(std::ffi::OsStr::to_os_string)
        .ok_or("listening socket has no name")?;
    tracing::info!(display = ?socket_name, "Webland compositor is up (headless); the browser is the display");

    // Before anything is launched: an X client reads `DISPLAY` once, at startup,
    // and a client started before the X server would never see it. Skipped
    // entirely when no X server was spawned, or the wait is a timeout nothing
    // can end, five seconds of nothing on every machine without XWayland.
    if xwayland_starting {
        xwayland::wait_ready(&mut event_loop, &mut display, &mut state);
    }

    // Everything launched from here on joins this session: our socket, our X
    // display, and a session bus that is ours rather than the host's.
    let env = spawn::Env::new(&socket_name, state.xdisplay, bus);

    if let Some(cmd) = std::env::var_os("WEBLAND_SPAWN") {
        match spawn::start(&mut env.command(&cmd)) {
            Ok(()) => tracing::info!(command = ?cmd, "spawned client"),
            Err(err) => tracing::warn!(command = ?cmd, %err, "failed to spawn client"),
        }
    }
    apps::autostart(&env);

    // Scanned now and re-scanned only when a directory changes: installing or
    // removing an application while the session runs has to reach the launcher,
    // but re-reading a hundred files every pass would be paying for nothing.
    let mut applications = apps::Applications::scan();
    tracing::info!(
        count = applications.listing().len(),
        "applications available"
    );

    let start_time = std::time::Instant::now();
    let mut known: HashMap<ObjectId, Tracked> = HashMap::new();
    let mut next_surface_id: u64 = 0;
    let mut next_tick = std::time::Instant::now();
    loop {
        if STOP.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Some(stream) = listener.accept()? {
            // The handle is dropped: the display owns the connection, and the
            // `Vec` these used to be pushed into only ever grew, one entry per
            // client that had ever connected, live or long gone.
            display
                .handle()
                .insert_client(stream, Arc::new(ClientState::default()))?;
        }
        display.dispatch_clients(&mut state)?;
        event_loop.dispatch(Some(std::time::Duration::ZERO), &mut state)?;

        // Paced work, once a frame however often the loop wakes: frame callbacks
        // (a client woken by each ack would outrun 60Hz) and the application
        // scan, which stats directories.
        let now = std::time::Instant::now();
        let tick = now >= next_tick;
        if tick {
            // On a fixed grid: counted from when the tick was due rather than
            // when it ran, so waking late does not stretch every frame. A pass
            // more than a frame behind starts the grid again instead of
            // bursting to catch up.
            next_tick += state.frame_interval;
            if next_tick <= now {
                next_tick = now + state.frame_interval;
            }
            // An application installed or removed since the last pass: the
            // browser holds the listing, so it has to be told the new one.
            if applications.refresh() {
                state.announce_applications = true;
            }
        }

        drain_client(
            &mut state,
            &mut poll_client,
            &mut known,
            &Session {
                keyboard: &keyboard,
                pointer: &pointer,
                start_time,
                applications: &applications,
                env: &env,
            },
        );
        stream_dirty(
            &mut state,
            &applications,
            renderer.as_mut(),
            on_frame.as_deref(),
            &mut known,
            &mut next_surface_id,
        );
        if tick {
            tick_frame_callbacks(&state, &mut known, start_time);
        }

        display.flush_clients()?;
        // Wait for input, a client request or the next tick, whichever is
        // first. Sleeping out the tick instead cost a keystroke up to a frame
        // to be read and another for the client's redraw to be captured.
        event_loop.dispatch(
            Some(next_tick.saturating_duration_since(std::time::Instant::now())),
            &mut state,
        )?;
    }
}

impl OutputHandler for Webland {}

delegate_compositor!(Webland);
delegate_output!(Webland);
delegate_layer_shell!(Webland);
delegate_xwayland_shell!(Webland);
delegate_xdg_shell!(Webland);
delegate_xdg_decoration!(Webland);
delegate_cursor_shape!(Webland);
delegate_shm!(Webland);
delegate_dmabuf!(Webland);
delegate_seat!(Webland);
delegate_data_device!(Webland);
delegate_primary_selection!(Webland);
delegate_pointer_constraints!(Webland);
delegate_relative_pointer!(Webland);
delegate_viewporter!(Webland);
delegate_fractional_scale!(Webland);
delegate_xdg_foreign!(Webland);
delegate_presentation!(Webland);

impl XdgForeignHandler for Webland {
    fn xdg_foreign_state(&mut self) -> &mut XdgForeignState {
        &mut self.xdg_foreign_state
    }
}

impl FractionalScaleHandler for Webland {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        tell_scale(&surface, self.scale);
    }
}

impl Webland {
    /// A size from the browser, in its device pixels, as the logical size a
    /// client is configured at.
    #[allow(clippy::cast_possible_truncation)]
    fn logical(&self, size: Size) -> (i32, i32) {
        let scaled = |pixels: u32| ((f64::from(pixels) / self.scale).round() as i32).max(1);
        (scaled(size.width), scaled(size.height))
    }
}

/// Tell a surface tree the scale to draw at: fractionally to a client that
/// asked for that, and rounded up as a buffer scale to one that did not, which
/// the browser then shrinks. Rounded down instead, it would be enlarged and
/// soft.
fn tell_scale(surface: &WlSurface, scale: f64) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, &()| TraversalAction::DoChildren(()),
        |surface, states, &()| {
            with_fractional_scale(states, |fractional| fractional.set_preferred_scale(scale));
            #[allow(clippy::cast_possible_truncation)]
            send_surface_state(surface, states, scale.ceil() as i32, Transform::Normal);
        },
        |_, _, &()| true,
    );
}

#[cfg(test)]
mod tests {
    use super::{
        FrameClock, HIDDEN_FRAME_INTERVAL, IDLE_FRAME_INTERVAL, INITIAL_FRAME_CREDIT, Logical,
        MAX_FRAME_CREDIT, Rectangle, Refit, STALE_FRAME, ancestry, changed_region, clip, crop,
        pointer_surface, refit,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn only_names_xkb_could_have_are_taken() {
        assert!(super::xkb_name("ru,us"));
        assert!(super::xkb_name("de(nodeadkeys)"));
        assert!(super::xkb_name(""));
        assert!(!super::xkb_name("us\0"));
        assert!(!super::xkb_name("us;rm"));
        assert!(!super::xkb_name(&"a".repeat(129)));
    }
    use webland_core::{Point, Rect, Size, SurfaceId};
    use webland_protocol::{InputEvent, Press};

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// Motion and scroll go to the window the browser delivered them to;
    /// everything else follows the keyboard focus. Routing all of it to the
    /// focus meant hovering or scrolling an unfocused window moved the pointer
    /// inside the focused one instead.
    #[test]
    fn only_motion_and_scroll_name_the_surface_they_go_to() {
        let hovered = SurfaceId(4);
        assert_eq!(
            pointer_surface(&InputEvent::PointerMotion {
                id: hovered,
                position: Point { x: 3.0, y: 4.0 },
            }),
            Some(hovered)
        );
        assert_eq!(
            pointer_surface(&InputEvent::PointerScroll {
                id: hovered,
                dx: 0.0,
                dy: -120.0,
            }),
            Some(hovered)
        );
        // A button has no surface of its own in Wayland: it goes to the
        // pointer's focus, which the motion above has already set. So do keys,
        // and so does locked relative motion.
        for event in [
            InputEvent::PointerButton {
                button: 0x110,
                state: Press::Down,
            },
            InputEvent::Key {
                keycode: 30,
                state: Press::Down,
            },
            InputEvent::PointerMotionRelative { dx: 1.0, dy: 1.0 },
        ] {
            assert_eq!(pointer_surface(&event), None);
        }
    }

    #[test]
    fn a_popup_is_refitted_only_as_far_as_its_client_can_follow() {
        let at = |x, y, w, h| Rectangle::<i32, Logical>::new((x, y).into(), (w, h).into());
        let menu = at(1180, 82, 420, 878);
        // Told, it is drawn wherever and however big it now fits.
        assert_eq!(
            refit(menu, at(1180, 82, 420, 478), true),
            Refit::Configure(at(1180, 82, 420, 478))
        );
        // Not told: moving is fine, the picture stays as drawn.
        assert_eq!(
            refit(menu, at(880, 82, 420, 878), false),
            Refit::Move(at(880, 82, 420, 878))
        );
        // A window that grew gives no reason to redraw it bigger.
        assert_eq!(
            refit(at(1180, 82, 420, 478), at(1180, 82, 420, 878), false),
            Refit::Move(at(1180, 82, 420, 478))
        );
        // Shrinking it is the client's to draw: closed.
        assert_eq!(refit(menu, at(1180, 82, 420, 478), false), Refit::Close);
    }

    #[test]
    fn ancestry_reaches_the_root_and_refuses_to_loop() {
        // A submenu of a menu of a window: clicking the submenu must leave all
        // three standing, which is what keeping the whole chain is for.
        let parents = |id: &u32| match id {
            3 => Some(2),
            2 => Some(1),
            _ => None,
        };
        assert_eq!(ancestry(Some(3), parents), vec![3, 2, 1]);
        assert_eq!(ancestry(Some(1), parents), vec![1]);
        assert_eq!(ancestry(None::<u32>, parents), Vec::<u32>::new());
        // A client that describes a cycle gets a finite answer, not a hang.
        assert_eq!(
            ancestry(Some(9), |id: &u32| Some(if *id == 9 { 8 } else { 9 })),
            vec![9, 8]
        );
    }

    #[test]
    fn clip_keeps_the_window_inside_the_image() {
        let image = Size {
            width: 100,
            height: 80,
        };
        // The ordinary case: a client that drew a 10px shadow all round.
        assert_eq!(clip((10, 10), (80, 60), image), rect(10, 10, 80, 60));
        // A geometry larger than what was committed is trimmed, not trusted.
        assert_eq!(clip((10, 10), (200, 200), image), rect(10, 10, 90, 70));
        // Nonsense stays inside the image and stays visible: an empty rectangle
        // would be a window drawn at zero pixels, which reads as a lost window.
        assert_eq!(clip((-5, -5), (50, 40), image), rect(0, 0, 50, 40));
        assert_eq!(clip((500, 500), (50, 40), image), rect(100, 80, 1, 1));
        assert_eq!(clip((0, 0), (0, 0), image), rect(0, 0, 1, 1));
    }

    #[test]
    fn changed_region_bounds_only_what_differs() {
        let size = Size {
            width: 4,
            height: 3,
        };
        let old = vec![0u8; 4 * 3 * 4];
        assert_eq!(changed_region(&old, &old, size), None);

        // One pixel, at (2, 1): row 1 of 4 pixels, then 2 pixels in.
        let mut new = old.clone();
        new[(4 + 2) * 4] = 9;
        assert_eq!(changed_region(&old, &new, size), Some(rect(2, 1, 1, 1)));

        // Two apart: the box spans them, rows and columns both.
        new[(2 * 4) * 4 + 3] = 9;
        assert_eq!(changed_region(&old, &new, size), Some(rect(0, 1, 3, 2)));

        // A resize is not a diff; the caller sends the whole surface instead.
        assert_eq!(changed_region(&old, &new[..8], size), None);
    }

    #[test]
    fn crop_packs_rows_and_refuses_to_read_past_the_buffer() {
        // 4x2 BGRA, each pixel byte = its row number, with 4 bytes of padding
        // per row so the stride is not the width.
        let stride: i32 = 4 * 4 + 4;
        let mut buffer = vec![0u8; stride as usize * 2];
        buffer[stride as usize..stride as usize + 16].fill(1);

        let packed = crop(&buffer, 0, stride, rect(1, 1, 2, 1));
        assert_eq!(packed, vec![1u8; 8]);
        // Short buffer: return nothing rather than read off the end.
        assert_eq!(
            crop(&buffer[..stride as usize], 0, stride, rect(0, 1, 4, 1)),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn frame_clock_fills_the_pipe_then_waits_for_the_browser() {
        let now = Instant::now();
        let mut clock = FrameClock::new();

        // Clients may render a little before any browser has presented.
        for _ in 0..INITIAL_FRAME_CREDIT {
            assert!(clock.should_tick(now));
            clock.on_send(now);
        }
        // Pipe full: no more callbacks until the browser catches up, so the
        // client cannot run ahead into frames that will be discarded.
        assert!(!clock.should_tick(now));

        clock.on_ack(now);
        assert!(clock.should_tick(now));
        clock.on_send(now);
        assert!(!clock.should_tick(now));
        // Capture is gated on the same room, so a client that ignores its
        // callbacks still cannot queue frames.
        assert!(!clock.has_room(now));
        clock.on_ack(now);
        assert!(clock.has_room(now));
    }

    #[test]
    fn frame_clock_idles_a_hidden_surface_however_fast_it_is_acked() {
        let start = Instant::now();
        let mut clock = FrameClock::new();
        clock.hidden = true;
        clock.on_send(start);
        clock.on_ack(start);
        // Acked at once, so the pipe is empty, and still nothing until the
        // hidden interval has passed.
        assert!(!clock.has_room(start + HIDDEN_FRAME_INTERVAL / 2));
        assert!(clock.has_room(start + HIDDEN_FRAME_INTERVAL));
        // Back on screen: the ack-paced pipe is all that limits it.
        clock.hidden = false;
        assert!(clock.has_room(start));
    }

    #[test]
    fn frame_clock_restarts_without_waiting_out_a_gone_browser() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        for _ in 0..INITIAL_FRAME_CREDIT {
            clock.on_send(now);
        }
        assert!(!clock.should_tick(now));
        // Those frames went to a page that has since reloaded; the new one asks
        // for a keyframe and the pipe opens at once, not a second later.
        clock.restart();
        assert!(clock.should_tick(now));
    }

    #[test]
    fn frame_clock_does_not_leak_callbacks_that_drew_nothing() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        // A client that is called back and has nothing to draw sends no frame,
        // so nothing will ever be acked for it. That must not cost the pipe a
        // slot, or a few idle moments leave it running one frame per round trip.
        for _ in 0..10 {
            assert!(clock.should_tick(now));
        }
        for _ in 0..INITIAL_FRAME_CREDIT {
            clock.on_send(now);
        }
        assert!(!clock.should_tick(now));
    }

    #[test]
    fn frame_clock_keeps_clients_alive_with_no_browser() {
        let start = Instant::now();
        let mut clock = FrameClock::new();
        for _ in 0..INITIAL_FRAME_CREDIT {
            assert!(clock.should_tick(start));
            clock.on_send(start);
        }
        assert!(!clock.should_tick(start));

        // Without this, a compositor whose browser never connects would stall
        // every client forever: no render, no frame, no ack, no room.
        assert!(clock.should_tick(start + IDLE_FRAME_INTERVAL));
        assert!(!clock.should_tick(start + IDLE_FRAME_INTERVAL));
    }

    #[test]
    fn frame_clock_forgets_frames_nobody_will_ack() {
        let start = Instant::now();
        let mut clock = FrameClock::new();
        // Sent before any browser connected: never acked.
        for _ in 0..INITIAL_FRAME_CREDIT {
            clock.on_send(start);
        }
        let later = start + STALE_FRAME + Duration::from_millis(1);
        assert!(
            clock.should_tick(later),
            "stale frames must not hold the pipe"
        );

        // And the next ack pairs with its own send, not one from before.
        clock.on_send(later);
        clock.on_ack(later + Duration::from_millis(5));
        assert_eq!(clock.round_trip, Duration::from_millis(5));
    }

    #[test]
    fn frame_clock_caps_banked_credit() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        // A burst of acks (or a browser reconnecting) must not let clients
        // free-run afterwards. Nothing was sent, so no round trip is measured
        // and the ceiling stays where it started.
        for _ in 0..50 {
            clock.on_ack(now);
        }
        for _ in 0..INITIAL_FRAME_CREDIT {
            assert!(clock.should_tick(now));
            clock.on_send(now);
        }
        assert!(!clock.should_tick(now));
    }

    #[test]
    fn frame_clock_opens_up_over_a_slow_link() {
        let now = Instant::now();
        let mut clock = FrameClock::new();
        // A 96ms round trip fits six 16ms frames in the pipe, so holding the
        // client to two would cap it at a fraction of the rate it could run.
        let trip = Duration::from_millis(96);
        for _ in 0..12 {
            clock.on_send(now);
            clock.on_ack(now + trip);
        }
        let mut ticks = 0;
        while clock.should_tick(now) {
            clock.on_send(now);
            ticks += 1;
        }
        assert!(
            ticks > INITIAL_FRAME_CREDIT,
            "a slow link should allow more frames in flight, got {ticks}"
        );
        assert!(ticks <= MAX_FRAME_CREDIT, "but never more than the bound");
    }
}
