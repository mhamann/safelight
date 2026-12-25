//! One photo on a touch screen: swipe to the next or previous (the photo follows the
//! finger), pinch or double-tap to zoom, tap to hide the bars, swipe down to go back to
//! the grid. The photo keeps the whole screen; the bars lie over it.

use std::rc::Rc;

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_protocol::{GRID_EDGE, LOUPE_EDGE, preview_url};
use wasm_bindgen::JsCast;

use crate::gestures::{self, Actions, Swipe, ViewShift};
use crate::shell::{CullBar, PhotoBar};
use crate::state::{App, View};
use crate::touch_slider::Listeners;

/// What a double tap zooms to.
const CLOSE_UP: f64 = 2.5;
/// A swipe goes on past this much of the width, or this fast (px/ms).
const COMMIT: f64 = 0.25;
const FLICK: f64 = 0.45;
/// A downward swipe closes the photo past this many px.
const CLOSE: f64 = 90.0;

/// Which way a swipe that ended there goes: 1 to the next photo, -1 to the previous.
fn step(dx: f64, vx: f64, width: f64) -> isize {
    let flick = vx.abs() > FLICK && vx.signum() == dx.signum() && dx.abs() > 24.0;
    match (dx.abs() > width * COMMIT || flick, dx < 0.0) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => -1,
    }
}

#[component]
pub fn TouchLoupe(app: App) -> impl IntoView {
    let root = NodeRef::<leptos::html::Div>::new();
    let view_shift = RwSignal::new(ViewShift::FIT);
    // How far a swipe has moved the photo.
    let drag = RwSignal::new((0.0_f64, 0.0_f64));
    // Following a finger (no easing), or easing back or on to the next.
    let following = RwSignal::new(false);

    // Another photo: as a whole.
    Effect::new(move |_| {
        app.focus.track();
        view_shift.set(ViewShift::FIT);
    });

    let actions = move || {
        let mut a = Actions::new(view_shift);
        a.content = Rc::new(move |(bw, bh)| {
            let (w, h) = app
                .focused_item()
                .filter(|i| i.width > 0 && i.height > 0)
                .map_or((3.0, 2.0), |i| (i.width as f64, i.height as f64));
            let k = (bw / w).min(bh / h);
            (w * k, h * k)
        });
        a.tool = Rc::new(|t| {
            t.closest("video, .touch-bar, .cull-bar")
                .ok()
                .flatten()
                .is_some()
        });
        a.tap = Rc::new(move |_| app.chrome.update(|c| *c = !*c));
        a.double_tap = Rc::new(move |at| {
            following.set(false);
            view_shift.update(|v| {
                *v = if v.zoomed() {
                    ViewShift::FIT
                } else {
                    ViewShift::FIT.pinched(CLOSE_UP, at, (0.0, 0.0), gestures::MAX_SCALE)
                }
            });
            // (Within its edges.)
            if let Some(el) = root.get_untracked() {
                let b = (el.client_width() as f64, el.client_height() as f64);
                let (w, h) = app
                    .focused_item()
                    .filter(|i| i.width > 0 && i.height > 0)
                    .map_or(b, |i| {
                        let (w, h) = (i.width as f64, i.height as f64);
                        let k = (b.0 / w).min(b.1 / h);
                        (w * k, h * k)
                    });
                view_shift.update(|v| *v = v.settled(b, (w, h)));
            }
        });
        a.pinch = Rc::new(move |_| following.set(true));
        a.swipe = Rc::new(move |s| match s {
            Swipe::Moved(dx, dy) => {
                following.set(true);
                // One way or the other, whichever it is more.
                drag.set(if dx.abs() >= dy.abs() {
                    (dx, 0.0)
                } else {
                    (0.0, dy.max(0.0))
                });
            }
            Swipe::Ended { d: (dx, dy), v } => {
                following.set(false);
                drag.set((0.0, 0.0));
                let width = root
                    .get_untracked()
                    .map_or(400.0, |el| el.client_width() as f64);
                if dx.abs() >= dy.abs() {
                    match step(dx, v.0, width) {
                        0 => {}
                        n => app.move_focus(n),
                    }
                } else if dy > CLOSE || (v.1 > FLICK && dy > 40.0) {
                    app.view.set(View::Grid);
                }
            }
            Swipe::Cancelled => {
                following.set(false);
                drag.set((0.0, 0.0));
            }
        });
        a
    };
    let listeners = StoredValue::new_local(Listeners::new());
    Effect::new(move |_| {
        if let Some(el) = root.get() {
            let el: web_sys::Element = el.unchecked_into();
            listeners.set_value(gestures::install(&el, actions()));
        }
    });

    // The photo and its neighbors, side by side.
    let shown = Memo::new(move |_| {
        let at = app.focus.get();
        app.items.with(|items| {
            let Some(at) = at else { return Vec::new() };
            (at.saturating_sub(1)..=at + 1)
                .filter_map(|i| items.get(i).map(|it| (i, it.id)))
                .collect::<Vec<(usize, PhotoId)>>()
        })
    });

    view! {
        <div class="touch-loupe" class:bare=move || !app.chrome.get()>
            <div class="loupe-stage" node_ref=root class:following=move || following.get()>
                <For each=move || shown.get() key=|(_, id)| *id children=move |(index, id)| {
                    let at = Memo::new(move |_| {
                        // (Its place can change under it: a sort, a new photo.)
                        shown.with(|s| s.iter().find(|(_, i)| *i == id).map_or(index, |(n, _)| *n))
                    });
                    let current = move || app.focus.get() == Some(at.get());
                    let style = move || {
                        let place = at.get() as f64 - app.focus.get().unwrap_or(0) as f64;
                        let (dx, dy) = drag.get();
                        let v = view_shift.get();
                        if current() {
                            format!(
                                "transform:translate3d({}px,{}px,0) scale({})",
                                dx + v.x, dy + v.y, v.scale
                            )
                        } else {
                            format!("transform:translate3d(calc({}% + {dx}px),0,0)", place * 100.0)
                        }
                    };
                    view! {
                        <div class="loupe-slide" class:current=current style=style
                            aria-hidden=move || (!current()).to_string()>
                            <Slide app=app id=id />
                        </div>
                    }
                } />
            </div>
            <PhotoBar app=app />
            <CullBar app=app />
        </div>
    }
}

