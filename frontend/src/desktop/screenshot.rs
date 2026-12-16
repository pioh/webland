//! The answer to grim: the desktop as this browser shows it.
//!
//! The compositor never sees the screen, only one surface at a time, so when a
//! client asks it for one it asks here, and this draws it: the wallpaper, then
//! every window on show, bottom to top, each with a plain bar where the shell's
//! titlebar is. The panel is not part of the output and is left out, and so is
//! any overlay; slurp's selection is gone by the time grim looks anyway.
//!
//! Limitation: the titlebar is a fill and the title, without its buttons, borders
//! or shadows, since a page cannot draw its own DOM into a canvas. Draw the
//! buttons too if a screenshot ever needs to look exactly like the screen.

use std::rc::Rc;

use leptos::prelude::GetUntracked;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{CanvasRenderingContext2d, Document, Element, HtmlCanvasElement, HtmlImageElement};
use webland_protocol::{ClientMessage, deflate, encode};

use crate::protocol::WebSocketTransport;
use crate::scene::{Scene, pixel_ratio};

use super::shell::screen_size;

/// The stylesheet's background under its gradients, for a desktop with no
/// wallpaper.
const BACKGROUND: &str = "#0d0d11";

/// Draw the desktop and send it to the compositor.
pub fn answer(scene: &Scene, transport: Rc<WebSocketTransport>) {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let Some((canvas, ctx)) = canvas(&document) else {
        return;
    };
    let Some(url) = scene.wallpaper.get_untracked() else {
        finish(&document, &canvas, &ctx, None, &transport);
        return;
    };
    // A wallpaper is decoded on its own schedule, so the rest waits for it; one
    // that fails to load leaves the plain background, rather than no answer.
    let Ok(image) = HtmlImageElement::new() else {
        return;
    };
    let done = {
        let image = image.clone();
        Closure::once_into_js(move |event: web_sys::Event| {
            let loaded = event.type_() == "load";
            finish(
                &document,
                &canvas,
                &ctx,
                loaded.then_some(&image),
                &transport,
            );
        })
    };
    image.set_onload(Some(done.unchecked_ref()));
    image.set_onerror(Some(done.unchecked_ref()));
    image.set_src(&url);
}

fn canvas(document: &Document) -> Option<(HtmlCanvasElement, CanvasRenderingContext2d)> {
    let size = screen_size();
    let canvas: HtmlCanvasElement = document.create_element("canvas").ok()?.dyn_into().ok()?;
    canvas.set_width(size.width);
    canvas.set_height(size.height);
    let ctx = canvas.get_context("2d").ok()??.dyn_into().ok()?;
    Some((canvas, ctx))
}

fn finish(
    document: &Document,
    canvas: &HtmlCanvasElement,
    ctx: &CanvasRenderingContext2d,
    wallpaper: Option<&HtmlImageElement>,
    transport: &WebSocketTransport,
) {
    let (width, height) = (canvas.width(), canvas.height());
    ctx.set_fill_style_str(BACKGROUND);
    ctx.fill_rect(0.0, 0.0, f64::from(width), f64::from(height));
    if let Some(image) = wallpaper {
        cover(ctx, image);
    }
    for window in windows(document) {
        draw_window(ctx, &window);
    }
    let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) else {
        return;
    };
    let Ok(pixels) = ctx.get_image_data(0, 0, w, h) else {
        return;
    };
    if let Ok(frame) = encode(&ClientMessage::Screenshot {
        width,
        height,
        pixels: deflate(&pixels.data()),
    }) {
        transport.send(&frame);
    }
}

/// The wallpaper as the stylesheet lays it: `cover`, centred on the viewport.
fn cover(ctx: &CanvasRenderingContext2d, image: &HtmlImageElement) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let ratio = pixel_ratio();
    let css = |value: Result<wasm_bindgen::JsValue, _>| {
        value.ok().and_then(|v| v.as_f64()).unwrap_or(0.0) * ratio
    };
    let (view_w, view_h) = (css(window.inner_width()), css(window.inner_height()));
    let (image_w, image_h) = (
        f64::from(image.natural_width()),
        f64::from(image.natural_height()),
    );
    if image_w <= 0.0 || image_h <= 0.0 {
        return;
    }
    let scale = (view_w / image_w).max(view_h / image_h);
    let (w, h) = (image_w * scale, image_h * scale);
    let _ = ctx.draw_image_with_html_image_element_and_dw_and_dh(
        image,
        (view_w - w) / 2.0,
        (view_h - h) / 2.0,
        w,
        h,
    );
}

/// Every window frame on show, popups included, overlays not, bottom first.
fn windows(document: &Document) -> Vec<Element> {
    let mut shown = Vec::new();
    let Ok(frames) = document.query_selector_all(".window:not(.overlay)") else {
        return shown;
    };
    for index in 0..frames.length() {
        if let Some(frame) = frames.item(index).and_then(|node| node.dyn_into::<Element>().ok())
            // Another workspace, or minimized: `display: none`, so no box.
            && frame.get_bounding_client_rect().width() > 0.0
        {
            shown.push(frame);
        }
    }
    let z = |frame: &Element| {
        frame
            .dyn_ref::<web_sys::HtmlElement>()
            .and_then(|frame| frame.style().get_property_value("z-index").ok())
            .and_then(|z| z.parse::<i64>().ok())
            .unwrap_or(0)
    };
    shown.sort_by_key(z);
    shown
}

/// One window: the titlebar's strip, if it has one, then its canvas, clipped
/// to the window the way its `.surface` box clips it on screen.
fn draw_window(ctx: &CanvasRenderingContext2d, frame: &Element) {
    let ratio = pixel_ratio();
    let (Ok(Some(surface)), Ok(Some(canvas))) = (
        frame.query_selector(".surface"),
        frame.query_selector("canvas[data-surface]"),
    ) else {
        return;
    };
    let Ok(canvas) = canvas.dyn_into::<HtmlCanvasElement>() else {
        return;
    };
    let outer = frame.get_bounding_client_rect();
    let inner = surface.get_bounding_client_rect();
    let bar = inner.top() - outer.top();
    if bar > 0.0 {
        let active = frame.class_list().contains("active");
        ctx.set_fill_style_str(if active { "#232838" } else { "#191920" });
        ctx.fill_rect(
            outer.left() * ratio,
            outer.top() * ratio,
            outer.width() * ratio,
            bar * ratio,
        );
        if let Ok(Some(title)) = frame.query_selector(".title")
            && let Some(text) = title.text_content()
        {
            ctx.set_fill_style_str(if active { "#f0f0f5" } else { "#82828e" });
            ctx.set_font(&format!("500 {}px system-ui, sans-serif", 12.8 * ratio));
            ctx.set_text_baseline("middle");
            let _ = ctx.fill_text_with_max_width(
                &text,
                (outer.left() + 12.0) * ratio,
                (outer.top() + bar / 2.0) * ratio,
                (outer.width() - 100.0).max(0.0) * ratio,
            );
        }
    }
    let shown = canvas.get_bounding_client_rect();
    ctx.save();
    ctx.begin_path();
    ctx.rect(
        inner.left() * ratio,
        inner.top() * ratio,
        inner.width() * ratio,
        inner.height() * ratio,
    );
    ctx.clip();
    let _ = ctx.draw_image_with_html_canvas_element_and_dw_and_dh(
        &canvas,
        shown.left() * ratio,
        shown.top() * ratio,
        shown.width() * ratio,
        shown.height() * ratio,
    );
    ctx.restore();
}
