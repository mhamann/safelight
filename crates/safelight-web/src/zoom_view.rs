//! 100% zoom in Develop: the part of the photo under the viewport at full resolution
//! (one image pixel per device pixel). Drag to pan; click without dragging to go back
//! to the whole photo.
//!
//! The view follows the crop: its center is in the crop's (rotated) frame and stays
//! inside the crop. The photo region under the rotated viewport is fetched upright and
//! shown turned by the straighten angle, clipped to the crop.
//!
//! With the GPU in use, the server sends the visible region as a proxy tile (scene-
//! linear, like the whole-photo proxy) and edits redraw it on the GPU, every frame, with
//! the whole photo's tone guide so it matches the fitted view. Otherwise (or if a tile
//! fails) the server renders the region as a JPEG on every change.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use safelight_pipeline::Crop;
use safelight_protocol::{DevelopInfo, DevelopSettings, region_url};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::develop_view::{Loader, OnLoad};
use crate::gpu::{self, CanvasRenderer};

type Shared = Option<Rc<RefCell<CanvasRenderer>>>;

/// A region `(x, y, w, h)` (fractions of the photo) and the view's clamped center
/// (fractions, in the crop's frame).
type Region = ((f64, f64, f64, f64), (f64, f64));

/// What the 100% view of a box (CSS px) shows in its middle when asked for `center`.
pub fn shown_center(
    center: (f64, f64),
    boxed: (f64, f64),
    full: (f64, f64),
    crop: &Crop,
) -> (f64, f64) {
    let dpr = device_pixel_ratio();
    region_for(center, (boxed.0 * dpr, boxed.1 * dpr), full, crop).1
}

/// The view (`view` device px) around `center` (frame fractions) of a `full`-pixel
/// photo, kept inside the crop: the upright photo region covering it (fractions) and
/// the clamped center.
fn region_for(center: (f64, f64), view: (f64, f64), full: (f64, f64), crop: &Crop) -> Region {
    let (w, h) = full;
    // Along one axis, the center keeps the view inside the crop's [lo, hi] (pixels);
    // a crop narrower than the view is centered.
    let axis = |c: f64, lo: f64, hi: f64, span: f64| {
        if hi - lo <= span {
            (lo + hi) / 2.0
        } else {
            c.clamp(lo + span / 2.0, hi - span / 2.0)
        }
    };
    let cx = axis(
        center.0 * w,
        crop.left as f64 * w,
        crop.right as f64 * w,
        view.0,
    );
    let cy = axis(
        center.1 * h,
        crop.top as f64 * h,
        crop.bottom as f64 * h,
        view.1,
    );
    // The view's corners, back in the upright photo.
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let (px, py) = crop.photo_at(
            (cx + dx * view.0 / 2.0) as f32,
            (cy + dy * view.1 / 2.0) as f32,
            w as f32,
            h as f32,
        );
        x0 = x0.min(px as f64);
        y0 = y0.min(py as f64);
        x1 = x1.max(px as f64);
        y1 = y1.max(py as f64);
    }
    let (x0, y0) = (x0.floor().clamp(0.0, w), y0.floor().clamp(0.0, h));
    let (x1, y1) = (x1.ceil().clamp(x0 + 1.0, w), y1.ceil().clamp(y0 + 1.0, h));
    (
        (x0 / w, y0 / h, (x1 - x0) / w, (y1 - y0) / h),
        (cx / w, cy / h),
    )
}

/// Where things go in the viewport (CSS px): the crop's clip box, and inside it the
/// region's image with its rotation origin (relative to the image).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    clip: (f64, f64, f64, f64),
    image: (f64, f64, f64, f64),
    origin: (f64, f64),
    angle: f32,
}