#[component]
fn Slide(app: App, id: PhotoId) -> impl IntoView {
    let item = Memo::new(move |_| {
        app.items.with(|v| {
            v.iter()
                .find(|i| i.id == id)
                .map(|i| (i.preview_rev, i.duration.is_some()))
        })
    });
    move || {
        item.get().map(|(rev, video)| {
            let small = preview_url(id, GRID_EDGE, rev);
            let large = preview_url(id, LOUPE_EDGE, rev);
            if video {
                return view! {
                    <video src=format!("/video/{id}") poster=large controls playsinline preload="metadata"></video>
                }
                .into_any();
            }
            let loaded = RwSignal::new(false);
            view! {
                <div class="loupe-frame" style:background-image=format!("url(\"{small}\")")>
                    <img src=large class:loaded=move || loaded.get()
                        on:load=move |_| loaded.set(true) draggable="false" alt="" />
                </div>
            }
            .into_any()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swipes_go_on_when_far_or_fast_enough() {
        assert_eq!(step(-120.0, 0.0, 390.0), 1);
        assert_eq!(step(120.0, 0.0, 390.0), -1);
        assert_eq!(step(-60.0, 0.0, 390.0), 0, "a slow short one goes back");
        assert_eq!(step(-60.0, -0.8, 390.0), 1, "a flick");
        assert_eq!(step(-60.0, 0.8, 390.0), 0, "flicked back: stay");
        assert_eq!(step(-10.0, -2.0, 390.0), 0);
    }
}
