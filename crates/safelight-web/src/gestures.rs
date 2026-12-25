//! Fingers on a photo: pinch to zoom, two fingers to pan, and what one finger does,
//! which is the view's (swipe, pan, tap, hold) or a tool's (crop, masks, repairs).
//!
//! The rules, for the photo view and Develop alike:
//! - Two fingers always zoom and pan. A second finger landing while a tool's stroke is
//!   under way calls the stroke off: it was the start of a pinch.
//! - Once fingers have pinched, nothing counts until all are lifted (no jump, no stray
//!   tap or dab from the last one).
//! - One finger pans when zoomed in and otherwise swipes; under 10 px it's a tap, twice
//!   in a row a double tap, held still a hold.
//! - While a pen draws, touches are the hand holding it: ignored.
//! - Touches starting right at a side edge are left to the system (Safari's back swipe).
//!
//! A mouse isn't handled here at all.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, PointerEvent};

use crate::touch_slider::{Listener, Listeners, SLOP};

pub const MAX_SCALE: f64 = 6.0;
const TAP_MS: f64 = 350.0;
/// A second tap within this long (and this near) makes a double tap.
const DOUBLE_MS: f64 = 300.0;
const DOUBLE_PX: f64 = 36.0;
const HOLD_MS: i32 = 320;
/// Touches starting this near a side edge belong to the system.
const EDGE: f64 = 28.0;

/// How a photo is magnified: `scale` about the middle of its box, then moved.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewShift {
    pub scale: f64,
    pub x: f64,
    pub y: f64,
}

impl Default for ViewShift {
    fn default() -> Self {
        Self::FIT
    }
}

impl ViewShift {
    pub const FIT: ViewShift = ViewShift {
        scale: 1.0,
        x: 0.0,
        y: 0.0,
    };

    pub fn zoomed(&self) -> bool {
        self.scale > 1.02
    }

    /// Scaled by `factor` keeping the point `at` (from the middle of the box) in place,
    /// then moved by `by`.
    pub fn pinched(self, factor: f64, at: (f64, f64), by: (f64, f64), max: f64) -> Self {
        let scale = (self.scale * factor).clamp(0.5, max);
        let f = scale / self.scale;
        ViewShift {
            scale,
            x: at.0 - (at.0 - self.x) * f + by.0,
            y: at.1 - (at.1 - self.y) * f + by.1,
        }
    }

    /// Kept so the photo (`content` when fitted) covers the box where it can, and is
    /// centered where it can't; back to fitted when it's smaller than that.
    pub fn settled(self, boxed: (f64, f64), content: (f64, f64)) -> Self {
        if !self.zoomed() {
            return Self::FIT;
        }
        let axis = |v: f64, b: f64, c: f64| {
            let room = ((c * self.scale - b) / 2.0).max(0.0);
            v.clamp(-room, room)
        };
        ViewShift {
            scale: self.scale,
            x: axis(self.x, boxed.0, content.0),
            y: axis(self.y, boxed.1, content.1),
        }
    }
}

/// What a finger moving across a fitted photo does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Swipe {
    /// Still moving: this far.
    Moved(f64, f64),
    /// Let go after `(dx, dy)`, at `(vx, vy)` px/ms.
    Ended {
        d: (f64, f64),
        v: (f64, f64),
    },
    Cancelled,
}

type Do<A> = Rc<dyn Fn(A)>;
type Fit = Rc<dyn Fn((f64, f64)) -> (f64, f64)>;

/// What the view does with gestures. Points are from the middle of the box.
#[derive(Clone)]
pub struct Actions {
    pub view: RwSignal<ViewShift>,
    /// The photo's size when fitted, in a box of the given size.
    pub content: Fit,
    pub max_scale: Rc<dyn Fn() -> f64>,
    /// Whether one finger landing here belongs to what's there (a tool's overlay, the
    /// 100% view, a video): then only two are ours.
    pub tool: Rc<dyn Fn(&Element) -> bool>,
    /// A tool's stroke may have begun, or has ended.
    pub stroke: Do<bool>,
    /// The stroke turned out to be a pinch: undo what it did.
    pub stroke_cancelled: Do<()>,
    pub tap: Do<()>,
    pub double_tap: Do<(f64, f64)>,
    pub hold: Do<bool>,
    pub swipe: Do<Swipe>,
    /// A pinch began.
    pub pinch: Do<()>,
}