/// Lay out `region` shown around `center` (both from [`region_for`]) in a `view`
/// (CSS px) at `dpr`, dragged by `offset`.
fn place(
    region: (f64, f64, f64, f64),
    center: (f64, f64),
    full: (f64, f64),
    crop: &Crop,
    view: (f64, f64),
    dpr: f64,
    offset: (f64, f64),
) -> Placement {
    let (w, h) = full;
    // Frame pixels → viewport CSS px.
    let screen = |fx: f64, fy: f64| {
        (
            (fx - center.0 * w) / dpr + view.0 / 2.0 + offset.0,
            (fy - center.1 * h) / dpr + view.1 / 2.0 + offset.1,
        )
    };
    let (cl, ct) = screen(crop.left as f64 * w, crop.top as f64 * h);
    let clip = (
        cl,
        ct,
        (crop.right - crop.left) as f64 * w / dpr,
        (crop.bottom - crop.top) as f64 * h / dpr,
    );
    // Upright, the region sits where it would with no rotation; it then turns about
    // the photo's center (which the rotation leaves in place).
    let (il, it) = screen(region.0 * w, region.1 * h);
    Placement {
        clip,
        image: (il - cl, it - ct, region.2 * w / dpr, region.3 * h / dpr),
        origin: (
            (w / 2.0 - region.0 * w) / dpr,
            (h / 2.0 - region.1 * h) / dpr,
        ),
        angle: crop.angle,
    }
}

fn device_pixel_ratio() -> f64 {
    web_sys::window().map_or(1.0, |w| w.device_pixel_ratio())
}

