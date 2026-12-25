//! Sliders in a panel that scrolls, on touch screens. The browser's own sliders grab a
//! touch as soon as it lands, so a swipe to scroll that starts on one changes it. Here
//! (with the stylesheet's `pointer: coarse` rules, which keep touches off the inputs
//! themselves) a slider moves only once the finger has clearly gone sideways, and by as
//! much as the finger moves from there: it never jumps to where it was touched. Vertical
//! swipes scroll. Mice, and keyboards everywhere, use the browser's sliders as before.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, HtmlInputElement, PointerEvent};

/// How far (CSS px) a finger goes before it counts as moving.
pub const SLOP: f64 = 10.0;

/// What a touch has turned out to be, from how far it's gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    Unclear,
    Slide,
    Scroll,
}

fn intent(dx: f64, dy: f64) -> Intent {
    let (dx, dy) = (dx.abs(), dy.abs());
    if dx < SLOP && dy < SLOP {
        Intent::Unclear
    } else if dx > dy * 1.5 {
        Intent::Slide
    } else {
        Intent::Scroll
    }
}

struct Touch {
    input: HtmlInputElement,
    pointer: i32,
    /// Where it landed, then (once sliding) where sliding began.
    x: f64,
    y: f64,
    /// The slider's value before, for putting it back if the touch is cancelled.
    before: f64,
    sliding: bool,
    /// How finely it moves (`data-fine` on its row): 1 for as far as the finger.
    gain: f64,
}

/// A tap on a row soon after another resets it, as a double click does.
const DOUBLE_MS: f64 = 320.0;

/// The labeled row a slider is in.
fn row(input: &HtmlInputElement) -> Option<Element> {
    input.closest(".dev-slider").ok().flatten()
}

/// Mark the row being moved (the others step back), and say its value.
fn show_sliding(input: &HtmlInputElement, told: Option<RwSignal<Option<String>>>, on: bool) {
    let Some(row) = row(input) else { return };
    for (el, class) in [
        (Some(row.clone()), "moving"),
        (row.closest(".develop-panel").ok().flatten(), "sliding"),
    ] {
        if let Some(el) = el {
            let _ = el.class_list().toggle_with_force(class, on);
        }
    }
    let Some(told) = told else { return };
    if !on {
        told.set(None);
        return;
    }
    // (Once the row says the new value.)
    crate::util::set_timeout(0, move || {
        let part = |s: &str| {
            row.query_selector(s)
                .ok()
                .flatten()
                .and_then(|e| e.text_content())
                .unwrap_or_default()
        };
        if row.class_list().contains("moving") {
            let _ = told.try_set(Some(format!(
                "{}  {}",
                part("label span").trim(),
                part(".value").trim()
            )));
        }
    });
}

/// Things (listeners, mostly) that work for as long as this is kept.
pub type Listeners = Vec<Box<dyn Any>>;

/// An event listener that's removed when dropped: nothing runs for a view that's gone.
pub struct Listener<E: wasm_bindgen::convert::FromWasmAbi + 'static> {
    target: web_sys::EventTarget,
    name: &'static str,
    capture: bool,
    f: Closure<dyn Fn(E)>,
}

impl<E: wasm_bindgen::convert::FromWasmAbi + 'static> Listener<E> {
    /// Not passive: `f` may prevent the browser's own action.
    pub fn new(
        target: &web_sys::EventTarget,
        name: &'static str,
        capture: bool,
        f: Box<dyn Fn(E)>,
    ) -> Self {
        let f = Closure::<dyn Fn(E)>::new(f);
        let options = web_sys::AddEventListenerOptions::new();
        options.set_capture(capture);
        options.set_passive(false);
        let _ = target.add_event_listener_with_callback_and_add_event_listener_options(
            name,
            f.as_ref().unchecked_ref(),
            &options,
        );
        Self {
            target: target.clone(),
            name,
            capture,
            f,
        }
    }
}

impl<E: wasm_bindgen::convert::FromWasmAbi + 'static> Drop for Listener<E> {
    fn drop(&mut self) {
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            self.name,
            self.f.as_ref().unchecked_ref(),
            self.capture,
        );
    }
}

/// Handle touches on the sliders in the panel `node` renders, while it's shown.
/// `told` gets what's being moved ("Exposure +0.35") while it is.
pub fn use_touch_sliders(
    node: NodeRef<leptos::html::Aside>,
    told: Option<RwSignal<Option<String>>>,
) {
    let listeners = StoredValue::new_local(Listeners::new());
    Effect::new(move |_| {
        if let Some(panel) = node.get() {
            listeners.set_value(install(&panel, told));
        }
    });
}

/// Keep `el` (and what's around it) from scrolling under a finger while `active`. The
/// listener is on the element, not passive: only touches there wait for it.
pub fn hold_scroll_while(el: &Element, active: impl Fn() -> bool + 'static) -> Listeners {
    vec![Box::new(Listener::new(
        el,
        "touchmove",
        false,
        Box::new(move |ev: web_sys::Event| {
            if active() && ev.cancelable() {
                ev.prevent_default();
            }
        }),
    ))]
}

fn coarse_pointer() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|m| m.matches())
}

