//! Crop & straighten in Develop.
//!
//! The image on screen is always the whole, uncropped render (GPU canvas or server
//! image); the crop is shown by placing it: the photo element is rotated by the
//! straighten angle about its center and clipped to the crop (or, in the crop tool,
//! shown whole under a movable crop box). So editing the crop never re-renders.
//!
//! Coordinates: the *frame* is the rotated photo's coordinate system, in photo pixels
//! (its origin and scale match the unrotated photo's; see
//! [`safelight_pipeline::geometry`]). A [`Framing`] maps frame pixels to screen pixels
//! inside the image box.

use leptos::prelude::*;
use safelight_pipeline::Crop;

/// Frame pixels → box pixels: `screen = frame * k + (ox, oy)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Framing {
    pub k: f64,
    pub ox: f64,
    pub oy: f64,
}

impl Framing {
    /// Fit the frame rectangle `view` (`[left, top, right, bottom]` fractions of the
    /// `photo` size) centered into a `bx × by` box.
    pub fn fit(boxed: (f64, f64), photo: (f64, f64), view: [f64; 4]) -> Framing {
        let (w, h) = photo;
        let (vw, vh) = (
            ((view[2] - view[0]) * w).max(1e-6),
            ((view[3] - view[1]) * h).max(1e-6),
        );
        let k = (boxed.0 / vw).min(boxed.1 / vh).max(1e-6);
        Framing {
            k,
            ox: (boxed.0 - vw * k) / 2.0 - view[0] * w * k,
            oy: (boxed.1 - vh * k) / 2.0 - view[1] * h * k,
        }
    }

    /// The screen rectangle `(left, top, width, height)` of frame fractions `r`.
    pub fn rect(&self, photo: (f64, f64), r: [f64; 4]) -> (f64, f64, f64, f64) {
        let (w, h) = photo;
        (
            self.ox + r[0] * w * self.k,
            self.oy + r[1] * h * self.k,
            (r[2] - r[0]) * w * self.k,
            (r[3] - r[1]) * h * self.k,
        )
    }

    /// A box point → its position in the crop's frame, in fractions of the photo.
    pub fn frame_at(&self, photo: (f64, f64), x: f64, y: f64) -> (f64, f64) {
        let (w, h) = photo;
        ((x - self.ox) / self.k / w, (y - self.oy) / self.k / h)
    }

    /// A box point → the photo position under it, in fractions of the photo (may be
    /// outside 0–1).
    pub fn photo_at(&self, photo: (f64, f64), crop: &Crop, x: f64, y: f64) -> (f64, f64) {
        let (w, h) = photo;
        let (fx, fy) = ((x - self.ox) / self.k, (y - self.oy) / self.k);
        let (px, py) = crop.photo_at(fx as f32, fy as f32, w as f32, h as f32);
        (px as f64 / w, py as f64 / h)
    }

    /// The inverse of [`Framing::photo_at`]: where a photo position (fractions) shows
    /// in the box.
    pub fn screen_at(&self, photo: (f64, f64), crop: &Crop, u: f64, v: f64) -> (f64, f64) {
        let (w, h) = photo;
        let (px, py) = (u * w, v * h);
        let (s, c) = (crop.angle as f64).to_radians().sin_cos();
        let (cx, cy) = (w / 2.0, h / 2.0);
        let (dx, dy) = (px - cx, py - cy);
        let (fx, fy) = (cx + c * dx - s * dy, cy + s * dx + c * dy);
        (self.ox + fx * self.k, self.oy + fy * self.k)
    }
}

pub fn edges(c: &Crop) -> [f64; 4] {
    [c.left as f64, c.top as f64, c.right as f64, c.bottom as f64]
}

