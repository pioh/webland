//! Desktop geometry: the viewport, the snap zones, and the two gestures that
//! change a window's box.

use webland_core::Size;

/// Round a float to a pixel count.
///
/// The clamp is the point. `as` alone is saturating, so it cannot produce a
/// wrapped value, but it turns a negative into 0 and a NaN into 0 without
/// saying so, and a zero-sized window is not a thing a caller ever wants. One
/// pixel is: it is visibly wrong instead of invisibly wrong.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped above
pub fn pixels(value: f64) -> u32 {
    if value.is_nan() {
        return 1;
    }
    value.round().clamp(1.0, f64::from(u32::MAX)) as u32
}

/// Round a float to a screen coordinate.
///
/// Same reasoning as [`pixels`], except that a coordinate is allowed to be
/// negative (a window dragged off the left edge has a negative `x`) so only
/// the range is clamped.
#[must_use]
#[allow(clippy::cast_possible_truncation)] // clamped above
pub fn coord(value: f64) -> i32 {
    if value.is_nan() {
        return 0;
    }
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// The element at a viewport coordinate.
///
/// `elementFromPoint` takes `f32`; the narrowing is lossless at any coordinate a
/// screen actually has.
#[must_use]
#[allow(clippy::cast_possible_truncation)] // f64 -> f32, at screen scale
pub fn element_at(document: &web_sys::Document, x: f64, y: f64) -> Option<web_sys::Element> {
    document.element_from_point(x as f32, y as f32)
}

/// The browser's device pixel ratio, never zero.
#[must_use]
pub fn pixel_ratio() -> f64 {
    let ratio = web_sys::window().map_or(1.0, |window| window.device_pixel_ratio());
    if ratio > 0.0 { ratio } else { 1.0 }
}

/// A parameter of the page's own address, as given.
fn page_parameter(name: &str) -> Option<String> {
    let search = web_sys::window()?.location().search().ok()?;
    search.trim_start_matches('?').split('&').find_map(|pair| {
        pair.strip_prefix(name)?
            .strip_prefix('=')
            .map(str::to_owned)
    })
}

/// The one window this page shows, when it was opened by a link to that
/// window (`?window=<id>`): no other windows, just that one and what hangs
/// off it, filling the desktop above the panel.
#[must_use]
pub fn solo_window() -> Option<u64> {
    thread_local! {
        static SOLO: Option<u64> = page_parameter("window").and_then(|id| id.parse().ok());
    }
    SOLO.with(|solo| *solo)
}

/// Whether this page is an automated viewer (`?viewer=agent`), which takes
/// the size the people looking at the desktop gave it rather than setting
/// its own while any of them is connected.
#[must_use]
pub fn agent_viewer() -> bool {
    thread_local! {
        static AGENT: bool = page_parameter("viewer").as_deref() == Some("agent");
    }
    AGENT.with(|agent| *agent)
}

thread_local! {
    /// Whether the server has a home page for this page to go back to.
    static HOME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The server said, with the session check, that its root is a home page (a
/// list of windows, behind a proxy): the panel offers the way there.
pub fn set_home() {
    HOME.with(|home| home.set(true));
}

#[must_use]
pub fn has_home() -> bool {
    HOME.with(std::cell::Cell::get)
}

/// Whether the browser asks for Russian, for the few words the shell has in
/// it.
#[must_use]
pub fn russian() -> bool {
    web_sys::window()
        .and_then(|window| window.navigator().language())
        .is_some_and(|language| language.starts_with("ru"))
}

/// The page for one window, keeping what else this page said about itself
/// (an agent stays an agent).
#[must_use]
pub fn window_page(id: u64) -> String {
    if agent_viewer() {
        format!("/?window={id}&viewer=agent")
    } else {
        format!("/?window={id}")
    }
}

/// Go to the page for window `id`.
pub fn go_to_window(id: u64) {
    if let Some(window) = web_sys::window() {
        let _ = window.location().set_href(&window_page(id));
    }
}

thread_local! {
    /// When a page for one window last started an application, so the window
    /// that application opens can take the page over.
    static LAUNCHED: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// How long after a launch a new window is taken for the one it opened.
const LAUNCH_WAIT_MS: f64 = 20_000.0;

/// A page for one window started an application.
pub fn note_launch() {
    if solo_window().is_some() {
        LAUNCHED.with(|at| at.set(Some(js_sys::Date::now())));
    }
}

/// Whether a window that has just appeared is the one this page's launch
/// opened: the first new one within [`LAUNCH_WAIT_MS`] of it. Asking answers
/// once.
#[must_use]
pub fn take_launched() -> bool {
    LAUNCHED.with(|at| {
        let fresh = at
            .get()
            .is_some_and(|t| js_sys::Date::now() - t < LAUNCH_WAIT_MS);
        at.set(None);
        fresh
    })
}

/// Where to go back to from a page for one window: the page's own `back`
/// parameter when that is a path on this site, else the page that linked
/// here if it is on this site, else the desktop.
#[must_use]
pub fn back_link() -> String {
    // A browser reads `\` as `/` and drops tabs and newlines in an address, so
    // `/\evil.example` is `//evil.example`, another site.
    let on_this_site = |path: &str| {
        path.starts_with('/')
            && !path.starts_with("//")
            && !path
                .chars()
                .any(|c| c == '\\' || c.is_control() || c.is_whitespace())
    };
    if let Some(back) = page_parameter("back")
        .map(|back| js_sys::decode_uri_component(&back).map_or(back, String::from))
        .filter(|back| on_this_site(back))
    {
        return back;
    }
    let origin = web_sys::window()
        .and_then(|window| window.location().origin().ok())
        .unwrap_or_default();
    web_sys::window()
        .and_then(|window| window.document())
        .map(|document| document.referrer())
        .and_then(|referrer| referrer.strip_prefix(&origin).map(str::to_owned))
        .filter(|path| on_this_site(path))
        .unwrap_or_else(|| String::from("/"))
}

/// The usable bounds of the desktop viewport in CSS pixels (width, height),
/// subtracting the panel height.
#[must_use]
pub fn desktop_bounds() -> (f64, f64) {
    let window = web_sys::window();
    let width = window
        .as_ref()
        .and_then(|w| w.inner_width().ok())
        .and_then(|v| v.as_f64())
        .unwrap_or(1920.0);
    let panel = window
        .as_ref()
        .and_then(web_sys::Window::document)
        .and_then(|document| document.query_selector("#webland-panel").ok().flatten())
        .map_or(40.0, |p| f64::from(p.client_height()));
    let height = window
        .as_ref()
        .and_then(|w| w.inner_height().ok())
        .and_then(|v| v.as_f64())
        .unwrap_or(1080.0)
        - panel;
    (width, height.max(200.0))
}

/// The shell's titlebar, in CSS pixels: `.titlebar` in `style.css`.
const TITLEBAR: f64 = 28.0;

/// The window frame's border on each side, in CSS pixels: `.window` in
/// `style.css`. A maximized window has none.
const BORDER: f64 = 1.0;

/// What a client may draw at, in device pixels, for its window to fill a box of
/// `width` by `height` CSS pixels.
///
/// The box is the window, chrome and all, so the shell's own share comes off
/// first: the titlebar, unless the client draws its own, and the border, unless
/// the window is maximized. Configuring the client at the whole box put the
/// bottom of every maximized or snapped window under the panel, a titlebar's
/// height of it.
#[must_use]
pub fn client_size(width: f64, height: f64, decorated: bool, bordered: bool) -> Size {
    let ratio = pixel_ratio();
    let border = if bordered { 2.0 * BORDER } else { 0.0 };
    let titlebar = if decorated { TITLEBAR } else { 0.0 };
    Size {
        width: whole_blocks(pixels((width - border) * ratio)),
        height: whole_blocks(pixels((height - border - titlebar) * ratio)),
    }
}

/// A window's whole box in CSS pixels, chrome included, from its client size
/// in device pixels.
#[must_use]
pub fn frame_size(width: u32, height: u32, decorated: bool) -> (f64, f64) {
    let ratio = pixel_ratio();
    let titlebar = if decorated { TITLEBAR } else { 0.0 };
    (
        f64::from(width) / ratio + 2.0 * BORDER,
        f64::from(height) / ratio + 2.0 * BORDER + titlebar,
    )
}

/// The corner that centres a box of `size` over `over` (x, y, width, height),
/// kept inside `bounds` so its titlebar can always be grabbed.
#[must_use]
pub fn centered(size: (f64, f64), over: (f64, f64, f64, f64), bounds: (f64, f64)) -> (i32, i32) {
    let (x, y, width, height) = over;
    let x = (x + (width - size.0) / 2.0).min(bounds.0 - size.0).max(0.0);
    let y = (y + (height - size.1) / 2.0)
        .min(bounds.1 - size.1)
        .max(0.0);
    (coord(x), coord(y))
}

/// Where a window that filled the screen goes when it stops being maximized:
/// two thirds of the desktop, centred. A corner in CSS pixels and a client size
/// in device pixels, as `WindowState::floating` holds them.
#[must_use]
pub fn restored_box(decorated: bool) -> (i32, i32, u32, u32) {
    let (width, height) = desktop_bounds();
    let size = client_size(width * 2.0 / 3.0, height * 2.0 / 3.0, decorated, true);
    let (frame_width, frame_height) = frame_size(size.width, size.height, decorated);
    (
        coord((width - frame_width) / 2.0),
        coord((height - frame_height) / 2.0),
        size.width,
        size.height,
    )
}

/// The whole desktop, everything the panel has not taken, as a client size.
#[must_use]
pub fn maximized_size(decorated: bool) -> Size {
    let (width, height) = desktop_bounds();
    client_size(width, height, decorated, false)
}

/// How wide and tall one H.264 macroblock is.
pub const MACROBLOCK: u32 = 16;

/// A size to ask a client to draw at, rounded down to whole macroblocks.
///
/// A picture that is not a multiple of 16 is coded at the next multiple up and
/// cropped back, and a decoder that paints the padding instead of honouring the
/// crop draws it as a bright green strip, which is what Firefox's hardware
/// decoder does. The compositor keeps the same rule on its side, so a client
/// that takes the size it is given produces no padding at all and loses
/// nothing; one that insists on its own size (a terminal, which rounds to
/// character cells) gives up the last few pixels of its edge instead.
#[must_use]
pub const fn whole_blocks(value: u32) -> u32 {
    if value < MACROBLOCK {
        // Smaller than a block: too small to encode, and the pixel codecs take
        // it exactly as it is.
        value
    } else {
        value & !(MACROBLOCK - 1)
    }
}

/// A window's corner during a drag: the pointer, less the grab offset, never
/// above the top of the screen; a titlebar dragged off it cannot be grabbed
/// again.
#[must_use]
pub fn drag_origin((cx, cy): (f64, f64), (dx, dy): (f64, f64)) -> (i32, i32) {
    (coord(cx - dx), coord(cy - dy).max(0))
}

/// The workspace button under a coordinate (x, y), if any.
#[must_use]
pub fn workspace_at(x: f64, y: f64) -> Option<u32> {
    let document = web_sys::window()?.document()?;
    element_at(&document, x, y)?
        .closest("[data-workspace]")
        .ok()
        .flatten()?
        .get_attribute("data-workspace")?
        .parse()
        .ok()
}

/// The smallest a window may be dragged, in device pixels. Small enough to be
/// no real limit, large enough that a window can never lose its own grip.
pub const MIN_SURFACE: f64 = 160.0;

/// Where a window can snap to.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SnapZone {
    Maximize,
    Left,
    Right,
}

/// Which edge or corner is being dragged during a resize.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ResizeDirection {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ResizeDirection {
    /// The CSS cursor keyword for dragging this edge or corner.
    #[must_use]
    pub fn cursor(self) -> &'static str {
        match self {
            Self::Top | Self::Bottom => "ns-resize",
            Self::Left | Self::Right => "ew-resize",
            Self::TopLeft | Self::BottomRight => "nwse-resize",
            Self::TopRight | Self::BottomLeft => "nesw-resize",
        }
    }
}

/// Where a resize began: the edge/corner grabbed, the pointer's coordinates,
/// and the window's origin and size at the moment the gesture started.
#[derive(Copy, Clone, Debug)]
pub struct ActiveResize {
    pub dir: ResizeDirection,
    pub from_x: f64,
    pub from_y: f64,
    pub orig_x: i32,
    pub orig_y: i32,
    pub orig_width: u32,
    pub orig_height: u32,
}

/// Where a move began: the pointer's offset into the titlebar, and the corner
/// the window started from: (dx, dy, `orig_x`, `orig_y`).
pub type Grab = (f64, f64, i32, i32);

#[cfg(test)]
mod tests {
    use super::centered;

    #[test]
    fn a_dialog_centres_over_its_parent_and_stays_on_screen() {
        let bounds = (1920.0, 1040.0);
        // Over a parent.
        assert_eq!(
            centered((400.0, 300.0), (100.0, 100.0, 800.0, 600.0), bounds),
            (300, 250)
        );
        // Over the desktop.
        assert_eq!(
            centered((400.0, 300.0), (0.0, 0.0, 1920.0, 1040.0), bounds),
            (760, 370)
        );
        // A parent near the corner does not push it off the edge.
        assert_eq!(
            centered((400.0, 300.0), (1800.0, 900.0, 400.0, 300.0), bounds),
            (1520, 740)
        );
        // Bigger than the screen: the titlebar stays reachable.
        assert_eq!(
            centered((3000.0, 2000.0), (0.0, 0.0, 1920.0, 1040.0), bounds),
            (0, 0)
        );
    }
}