/// The slider a touch at `ev` is on: the one in the same labeled row, or right under it.
fn slider_at(panel: &Element, ev: &PointerEvent) -> Option<HtmlInputElement> {
    let target: Element = ev.target()?.dyn_into().ok()?;
    if target.closest("input, button, select, a").ok()?.is_some() {
        // (An input that gets touches itself is the browser's to handle.)
        return None;
    }
    let enabled = |i: HtmlInputElement| (!i.disabled()).then_some(i);
    if let Some(row) = target.closest(".dev-slider").ok()? {
        let input = row.query_selector("input[type=range]").ok()??;
        return input.dyn_into().ok().and_then(enabled);
    }
    let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
    let all = panel.query_selector_all("input[type=range]").ok()?;
    (0..all.length())
        .filter_map(|i| all.item(i)?.dyn_into::<HtmlInputElement>().ok())
        .find(|i| {
            let r = i.get_bounding_client_rect();
            target.contains(Some(i))
                && (r.left()..=r.right()).contains(&x)
                && (r.top() - 6.0..=r.bottom() + 6.0).contains(&y)
        })
        .and_then(enabled)
}

/// Set the slider and tell whoever listens, as if the browser had.
fn set(input: &HtmlInputElement, value: f64, event: &str) {
    // (The input keeps it within its range and on its steps.)
    input.set_value(&value.to_string());
    notify(input, event);
}

fn notify(input: &HtmlInputElement, event: &str) {
    let init = web_sys::EventInit::new();
    init.set_bubbles(true);
    if let Ok(ev) = web_sys::Event::new_with_event_init_dict(event, &init) {
        let _ = input.dispatch_event(&ev);
    }
}

/// Handle touches on the sliders in `panel` (see the module docs).
fn install(panel: &Element, told: Option<RwSignal<Option<String>>>) -> Listeners {
    let touch = Rc::new(RefCell::new(None::<Touch>));
    let mut listeners = Listeners::new();

    let mut on = |name: &'static str, f: Box<dyn Fn(PointerEvent)>| {
        listeners.push(Box::new(Listener::new(panel, name, false, f)));
    };

    let (t, p) = (touch.clone(), panel.clone());
    on(
        "pointerdown",
        Box::new(move |ev| {
            if !ev.is_primary() || (ev.pointer_type() == "mouse" && !coarse_pointer()) {
                return;
            }
            *t.borrow_mut() = slider_at(&p, &ev).map(|input| Touch {
                pointer: ev.pointer_id(),
                x: ev.client_x() as f64,
                y: ev.client_y() as f64,
                before: input.value_as_number(),
                sliding: false,
                gain: row(&input)
                    .and_then(|r| r.get_attribute("data-fine")?.parse().ok())
                    .unwrap_or(1.0),
                input,
            });
        }),
    );

    let (t, p) = (touch.clone(), panel.clone());
    on(
        "pointermove",
        Box::new(move |ev| {
            let mut slot = t.borrow_mut();
            let Some(now) = slot.as_mut().filter(|n| n.pointer == ev.pointer_id()) else {
                return;
            };
            let (x, y) = (ev.client_x() as f64, ev.client_y() as f64);
            if !now.sliding {
                match intent(x - now.x, y - now.y) {
                    Intent::Unclear => return,
                    // Not for the slider, whatever the finger does next.
                    Intent::Scroll => {
                        *slot = None;
                        return;
                    }
                    Intent::Slide => {
                        now.sliding = true;
                        now.x = x;
                        let _ = p.set_pointer_capture(ev.pointer_id());
                    }
                }
            }
            let number = |s: String, or: f64| s.parse::<f64>().unwrap_or(or);
            let (min, max) = (number(now.input.min(), 0.0), number(now.input.max(), 100.0));
            let width = now.input.get_bounding_client_rect().width().max(1.0);
            let value = (now.before + (x - now.x) / width * (max - min) * now.gain).clamp(min, max);
            let input = now.input.clone();
            // (Listeners may do anything: don't hold the borrow.)
            drop(slot);
            set(&input, value, "input");
            show_sliding(&input, told, true);
        }),
    );

    let t = touch.clone();
    let last_tap = RefCell::new(None::<(HtmlInputElement, f64)>);
    on(
        "pointerup",
        Box::new(move |ev| {
            let done = t.borrow_mut().take_if(|n| n.pointer == ev.pointer_id());
            let Some(done) = done else { return };
            if done.sliding {
                notify(&done.input, "change");
                show_sliding(&done.input, told, false);
                return;
            }
            // A tap; two in a row reset the slider.
            let t = js_sys::Date::now();
            let again = last_tap
                .borrow_mut()
                .replace((done.input.clone(), t))
                .is_some_and(|(input, before)| input == done.input && t - before < DOUBLE_MS);
            if again {
                *last_tap.borrow_mut() = None;
                if let Some(label) =
                    row(&done.input).and_then(|r| r.query_selector("label").ok().flatten())
                {
                    let init = web_sys::EventInit::new();
                    init.set_bubbles(true);
                    if let Ok(ev) = web_sys::Event::new_with_event_init_dict("dblclick", &init) {
                        let _ = label.dispatch_event(&ev);
                    }
                }
            }
        }),
    );

    let t = touch.clone();
    on(
        "pointercancel",
        Box::new(move |ev| {
            let done = t.borrow_mut().take_if(|n| n.pointer == ev.pointer_id());
            // The browser took the touch over (to scroll...): it wasn't for the slider.
            if let Some(done) = done.filter(|n| n.sliding) {
                set(&done.input, done.before, "input");
                notify(&done.input, "change");
                show_sliding(&done.input, told, false);
            }
        }),
    );

    listeners.extend(hold_scroll_while(panel, move || {
        touch.borrow().as_ref().is_some_and(|n| n.sliding)
    }));
    listeners
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clearly_sideways_drag_slides() {
        assert_eq!(intent(4.0, -6.0), Intent::Unclear);
        assert_eq!(intent(-12.0, 3.0), Intent::Slide);
        assert_eq!(intent(2.0, 15.0), Intent::Scroll);
        // Diagonal: a sloppy scroll, not a slide.
        assert_eq!(intent(12.0, 11.0), Intent::Scroll);
    }
}
