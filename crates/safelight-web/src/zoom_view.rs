//! 100% zoom in Develop: the part of the photo under the viewport at full resolution
//! (one image pixel per device pixel). Drag to pan; click without dragging to go back
//! to the whole photo.
//!
//! With the GPU in use, the server sends the visible region as a proxy tile (scene-
//! linear, like the whole-photo proxy) and edits redraw it on the GPU, every frame, with
//! the whole photo's tone guide so it matches the fitted view. Otherwise (or if a tile
//! fails) the server renders the region as a JPEG on every change.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use safelight_protocol::{DevelopInfo, DevelopSettings, region_url};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::develop_view::{Loader, OnLoad};
use crate::gpu::{self, CanvasRenderer};

type Shared = Option<Rc<RefCell<CanvasRenderer>>>;

/// A region `(x, y, w, h)` (fractions of the photo) and its clamped center.
type Region = ((f64, f64, f64, f64), (f64, f64));

/// The viewport-sized region around `center`, kept inside the photo.
fn region_for(center: (f64, f64), view: (f64, f64), full: (f64, f64)) -> Region {
    let axis = |c: f64, view_px: f64, full_px: f64| {
        let span = (view_px / full_px).min(1.0);
        let c = c.clamp(span / 2.0, 1.0 - span / 2.0);
        (c - span / 2.0, span, c)
    };
    let (x, w, cx) = axis(center.0, view.0, full.0);
    let (y, h, cy) = axis(center.1, view.1, full.1);
    ((x, y, w, h), (cx, cy))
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
    // Region of the image currently shown, and how far it's dragged (CSS px).
    let shown_region = RwSignal::new(None::<(f64, f64, f64, f64)>);
    let offset = RwSignal::new((0.0, 0.0));
    let drag_start = StoredValue::new(None::<(f64, f64)>);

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
        let (region, _) = region_for(center, (cw * dpr, ch * dpr), full);
        let on_load: OnLoad = Rc::new(move |_| {
            if !use_gpu() {
                shown_region.set(Some(region));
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
        let (region, _) = region_for(center, (cw * dpr, ch * dpr), full);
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
                    shown_region.set(Some(region));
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

    // Where the shown region sits in the viewport (CSS px).
    let placement = move || {
        let (region, full) = (shown_region.get()?, full_size()?);
        let (cw, ch) = view_size();
        let dpr = device_pixel_ratio();
        let (w, h) = (region.2 * full.0 / dpr, region.3 * full.1 / dpr);
        let (dx, dy) = offset.get();
        Some(((cw - w) / 2.0 + dx, (ch - h) / 2.0 + dy, w, h))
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
            zoom.set(None); // a click: back to the whole photo
            return;
        }
        let (Some(center), Some(full)) = (zoom.get_untracked(), full_size()) else {
            return;
        };
        let dpr = device_pixel_ratio();
        let (cw, ch) = view_size();
        let (_, center) = region_for(center, (cw * dpr, ch * dpr), full);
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
            <canvas node_ref=canvas_ref
                class:hidden=move || !(use_gpu() && tile.with(Option::is_some))
                style=move || placement()
                    .map(|(l, t, w, h)| format!("left:{l}px;top:{t}px;width:{w}px;height:{h}px"))
                    .unwrap_or_default()></canvas>
            {move || {
                let src = shown.get();
                placement().filter(|_| !src.is_empty() && !use_gpu()).map(|(l, t, w, h)| view! {
                    <img src=src alt="" draggable="false"
                        style=format!("left:{l}px;top:{t}px;width:{w}px;height:{h}px") />
                })
            }}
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
        let ((x, y, w, h), c) = region_for((0.5, 0.5), (1000.0, 500.0), (4000.0, 3000.0));
        assert_eq!((w, h), (0.25, 500.0 / 3000.0));
        assert!((x - 0.375).abs() < 1e-9 && (y - (0.5 - h / 2.0)).abs() < 1e-9);
        assert_eq!(c, (0.5, 0.5));
        // Near a corner, the region slides in instead of leaving the photo.
        let ((x, y, _, _), c) = region_for((0.0, 1.0), (1000.0, 500.0), (4000.0, 3000.0));
        assert!(x == 0.0 && (y + h - 1.0).abs() < 1e-12);
        assert!((c.0 - 0.125).abs() < 1e-12 && (c.1 - (1.0 - h / 2.0)).abs() < 1e-12);
        // A photo smaller than the viewport is shown whole.
        let ((x, y, w, h), _) = region_for((0.9, 0.1), (5000.0, 5000.0), (4000.0, 3000.0));
        assert_eq!((x, y, w, h), (0.0, 0.0, 1.0, 1.0));
    }
}
