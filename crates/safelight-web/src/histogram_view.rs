//! The Develop histogram: drawing it, and computing it from a server-rendered image
//! (on the GPU path it comes from the compute shader instead).

use leptos::prelude::*;
use safelight_pipeline::histogram::Histogram;
use wasm_bindgen::JsCast;

const WIDTH: f64 = 256.0;
const HEIGHT: f64 = 96.0;
/// Clipping warnings light up above this fraction of pixels.
const CLIP_WARNING: f32 = 0.0005;
/// Long edge to sample server-rendered images at.
const SAMPLE_EDGE: u32 = 1280;

/// Histogram of a loaded (same-origin) image of the whole photo, via a scratch 2D
/// canvas, counting what `crop` keeps.
pub fn from_image(
    img: &web_sys::HtmlImageElement,
    crop: &safelight_pipeline::Crop,
) -> Option<Histogram> {
    let (w, h) = (img.natural_width(), img.natural_height());
    if w == 0 || h == 0 {
        return None;
    }
    let scale = (SAMPLE_EDGE as f64 / w.max(h) as f64).min(1.0);
    let (cw, ch) = (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    );
    let canvas: web_sys::HtmlCanvasElement = web_sys::window()?
        .document()?
        .create_element("canvas")
        .ok()?
        .dyn_into()
        .ok()?;
    canvas.set_width(cw);
    canvas.set_height(ch);
    let ctx: web_sys::CanvasRenderingContext2d = canvas.get_context("2d").ok()??.dyn_into().ok()?;
    ctx.draw_image_with_html_image_element_and_dw_and_dh(img, 0.0, 0.0, cw as f64, ch as f64)
        .ok()?;
    let data = ctx
        .get_image_data(0.0, 0.0, cw as f64, ch as f64)
        .ok()?
        .data();
    let (w, h) = (cw as f32, ch as f32);
    Some(Histogram::from_pixels_where(
        &data,
        cw as usize,
        ch as usize,
        4,
        1,
        |x, y| crop.keeps(x as f32 + 0.5, y as f32 + 0.5, w, h),
    ))
}

fn draw(canvas: &web_sys::HtmlCanvasElement, hist: Option<&Histogram>) {
    let Some(ctx) = canvas
        .get_context("2d")
        .ok()
        .flatten()
        .and_then(|c| c.dyn_into::<web_sys::CanvasRenderingContext2d>().ok())
    else {
        return;
    };
    ctx.set_global_composite_operation("source-over").ok();
    ctx.set_fill_style_str("#161616");
    ctx.fill_rect(0.0, 0.0, WIDTH, HEIGHT);
    let Some(h) = hist else { return };
    // Scale to the tallest bin away from the ends: pure black/white spikes would
    // flatten everything else (they're shown by the clipping warnings instead).
    let peak = [&h.red, &h.green, &h.blue]
        .iter()
        .flat_map(|c| c[1..255].iter())
        .copied()
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    // Additive channels: overlaps read as gray/white like a camera histogram.
    ctx.set_global_composite_operation("lighter").ok();
    for (bins, color) in [
        (&h.red, "rgb(190, 55, 55)"),
        (&h.green, "rgb(55, 165, 65)"),
        (&h.blue, "rgb(60, 90, 215)"),
    ] {
        ctx.begin_path();
        ctx.move_to(0.0, HEIGHT);
        for (i, v) in bins.iter().enumerate() {
            let y = HEIGHT - (*v as f64 / peak).min(1.0) * (HEIGHT - 2.0);
            ctx.line_to(i as f64 + 0.5, y);
        }
        ctx.line_to(WIDTH, HEIGHT);
        ctx.close_path();
        ctx.set_fill_style_str(color);
        ctx.fill();
    }
    ctx.set_global_composite_operation("source-over").ok();
}

#[component]
pub fn HistogramView(histogram: RwSignal<Option<Histogram>>) -> impl IntoView {
    let canvas_ref = NodeRef::<leptos::html::Canvas>::new();
    Effect::new(move |_| {
        let hist = histogram.get();
        if let Some(canvas) = canvas_ref.get() {
            draw(&canvas, hist.as_ref());
        }
    });
    let clipped = move || histogram.with(|h| h.as_ref().map(Histogram::clipped));
    let warning = move |which: usize| {
        move || {
            clipped().is_some_and(|c| {
                let v = if which == 0 { c.0 } else { c.1 };
                v > CLIP_WARNING
            })
        }
    };
    let title = move |which: usize, what: &'static str| {
        move || match clipped() {
            Some(c) => {
                let v = if which == 0 { c.0 } else { c.1 };
                format!("{what} clipped: {:.2}% of pixels", v * 100.0)
            }
            None => String::new(),
        }
    };
    view! {
        <div class="histogram">
            <canvas node_ref=canvas_ref width=WIDTH height=HEIGHT></canvas>
            <span class="clip low" class:lit=warning(0) title=title(0, "Shadows")></span>
            <span class="clip high" class:lit=warning(1) title=title(1, "Highlights")></span>
        </div>
    }
}