#[component]
pub fn ZoomView(
    info: RwSignal<Option<DevelopInfo>>,
    /// Center of the view (fractions of the photo), or `None` when not zoomed.
    zoom: RwSignal<Option<(f64, f64)>>,
    /// What to render (the edit, or the default look for "before").
    render_settings: Memo<DevelopSettings>,
    /// The crop the view stays inside.
    #[prop(into)]
    crop: Signal<Crop>,
    /// The fitted view's GPU renderer (its tone guide is the whole photo's), and
    /// whether it's showing this photo.
    main: StoredValue<Shared, LocalStorage>,
    gpu_ready: Signal<bool>,
) -> impl IntoView {
    let container = NodeRef::<leptos::html::Div>::new();
    let canvas_ref = NodeRef::<leptos::html::Canvas>::new();
    let tile_renderer: StoredValue<Shared, LocalStorage> = StoredValue::new_local(None);
    // The region whose tile is on the GPU (None: server rendering).
    let tile = RwSignal::new(None::<(f64, f64, f64, f64)>);
    // A tile failed for this zoom: render on the server until zoom closes.
    let tile_failed = RwSignal::new(false);
    let tile_ticket = StoredValue::new(0u32);
    let frame_pending = StoredValue::new_local(Rc::new(Cell::new(false)));
    let use_gpu = move || gpu_ready.get() && !tile_failed.get();
    let loader = StoredValue::new_local(Loader::default());
    let shown = RwSignal::new(String::new());
    // Region of the image currently shown (with the center it was fetched for), and
    // how far it's dragged (CSS px).
    let shown_region = RwSignal::new(None::<Region>);
    let offset = RwSignal::new((0.0, 0.0));
    let drag_start = StoredValue::new(None::<(f64, f64)>);

    // (Followed: turning the device or opening the tray changes it.)
    let boxed = crate::util::observe_size(container);
    let view_size = move || {
        container
            .get_untracked()
            .map(|el| (el.client_width() as f64, el.client_height() as f64))
            .unwrap_or((0.0, 0.0))
    };
    let full_size = move || {
        info.with_untracked(|i| {
            i.as_ref()
                .map(|d| (d.full_width as f64, d.full_height as f64))
        })
    };

    // Server: render whatever is under the viewport whenever the view or the edit
    // changes.
    Effect::new(move |_| {
        boxed.track();
        let Some(center) = zoom.get() else {
            shown.set(String::new());
            shown_region.set(None);
            tile.set(None);
            tile_failed.set(false);
            return;
        };
        let settings = render_settings.get();
        if use_gpu() {
            return;
        }
        let Some(id) = info.with(|i| i.as_ref().map(|d| d.id)) else {
            return;
        };
        let (Some(full), (cw, ch)) = (full_size(), view_size()) else {
            return;
        };
        if cw <= 0.0 {
            return;
        }
        let dpr = device_pixel_ratio();
        let view = region_for(center, (cw * dpr, ch * dpr), full, &crop.get());
        let region = view.0;
        let on_load: OnLoad = Rc::new(move |_| {
            if !use_gpu() {
                shown_region.set(Some(view));
                offset.set((0.0, 0.0));
            }
        });
        loader.with_value(|l| l.request(region_url(id, region, &settings), shown, on_load));
    });

    // GPU: draw the tile with the current settings (on the next animation frame,
    // coalescing every change before it).
    let draw_tile = move || {
        let pending = frame_pending.get_value();
        if pending.replace(true) {
            return;
        }
        let cb = Closure::once_into_js(move || {
            pending.set(false);
            let (Some(renderer), Some(settings)) = (
                tile_renderer.try_get_value().flatten(),
                render_settings.try_get_untracked(),
            ) else {
                return;
            };
            if let Err(e) = renderer.borrow().draw(&settings) {
                web_sys::console::warn_1(&format!("zoom tile draw failed: {e}").into());
                tile_failed.set(true);
            }
        });
        if let Some(w) = web_sys::window() {
            let _ = w.request_animation_frame(cb.unchecked_ref());
        }
    };
    // The GPU was taken away: its tile went with it. (The fitted view gets a new one;
    // the server renders this until then.)
    Effect::new(move |before: Option<u32>| {
        let n = gpu::lost().get();
        if before.is_some_and(|b| b != n) {
            tile_renderer.set_value(None);
            tile.set(None);
        }
        n
    });
    let detections = crate::detect::changed();
    Effect::new(move |_| {
        render_settings.track();
        detections.track();
        if tile.get().is_some() && use_gpu() {
            draw_tile();
        }
    });

    // GPU: fetch the tile under the viewport whenever the view moves, or lens
    // corrections change the pixels (latest wins).
    let lens_on = Memo::new(move |_| render_settings.with(|s| s.lens_correction));
    // Tiles come with spot removal baked in: refetch when spots change.
    let spots_now = Memo::new(move |_| render_settings.with(|s| s.spots.clone()));
    Effect::new(move |_| {
        let lens = lens_on.get();
        let spots = spots_now.get();
        boxed.track();
        let Some(center) = zoom.get() else { return };
        if !use_gpu() {
            return;
        }
        let Some(id) = info.with(|i| i.as_ref().map(|d| d.id)) else {
            return;
        };
        let (Some(full), (cw, ch)) = (full_size(), view_size()) else {
            return;
        };
        if cw <= 0.0 {
            return;
        }
        let dpr = device_pixel_ratio();
        let view = region_for(center, (cw * dpr, ch * dpr), full, &crop.get());
        let region = view.0;
        let ticket = tile_ticket.get_value().wrapping_add(1);
        tile_ticket.set_value(ticket);
        leptos::task::spawn_local(async move {
            let current = move || tile_ticket.try_get_value() == Some(ticket);
            let renderer = match tile_renderer.try_get_value().flatten() {
                Some(r) => r,
                None => {
                    let Some(el) = canvas_ref.get_untracked() else {
                        return;
                    };
                    match CanvasRenderer::new(el).await {
                        Ok(r) => {
                            let r = Rc::new(RefCell::new(r));
                            tile_renderer.set_value(Some(r.clone()));
                            r
                        }
                        Err(e) => {
                            web_sys::console::warn_1(
                                &format!("zoom on the GPU unavailable: {e}").into(),
                            );
                            tile_failed.set(true);
                            return;
                        }
                    }
                }
            };
            let started = js_sys::Date::now();
            let loaded = gpu::load_region_proxy(id, region, lens, &spots).await;
            if !current() {
                return;
            }
            let whole = main
                .try_get_value()
                .flatten()
                .filter(|m| m.borrow().photo() == Some(id));
            let guide = whole.as_ref().and_then(|m| m.borrow().guide().cloned());
            let profile = whole.as_ref().and_then(|m| m.borrow().profile());
            match (loaded, guide) {
                (Ok(mut t), Some(guide)) => {
                    // The tile renders with the whole photo's profile too.
                    t.info.color.profile = profile;
                    web_sys::console::log_1(
                        &format!(
                            "zoom tile {}×{} ready in {:.0} ms",
                            t.info.width,
                            t.info.height,
                            js_sys::Date::now() - started
                        )
                        .into(),
                    );
                    let (x, y, w, h) = region;
                    let rect = [x as f32, y as f32, (x + w) as f32, (y + h) as f32];
                    renderer.borrow_mut().load_region(t, guide, rect);
                    tile.set(Some(region));
                    shown_region.set(Some(view));
                    offset.set((0.0, 0.0));
                    draw_tile();
                }
                (Err(e), _) => {
                    web_sys::console::warn_1(
                        &format!("zoom tile failed, rendering on the server: {e}").into(),
                    );
                    tile_failed.set(true);
                }
                (_, None) => tile_failed.set(true),
            }
        });
    });

    // Where the shown region sits in the viewport.
    let placement = move || {
        let ((region, center), full) = (shown_region.get()?, full_size()?);
        Some(place(
            region,
            center,
            full,
            &crop.get(),
            view_size(),
            device_pixel_ratio(),
            offset.get(),
        ))
    };
    let image_style = move || {
        placement()
            .map(|p| {
                let (l, t, w, h) = p.image;
                format!(
                    "left:{l}px;top:{t}px;width:{w}px;height:{h}px;\
                     transform-origin:{}px {}px;transform:rotate({}deg)",
                    p.origin.0, p.origin.1, p.angle
                )
            })
            .unwrap_or_default()
    };
    let clip_style = move || {
        placement()
            .map(|p| {
                let (l, t, w, h) = p.clip;
                format!("left:{l}px;top:{t}px;width:{w}px;height:{h}px")
            })
            .unwrap_or_default()
    };

    let on_down = move |ev: web_sys::PointerEvent| {
        drag_start.set_value(Some((ev.client_x() as f64, ev.client_y() as f64)));
        if let Some(el) = container.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
    };
    let on_move = move |ev: web_sys::PointerEvent| {
        if let Some((x0, y0)) = drag_start.get_value() {
            offset.set((ev.client_x() as f64 - x0, ev.client_y() as f64 - y0));
        }
    };
    let on_up = move |ev: web_sys::PointerEvent| {
        let Some((x0, y0)) = drag_start.get_value() else {
            return;
        };
        drag_start.set_value(None);
        let (dx, dy) = (ev.client_x() as f64 - x0, ev.client_y() as f64 - y0);
        if dx.abs() < 3.0 && dy.abs() < 3.0 {
            // A click: back to the whole photo. (By touch it takes a double tap.)
            if ev.pointer_type() == "mouse" {
                zoom.set(None);
            }
            return;
        }
        let (Some(center), Some(full)) = (zoom.get_untracked(), full_size()) else {
            return;
        };
        let dpr = device_pixel_ratio();
        let (cw, ch) = view_size();
        let (_, center) = region_for(center, (cw * dpr, ch * dpr), full, &crop.get_untracked());
        // The new image arrives under the dragged one; `offset` resets when it does.
        zoom.set(Some((
            center.0 - dx * dpr / full.0,
            center.1 - dy * dpr / full.1,
        )));
    };

    view! {
        <div class="zoom-view" node_ref=container
            on:pointerdown=on_down on:pointermove=on_move on:pointerup=on_up
            on:pointercancel=move |_| { drag_start.set_value(None); offset.set((0.0, 0.0)); }>
            <div class="zoom-clip" style=clip_style>
                <canvas node_ref=canvas_ref
                    class:hidden=move || !(use_gpu() && tile.with(Option::is_some))
                    style=image_style></canvas>
                {move || {
                    let src = shown.get();
                    (!src.is_empty() && !use_gpu() && placement().is_some()).then(|| view! {
                        <img src=src alt="" draggable="false" style=image_style />
                    })
                }}
            </div>
            <Show when=move || shown_region.with(Option::is_none)>
                <div class="develop-loading">"Loading 100%…"</div>
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_stay_inside_the_photo() {
        // 1000×500 viewport on a 4000×3000 photo.
        let full = Crop::FULL;
        let ((x, y, w, h), c) = region_for((0.5, 0.5), (1000.0, 500.0), (4000.0, 3000.0), &full);
        assert_eq!((w, h), (0.25, 500.0 / 3000.0));
        assert!((x - 0.375).abs() < 1e-9 && (y - (0.5 - h / 2.0)).abs() < 1e-9);
        assert_eq!(c, (0.5, 0.5));
        // Near a corner, the region slides in instead of leaving the photo.
        let ((x, y, _, _), c) = region_for((0.0, 1.0), (1000.0, 500.0), (4000.0, 3000.0), &full);
        assert!(x == 0.0 && (y + h - 1.0).abs() < 1e-12);
        assert!((c.0 - 0.125).abs() < 1e-12 && (c.1 - (1.0 - h / 2.0)).abs() < 1e-12);
        // A photo smaller than the viewport is shown whole.
        let ((x, y, w, h), _) = region_for((0.9, 0.1), (5000.0, 5000.0), (4000.0, 3000.0), &full);
        assert_eq!((x, y, w, h), (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn the_view_stays_in_the_crop_and_follows_its_rotation() {
        let full = (4000.0, 3000.0);
        let crop = Crop {
            left: 0.25,
            top: 0.25,
            right: 0.75,
            bottom: 0.75,
            angle: 10.0,
        };
        // Asked for a corner of the photo: the view is pushed into the crop.
        let ((x, y, w, h), c) = region_for((0.0, 0.0), (1000.0, 500.0), full, &crop);
        assert!((c.0 - (0.25 + 500.0 / 4000.0)).abs() < 1e-9, "{c:?}");
        assert!((c.1 - (0.25 + 250.0 / 3000.0)).abs() < 1e-9, "{c:?}");
        // The upright region covers the turned view: bigger than it.
        assert!(w * 4000.0 > 1000.0 && h * 3000.0 > 500.0, "{w} {h}");
        assert!(x >= 0.0 && y >= 0.0 && x + w <= 1.0 && y + h <= 1.0);
        // The view's center is where the crop's frame puts it: the photo point under
        // the viewport's center lands there after rotation.
        let p = place(
            (x, y, w, h),
            c,
            full,
            &crop,
            (1000.0, 500.0),
            1.0,
            (0.0, 0.0),
        );
        // The crop's corner is in the view's top-left corner.
        assert!(
            p.clip.0.abs() < 1e-6 && p.clip.1.abs() < 1e-6,
            "{:?}",
            p.clip
        );
        assert_eq!((p.clip.2, p.clip.3), (2000.0, 1500.0));
        // Turning the image about `origin` maps the photo point under the view's
        // center onto the view's center.
        let (px, py) = crop.photo_at((c.0 * 4000.0) as f32, (c.1 * 3000.0) as f32, 4000.0, 3000.0);
        let (ix, iy) = (px as f64 - x * 4000.0, py as f64 - y * 3000.0); // in the image
        let (s, co) = 10f64.to_radians().sin_cos();
        let (dx, dy) = (ix - p.origin.0, iy - p.origin.1);
        let (rx, ry) = (p.origin.0 + co * dx - s * dy, p.origin.1 + s * dx + co * dy);
        let (sx, sy) = (p.clip.0 + p.image.0 + rx, p.clip.1 + p.image.1 + ry);
        assert!(
            (sx - 500.0).abs() < 1e-3 && (sy - 250.0).abs() < 1e-3,
            "{sx} {sy}"
        );
    }
}