/// The largest crop of pixel aspect `ratio` (width / height) on a `w × h` photo,
/// centered where `crop` is, at its angle.
pub fn with_aspect(crop: &Crop, ratio: f64, w: f64, h: f64) -> Crop {
    let (fw, fh) = if ratio >= w / h {
        (1.0, w / ratio / h)
    } else {
        (ratio * h / w, 1.0)
    };
    let (mx, my) = (
        (crop.left + crop.right) as f64 / 2.0,
        (crop.top + crop.bottom) as f64 / 2.0,
    );
    Crop {
        left: (mx - fw / 2.0) as f32,
        right: (mx + fw / 2.0) as f32,
        top: (my - fh / 2.0) as f32,
        bottom: (my + fh / 2.0) as f32,
        angle: crop.angle,
    }
    .constrained(w as f32, h as f32)
}

/// Smallest crop side, as a fraction of the photo.
const MIN_SIDE: f32 = 0.05;

/// Drag a crop handle (`n`, `se`, `move`...) by `(dx, dy)` fractions of the photo,
/// keeping pixel aspect `aspect` if set. `None` if the result would leave the photo.
pub fn drag(
    start: &Crop,
    handle: &str,
    dx: f32,
    dy: f32,
    aspect: Option<f64>,
    photo: (f64, f64),
) -> Option<Crop> {
    let (w, h) = (photo.0 as f32, photo.1 as f32);
    let mut c = *start;
    if handle == "move" {
        c.left += dx;
        c.right += dx;
        c.top += dy;
        c.bottom += dy;
        return c.inside(w, h).then_some(c);
    }
    if handle.contains('w') {
        c.left = (c.left + dx).min(c.right - MIN_SIDE);
    }
    if handle.contains('e') {
        c.right = (c.right + dx).max(c.left + MIN_SIDE);
    }
    if handle.contains('n') {
        c.top = (c.top + dy).min(c.bottom - MIN_SIDE);
    }
    if handle.contains('s') {
        c.bottom = (c.bottom + dy).max(c.top + MIN_SIDE);
    }
    if let Some(ratio) = aspect {
        // Height follows width (or width follows height for top/bottom edges),
        // anchored on the opposite side, or centered for a single edge.
        let ratio = ratio as f32;
        if handle == "n" || handle == "s" {
            let fw = (c.bottom - c.top) * h * ratio / w;
            let mx = (c.left + c.right) / 2.0;
            c.left = mx - fw / 2.0;
            c.right = mx + fw / 2.0;
        } else {
            let fh = (c.right - c.left) * w / ratio / h;
            if handle.contains('n') {
                c.top = c.bottom - fh;
            } else if handle.contains('s') {
                c.bottom = c.top + fh;
            } else {
                let my = (c.top + c.bottom) / 2.0;
                c.top = my - fh / 2.0;
                c.bottom = my + fh / 2.0;
            }
        }
    }
    c.inside(w, h).then_some(c)
}

/// The straighten angle that makes a line drawn at `line` degrees on the shown
/// (already turned by `current`) photo level, or plumb if it's nearer vertical;
/// within ±[`safelight_pipeline::geometry::MAX_ANGLE`].
pub fn level_angle(current: f32, line: f64) -> f32 {
    // Lines have no direction: fold into (−90, 90], then the nearer of level/plumb.
    let mut a = line % 180.0;
    if a <= -90.0 {
        a += 180.0;
    } else if a > 90.0 {
        a -= 180.0;
    }
    if a > 45.0 {
        a -= 90.0;
    } else if a < -45.0 {
        a += 90.0;
    }
    let max = safelight_pipeline::geometry::MAX_ANGLE;
    (current - a as f32).clamp(-max, max)
}

/// Shortest line that counts as drawn (CSS px).
const MIN_LINE: f64 = 12.0;

const HANDLES: [&str; 8] = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];