impl Actions {
    pub fn new(view: RwSignal<ViewShift>) -> Self {
        Self {
            view,
            content: Rc::new(|b| b),
            max_scale: Rc::new(|| MAX_SCALE),
            tool: Rc::new(|_| false),
            stroke: Rc::new(|_| {}),
            stroke_cancelled: Rc::new(|_| {}),
            tap: Rc::new(|_| {}),
            double_tap: Rc::new(|_| {}),
            hold: Rc::new(|_| {}),
            swipe: Rc::new(|_| {}),
            pinch: Rc::new(|_| {}),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Idle,
    /// One finger down, not yet moved far.
    Undecided,
    Panning,
    Swiping,
    Holding,
    /// One finger, handed to a tool.
    Tool,
    Pinching,
    /// Over: waiting for every finger to lift.
    Spent,
}

struct State {
    mode: Mode,
    /// The pen that's down, and the touches ignored meanwhile (until they lift).
    pen: Option<i32>,
    palms: Vec<i32>,
    /// What the finger is on takes drags, but taps there are the view's (the 100% view).
    taps_through: bool,
    /// The view this is for is still there.
    alive: bool,
    /// Fingers down: id, where now.
    points: Vec<(i32, f64, f64)>,
    start: (f64, f64),
    started: f64,
    last: (f64, f64, f64),
    velocity: (f64, f64),
    last_tap: Option<(f64, f64, f64)>,
    ticket: u32,
}

fn now() -> f64 {
    js_sys::Date::now()
}

fn set_timeout(ms: i32, f: impl FnOnce() + 'static) {
    crate::util::set_timeout(ms, f);
}

/// The middle of, and distance between, the first two points.
fn span(points: &[(i32, f64, f64)]) -> ((f64, f64), f64) {
    let (a, b) = (points[0], points[1]);
    (
        ((a.1 + b.1) / 2.0, (a.2 + b.2) / 2.0),
        ((a.1 - b.1).powi(2) + (a.2 - b.2).powi(2)).sqrt().max(1.0),
    )
}

/// Handle touches in `el` for as long as the result is kept.
pub fn install(el: &Element, act: Actions) -> Listeners {
    let state = Rc::new(RefCell::new(State {
        mode: Mode::Idle,
        pen: None,
        palms: Vec::new(),
        taps_through: false,
        alive: true,
        points: Vec::new(),
        start: (0.0, 0.0),
        started: 0.0,
        last: (0.0, 0.0, 0.0),
        velocity: (0.0, 0.0),
        last_tap: None,
        ticket: 0,
    }));
    let mut listeners = Listeners::new();
    // Captured: before the tools on the photo see the event, so a pinch can be kept
    // from them.
    let mut on = |name: &'static str, f: Box<dyn Fn(PointerEvent)>| {
        listeners.push(Box::new(Listener::new(el, name, true, f)));
    };

    // Client coordinates from the middle of the box.
    let from_middle = {
        let el = el.clone();
        move |x: f64, y: f64| {
            let r = el.get_bounding_client_rect();
            (
                x - r.left() - r.width() / 2.0,
                y - r.top() - r.height() / 2.0,
            )
        }
    };
    let box_size = {
        let el = el.clone();
        move || (el.client_width() as f64, el.client_height() as f64)
    };
    let settle = {
        let (act, box_size) = (act.clone(), box_size.clone());
        move || {
            let b = box_size();
            let content = (act.content)(b);
            let settled = act.view.get_untracked().settled(b, content);
            if settled != act.view.get_untracked() {
                act.view.set(settled);
            }
        }
    };

    let (s, a, root) = (state.clone(), act.clone(), el.clone());
    on(
        "pointerdown",
        Box::new(move |ev| {
            if ev.pointer_type() == "mouse" || !ev.is_trusted() {
                return;
            }
            let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
            let pen = ev.pointer_type() == "pen";
            if !pen && s.borrow().pen.is_some() {
                s.borrow_mut().palms.push(ev.pointer_id());
                ev.stop_propagation();
                ev.prevent_default();
                return;
            }
            let (count, was) = {
                let mut s = s.borrow_mut();
                if pen {
                    s.pen = Some(ev.pointer_id());
                }
                s.palms.retain(|id| *id != ev.pointer_id());
                if ev.is_primary() {
                    // (A finger whose end we never heard of isn't there any more.)
                    s.points.clear();
                    s.mode = Mode::Idle;
                }
                s.points.push((ev.pointer_id(), x, y));
                (s.points.len(), s.mode)
            };
            if count == 1 {
                let width = web_sys::window()
                    .and_then(|w| w.inner_width().ok()?.as_f64())
                    .unwrap_or(f64::MAX);
                let target: Option<Element> = ev.target().and_then(|t| t.dyn_into().ok());
                let tool = target.as_ref().is_some_and(|t| (a.tool)(t));
                if !tool && (x < EDGE || x > width - EDGE) {
                    s.borrow_mut().mode = Mode::Spent;
                    return;
                }
                let ticket = {
                    let mut s = s.borrow_mut();
                    s.mode = if tool { Mode::Tool } else { Mode::Undecided };
                    s.start = (x, y);
                    s.started = now();
                    s.last = (x, y, now());
                    s.velocity = (0.0, 0.0);
                    s.ticket = s.ticket.wrapping_add(1);
                    s.taps_through = target
                        .as_ref()
                        .is_some_and(|t| t.closest(".zoom-view").ok().flatten().is_some());
                    s.ticket
                };
                if tool {
                    (a.stroke)(true);
                    return;
                }
                let (s2, a2) = (s.clone(), a.clone());
                set_timeout(HOLD_MS, move || {
                    let held = {
                        let mut s = s2.borrow_mut();
                        let held = s.alive && s.ticket == ticket && s.mode == Mode::Undecided;
                        if held {
                            s.mode = Mode::Holding;
                        }
                        held
                    };
                    if held {
                        (a2.hold)(true);
                    }
                });
                return;
            }
            // A second finger (or more).
            ev.stop_propagation();
            ev.prevent_default();
            // (Not once a gesture is over: every finger lifts first.)
            if count == 2 && was != Mode::Spent {
                {
                    let mut s = s.borrow_mut();
                    s.mode = Mode::Pinching;
                    s.last_tap = None;
                }
                match was {
                    Mode::Tool => {
                        // End the tool's drag, then undo what it had done.
                        cancel_strokes(&root);
                        (a.stroke_cancelled)(());
                        (a.stroke)(false);
                    }
                    Mode::Holding => (a.hold)(false),
                    Mode::Swiping => (a.swipe)(Swipe::Cancelled),
                    _ => {}
                }
                (a.pinch)(());
            }
        }),
    );

    let (s, a, mid) = (state.clone(), act.clone(), from_middle.clone());
    on(
        "pointermove",
        Box::new(move |ev| {
            let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
            let mut st = s.borrow_mut();
            if st.palms.contains(&ev.pointer_id()) {
                ev.stop_propagation();
                return;
            }
            let Some(i) = st.points.iter().position(|p| p.0 == ev.pointer_id()) else {
                return;
            };
            if st.mode == Mode::Tool {
                st.points[i] = (ev.pointer_id(), x, y);
                return;
            }
            if matches!(st.mode, Mode::Pinching | Mode::Spent) {
                ev.stop_propagation();
            }
            ev.prevent_default();
            match st.mode {
                Mode::Pinching if i < 2 => {
                    let (from, before) = span(&st.points);
                    st.points[i] = (ev.pointer_id(), x, y);
                    let (to, after) = span(&st.points);
                    drop(st);
                    let by = (to.0 - from.0, to.1 - from.1);
                    let at = mid(from.0, from.1);
                    let max = (a.max_scale)();
                    a.view
                        .update(|v| *v = v.pinched(after / before, at, by, max));
                }
                Mode::Undecided | Mode::Panning | Mode::Swiping => {
                    let (px, py, pt) = st.last;
                    let t = now();
                    let (dx, dy) = (x - st.start.0, y - st.start.1);
                    if st.mode == Mode::Undecided {
                        if dx.abs() < SLOP && dy.abs() < SLOP {
                            return;
                        }
                        st.mode = if a.view.get_untracked().zoomed() {
                            Mode::Panning
                        } else {
                            Mode::Swiping
                        };
                    }
                    let dt = (t - pt).max(1.0);
                    // (Smoothed: single events are jumpy.)
                    st.velocity = (
                        st.velocity.0 * 0.6 + (x - px) / dt * 0.4,
                        st.velocity.1 * 0.6 + (y - py) / dt * 0.4,
                    );
                    st.last = (x, y, t);
                    st.points[i] = (ev.pointer_id(), x, y);
                    let mode = st.mode;
                    drop(st);
                    if mode == Mode::Panning {
                        a.view.update(|v| {
                            v.x += x - px;
                            v.y += y - py;
                        });
                    } else {
                        (a.swipe)(Swipe::Moved(dx, dy));
                    }
                }
                _ => {}
            }
        }),
    );

    // One tap, or the second of two.
    let tapped = {
        let (s, a, mid) = (state.clone(), act.clone(), from_middle.clone());
        Rc::new(move |x: f64, y: f64| {
            let t = now();
            let last = s.borrow_mut().last_tap.take();
            if last.is_some_and(|(lx, ly, lt)| {
                t - lt < DOUBLE_MS && (x - lx).abs() < DOUBLE_PX && (y - ly).abs() < DOUBLE_PX
            }) {
                (a.double_tap)(mid(x, y));
                return;
            }
            s.borrow_mut().last_tap = Some((x, y, t));
            let (s, a) = (s.clone(), a.clone());
            // A single tap counts once no second one can follow.
            set_timeout(DOUBLE_MS as i32, move || {
                let single = {
                    let mut s = s.borrow_mut();
                    let single = s.alive && s.last_tap == Some((x, y, t));
                    if single {
                        s.last_tap = None;
                    }
                    single && s.points.is_empty()
                };
                if single {
                    (a.tap)(());
                }
            });
        })
    };

    // (On the window too: a finger can lift off the photo, or after what it was
    // dragging is gone.)
    let window = web_sys::window();
    let mut window_listeners = Listeners::new();
    for (name, cancelled, outside) in [
        ("pointerup", false, false),
        ("pointercancel", true, false),
        ("pointerup", false, true),
        ("pointercancel", true, true),
    ] {
        let (s, a, settle, tapped) = (state.clone(), act.clone(), settle.clone(), tapped.clone());
        let ended: Box<dyn Fn(PointerEvent)> = Box::new(move |ev| {
            if !ev.is_trusted() {
                return;
            }
            {
                let mut s = s.borrow_mut();
                let n = s.palms.len();
                s.palms.retain(|id| *id != ev.pointer_id());
                if s.palms.len() != n {
                    ev.stop_propagation();
                    return;
                }
            }
            let (mode, left, start, started, last, velocity, through) = {
                let mut s = s.borrow_mut();
                if s.pen == Some(ev.pointer_id()) {
                    s.pen = None;
                }
                let Some(at) = s.points.iter().position(|p| p.0 == ev.pointer_id()) else {
                    return;
                };
                s.points.remove(at);
                let left = s.points.len();
                let mode = s.mode;
                if mode == Mode::Pinching && at >= 2 {
                    // (A finger that wasn't one of the two.)
                    ev.stop_propagation();
                    return;
                }
                s.mode = if left == 0 { Mode::Idle } else { Mode::Spent };
                (
                    mode,
                    left,
                    s.start,
                    s.started,
                    s.last,
                    s.velocity,
                    s.taps_through,
                )
            };
            let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
            match mode {
                Mode::Pinching | Mode::Spent => {
                    ev.stop_propagation();
                    ev.prevent_default();
                    if left == 0 || mode == Mode::Pinching {
                        settle();
                    }
                }
                Mode::Tool => {
                    if cancelled {
                        (a.stroke_cancelled)(());
                    }
                    // After the tool has had this event too.
                    let (done, s) = (a.stroke.clone(), s.clone());
                    set_timeout(0, move || {
                        if s.borrow().alive {
                            done(false);
                        }
                    });
                    let still = (x - start.0).abs() < SLOP && (y - start.1).abs() < SLOP;
                    if through && still && !cancelled && now() - started < TAP_MS {
                        tapped(x, y);
                    }
                }
                Mode::Holding => (a.hold)(false),
                Mode::Panning => settle(),
                Mode::Swiping if cancelled => (a.swipe)(Swipe::Cancelled),
                Mode::Swiping => {
                    // A pause before letting go isn't a flick.
                    let still = now() - last.2 > 80.0;
                    (a.swipe)(Swipe::Ended {
                        d: (x - start.0, y - start.1),
                        v: if still { (0.0, 0.0) } else { velocity },
                    });
                }
                Mode::Undecided if !cancelled && now() - started < TAP_MS => tapped(x, y),
                _ => {}
            }
        });
        if !outside {
            on(name, ended);
        } else if let Some(w) = &window {
            window_listeners.push(Box::new(Listener::new(w, name, false, ended)));
        }
    }
    listeners.extend(window_listeners);
    listeners.push(Box::new(Gone {
        state: state.clone(),
        hold: act.hold.clone(),
    }));

    // Safari's own page pinch (it ignores `touch-action` there), and scrolling of
    // anything around the photo.
    for name in ["gesturestart", "gesturechange"] {
        listeners.push(Box::new(Listener::new(
            el,
            name,
            false,
            Box::new(|ev: web_sys::Event| {
                if ev.cancelable() {
                    ev.prevent_default();
                }
            }),
        )));
    }
    listeners
}

/// The view goes away with fingers still down: timers do nothing any more, and a hold ends.
struct Gone {
    state: Rc<RefCell<State>>,
    hold: Do<bool>,
}

impl Drop for Gone {
    fn drop(&mut self) {
        let holding = {
            let mut s = self.state.borrow_mut();
            s.alive = false;
            s.mode == Mode::Holding
        };
        if holding {
            (self.hold)(false);
        }
    }
}

/// The layers over a photo that take one-finger drags.
pub const TOOL_LAYERS: &str = ".mask-layer, .crop-layer, .zoom-view";

/// Tell the tools in `el` that the pointer they're following was taken away. (With an
/// event of our own: it isn't trusted, so the listeners above ignore it.)
fn cancel_strokes(el: &Element) {
    let init = web_sys::PointerEventInit::new();
    init.set_pointer_type("touch");
    let (Ok(ev), Ok(layers)) = (
        PointerEvent::new_with_event_init_dict("pointercancel", &init),
        el.query_selector_all(TOOL_LAYERS),
    ) else {
        return;
    };
    for i in 0..layers.length() {
        if let Some(layer) = layers.item(i) {
            let _ = layer.dispatch_event(&ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinching_keeps_the_point_between_the_fingers_in_place() {
        let v = ViewShift::FIT.pinched(2.0, (100.0, -50.0), (0.0, 0.0), 6.0);
        // The point that was at (100, -50) is still there: 2 × 100 − 100.
        assert_eq!((v.scale, v.x, v.y), (2.0, -100.0, 50.0));
        let v = v.pinched(1.0, (0.0, 0.0), (10.0, 5.0), 6.0);
        assert_eq!((v.x, v.y), (-90.0, 55.0));
        // Past the limit the scale stops, and so does the zooming about the point.
        assert_eq!(v.pinched(100.0, (0.0, 0.0), (0.0, 0.0), 6.0).scale, 6.0);
    }

    #[test]
    fn a_photo_settles_inside_its_box() {
        let b = (400.0, 600.0);
        let photo = (400.0, 266.0);
        // Zoomed 2×: 800 wide has 200 px of room each way, 532 tall still fits.
        let v = ViewShift {
            scale: 2.0,
            x: 500.0,
            y: 90.0,
        }
        .settled(b, photo);
        assert_eq!((v.x, v.y), (200.0, 0.0));
        let small = ViewShift {
            scale: 0.7,
            x: 30.0,
            y: 0.0,
        };
        assert_eq!(small.settled(b, photo), ViewShift::FIT);
    }
}
