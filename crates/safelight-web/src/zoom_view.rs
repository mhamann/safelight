//! 100% zoom in Develop: the part of the photo under the viewport, rendered by the
//! server at full resolution (one image pixel per device pixel). Drag to pan; click
//! without dragging to go back to the whole photo. Edits re-render the visible region.

use std::rc::Rc;

use leptos::prelude::*;
use safelight_protocol::{DevelopInfo, DevelopSettings, region_url};

use crate::develop_view::{Loader, OnLoad};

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
) -> impl IntoView {
    let container = NodeRef::<leptos::html::Div>::new();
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

    // Render whatever is under the viewport whenever the view or the edit changes.
    Effect::new(move |_| {
        let Some(center) = zoom.get() else {
            shown.set(String::new());
            shown_region.set(None);
            return;
        };
        let settings = render_settings.get();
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
            shown_region.set(Some(region));
            offset.set((0.0, 0.0));
        });
        loader.with_value(|l| l.request(region_url(id, region, &settings), shown, on_load));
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
            {move || {
                let src = shown.get();
                placement().filter(|_| !src.is_empty()).map(|(l, t, w, h)| view! {
                    <img src=src alt="" draggable="false"
                        style=format!("left:{l}px;top:{t}px;width:{w}px;height:{h}px") />
                })
            }}
            <Show when=move || shown.with(String::is_empty)>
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