/// The crop box over the whole photo: drag inside to move it, handles to resize.
/// `on_change` gets every intermediate crop; `on_commit` the final one.
#[component]
pub fn CropOverlay(
    crop: Signal<Crop>,
    framing: Signal<Framing>,
    photo: Signal<(f64, f64)>,
    aspect: Signal<Option<f64>>,
    on_change: Callback<Crop>,
    on_commit: Callback<Crop>,
    /// A straighten line was drawn, at this angle (degrees clockwise from level).
    on_level: Callback<f64>,
) -> impl IntoView {
    // (handle, pointer start, crop at start)
    let drag_state = StoredValue::new(None::<(String, (f64, f64), Crop)>);
    // A straighten line being drawn: from, to (layer px).
    let line = RwSignal::new(None::<((f64, f64), (f64, f64))>);
    let root = NodeRef::<leptos::html::Div>::new();
    let layer_point = move |ev: &web_sys::PointerEvent| {
        let r = root.get_untracked()?.get_bounding_client_rect();
        Some((
            ev.client_x() as f64 - r.left(),
            ev.client_y() as f64 - r.top(),
        ))
    };
    let on_down = move |ev: web_sys::PointerEvent| {
        let handle = ev
            .target()
            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
            .and_then(|el| el.get_attribute("data-handle"));
        if let Some(el) = root.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        // Off the crop box (or with Alt): draw a line to straighten along.
        let Some(handle) = handle.filter(|_| !ev.alt_key()) else {
            ev.prevent_default();
            ev.stop_propagation();
            if let Some(p) = layer_point(&ev) {
                line.set(Some((p, p)));
            }
            return;
        };
        ev.prevent_default();
        ev.stop_propagation();
        drag_state.set_value(Some((
            handle,
            (ev.client_x() as f64, ev.client_y() as f64),
            crop.get_untracked(),
        )));
    };
    let current = move |ev: &web_sys::PointerEvent| {
        let (handle, (x0, y0), start) = drag_state.get_value()?;
        let f = framing.get_untracked();
        let (w, h) = photo.get_untracked();
        let dx = ((ev.client_x() as f64 - x0) / (f.k * w)) as f32;
        let dy = ((ev.client_y() as f64 - y0) / (f.k * h)) as f32;
        drag(&start, &handle, dx, dy, aspect.get_untracked(), (w, h))
    };
    let on_move = move |ev: web_sys::PointerEvent| {
        if line.with_untracked(Option::is_some) {
            ev.stop_propagation();
            if let Some(p) = layer_point(&ev) {
                line.update(|l| {
                    if let Some((_, to)) = l {
                        *to = p;
                    }
                });
            }
            return;
        }
        if drag_state.with_value(Option::is_some) {
            ev.stop_propagation();
            if let Some(c) = current(&ev) {
                on_change.run(c);
            }
        }
    };
    let on_up = move |ev: web_sys::PointerEvent| {
        if let Some((from, _)) = line.get_untracked() {
            ev.stop_propagation();
            line.set(None);
            let to = layer_point(&ev).unwrap_or(from);
            let (dx, dy) = (to.0 - from.0, to.1 - from.1);
            if dx.hypot(dy) >= MIN_LINE {
                on_level.run(dy.atan2(dx).to_degrees());
            }
            return;
        }
        if drag_state.with_value(Option::is_none) {
            return;
        }
        ev.stop_propagation();
        let last = current(&ev);
        drag_state.set_value(None);
        on_commit.run(last.unwrap_or_else(|| crop.get_untracked()));
    };
    let on_cancel = move |_: web_sys::PointerEvent| {
        line.set(None);
        drag_state.set_value(None);
    };
    let style = move || {
        let (l, t, w, h) = framing.get().rect(photo.get(), edges(&crop.get()));
        format!("left:{l}px;top:{t}px;width:{w}px;height:{h}px")
    };
    view! {
        <div class="crop-layer" node_ref=root
            on:pointerdown=on_down on:pointermove=on_move on:pointerup=on_up
            on:pointercancel=on_cancel
            on:click=|ev| ev.stop_propagation()>
            {move || line.get().map(|((x1, y1), (x2, y2))| view! {
                <svg class="straighten-line">
                    <line x1=x1 y1=y1 x2=x2 y2=y2 />
                </svg>
            })}
            <div class="crop-box" style=style data-handle="move">
                <div class="crop-thirds" data-handle="move"></div>
                {HANDLES.iter().map(|h| view! {
                    <div class=format!("crop-handle {h}") data-handle=*h></div>
                }).collect_view()}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_fits_and_inverts() {
        // 400×200 photo in a 200×200 box: scale ½, centered vertically.
        let f = Framing::fit((200.0, 200.0), (400.0, 200.0), [0.0, 0.0, 1.0, 1.0]);
        assert!((f.k - 0.5).abs() < 1e-12 && f.ox.abs() < 1e-9 && (f.oy - 50.0).abs() < 1e-9);
        // Fitting the right half fills the box width with it.
        let f = Framing::fit((200.0, 200.0), (400.0, 200.0), [0.5, 0.0, 1.0, 1.0]);
        assert!((f.k - 1.0).abs() < 1e-12);
        assert!((f.ox + 200.0).abs() < 1e-9, "the left half is off-screen");
        let (l, _, w, _) = f.rect((400.0, 200.0), [0.5, 0.0, 1.0, 1.0]);
        assert!(l.abs() < 1e-9 && (w - 200.0).abs() < 1e-9);
        let (u, v) = f.photo_at((400.0, 200.0), &Crop::FULL, 100.0, 100.0);
        assert!((u - 0.75).abs() < 1e-9 && (v - 0.5).abs() < 1e-9);
    }

    #[test]
    fn aspect_and_drags_stay_on_the_photo() {
        let photo = (300.0, 200.0);
        let square = with_aspect(&Crop::FULL, 1.0, photo.0, photo.1);
        let (pw, ph) = (
            (square.right - square.left) * 300.0,
            (square.bottom - square.top) * 200.0,
        );
        assert!(
            (pw - ph).abs() < 0.5 && (ph - 200.0).abs() < 0.5,
            "{pw}×{ph}"
        );
        // Moving past the edge is refused; moving inside is fine.
        assert!(drag(&square, "move", 0.5, 0.0, None, photo).is_none());
        let moved = drag(&square, "move", 0.1, 0.0, None, photo).unwrap();
        assert!((moved.left - square.left - 0.1).abs() < 1e-6);
        // A locked corner drag keeps the pixel aspect.
        let c = drag(&square, "se", -0.2, 0.0, Some(1.0), photo).unwrap();
        let (cw, ch) = ((c.right - c.left) * 300.0, (c.bottom - c.top) * 200.0);
        assert!((cw - ch).abs() < 0.5, "{cw}×{ch}");
        assert_eq!((c.left, c.top), (square.left, square.top), "anchored at nw");
        // Free edge drag changes one side only.
        let e = drag(&Crop::FULL, "w", 0.2, 0.0, None, photo).unwrap();
        assert_eq!((e.left, e.right, e.top), (0.2, 1.0, 0.0));
    }

    #[test]
    fn a_drawn_line_becomes_level_or_plumb() {
        // A horizon drawn 3° clockwise on an unturned photo: turn back 3°.
        assert!((level_angle(0.0, 3.0) + 3.0).abs() < 1e-5);
        // Drawn right to left, same line.
        assert!((level_angle(0.0, 183.0) + 3.0).abs() < 1e-5);
        assert!((level_angle(0.0, -177.0) + 3.0).abs() < 1e-5);
        // A wall leaning 2° right at the top (turned clockwise), drawn either way:
        // turn 2° back.
        assert!((level_angle(0.0, -88.0) + 2.0).abs() < 1e-5);
        assert!((level_angle(0.0, 92.0) + 2.0).abs() < 1e-5);
        // On an already-turned photo it adds up, within the limit.
        assert!((level_angle(5.0, 1.5) - 3.5).abs() < 1e-5);
        assert_eq!(level_angle(44.0, -10.0), 45.0);
    }
}
