//! What the app is running on: the one place that decides between the desktop layout and
//! the touch ones. The answer goes on `.app` as classes for the stylesheet, and in a
//! signal for the few places that behave differently. Changing it (rotating, resizing a
//! split-screen window) only restyles: nothing is rebuilt, so an edit in progress, its
//! undo steps and the open section survive.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Form {
    /// Fingers are the main way to point (or the window is as narrow as a phone): one
    /// section of controls at a time, large targets.
    pub touch: bool,
    /// A phone-sized touch screen, either way up.
    pub phone: bool,
    /// Controls go beside the photo rather than below it.
    pub side: bool,
    /// The library and the photo's info slide over the photos instead of flanking them.
    pub drawers: bool,
}

/// `coarse`: the main pointer is a finger. (An iPad with a trackpad still says so; a
/// laptop with a touch screen doesn't.)
fn form_for(width: f64, height: f64, coarse: bool) -> Form {
    let touch = coarse || width <= 700.0;
    Form {
        touch,
        phone: touch && width.min(height) < 600.0,
        side: touch && width > height,
        drawers: touch || width <= 900.0,
    }
}

const COARSE: &str = "(pointer: coarse)";

const LAYOUT_KEY: &str = "safelight.layout";

/// Whether this device was told to use the desktop layout anyway (an iPad with a
/// keyboard and trackpad).
pub fn desktop_forced() -> bool {
    crate::state::stored(LAYOUT_KEY).as_deref() == Some("desktop")
}

/// Use the desktop layout whatever the device is, or go back to its own.
pub fn force_desktop(on: bool) {
    crate::state::store(LAYOUT_KEY, if on { "desktop" } else { "auto" });
    if let Some(w) = web_sys::window() {
        let _ = web_sys::Event::new("resize").map(|e| w.dispatch_event(&e));
    }
}

fn measure() -> Form {
    let Some(w) = web_sys::window() else {
        return Form::default();
    };
    let size = |v: Result<wasm_bindgen::JsValue, _>| v.ok().and_then(|v| v.as_f64());
    let coarse = w
        .match_media(COARSE)
        .ok()
        .flatten()
        .is_some_and(|m| m.matches())
        && !desktop_forced();
    form_for(
        size(w.inner_width()).unwrap_or(1280.0),
        size(w.inner_height()).unwrap_or(800.0),
        coarse,
    )
}

/// The current form, kept up to date while the calling component lives.
pub fn use_form() -> Memo<Form> {
    let form = RwSignal::new(measure());
    let update = move || {
        let _ = form.try_set(measure());
    };
    let resize = window_event_listener(leptos::ev::resize, move |_| update());
    on_cleanup(move || resize.remove());
    // (A mouse plugged in or unplugged changes it without a resize.)
    if let Some(media) = web_sys::window().and_then(|w| w.match_media(COARSE).ok().flatten()) {
        let changed = Closure::<dyn Fn()>::new(update);
        let _ = media.add_event_listener_with_callback("change", changed.as_ref().unchecked_ref());
        let kept = StoredValue::new_local(Some((media, changed)));
        on_cleanup(move || {
            if let Some((media, f)) = kept.try_update_value(Option::take).flatten() {
                let _ =
                    media.remove_event_listener_with_callback("change", f.as_ref().unchecked_ref());
            }
        });
    }
    // A keyboard sliding up shrinks some phones' windows: a portrait phone mustn't turn
    // into a landscape one while typing.
    Memo::new(move |was: Option<&Form>| {
        let now = form.get();
        match was {
            Some(was) if was.phone && now.phone && was.side != now.side && typing() => *was,
            _ => now,
        }
    })
}

fn typing() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .is_some_and(|e| {
            e.tag_name() == "INPUT"
                && !matches!(
                    e.get_attribute("type").as_deref(),
                    Some("range" | "checkbox" | "button" | "file")
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_get_their_layouts() {
        let phone = form_for(390.0, 844.0, true);
        assert!(phone.touch && phone.phone && !phone.side && phone.drawers);
        let turned = form_for(844.0, 390.0, true);
        assert!(turned.phone && turned.side);
        let ipad = form_for(820.0, 1180.0, true);
        assert!(ipad.touch && !ipad.phone && !ipad.side);
        assert!(form_for(1180.0, 820.0, true).side);
        // A mouse gets the desktop, however large or small the window (short of phone
        // narrow); a narrowish one just loses the side columns.
        assert_eq!(form_for(1440.0, 900.0, false), Form::default());
        assert_eq!(
            form_for(860.0, 700.0, false),
            Form {
                drawers: true,
                ..Default::default()
            }
        );
        assert!(form_for(500.0, 900.0, false).phone);
        // iPad Split View: a slim column behaves like a phone.
        assert!(form_for(375.0, 1024.0, true).phone);
    }
}
