use chrono::NaiveDateTime;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

/// Resolve after `ms` milliseconds.
pub async fn sleep(ms: u32) {
    let (tx, rx) = futures_channel::oneshot::channel::<()>();
    set_timeout(ms as i32, move || {
        let _ = tx.send(());
    });
    let _ = rx.await;
}

/// Run `f` once after `ms` milliseconds.
pub fn set_timeout(ms: i32, f: impl FnOnce() + 'static) {
    let cb = Closure::once_into_js(f);
    if let Some(w) = web_sys::window() {
        let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), ms);
    }
}

/// A tap you can feel, where the device can (iPhones' browsers can't, and don't even have
/// the function).
pub fn buzz() {
    let Some(nav) = web_sys::window().map(|w| w.navigator()) else {
        return;
    };
    if js_sys::Reflect::has(&nav, &"vibrate".into()).unwrap_or(false) {
        let _ = nav.vibrate_with_duration(15);
    }
}

pub fn stars(n: u8) -> String {
    "★".repeat(n as usize)
}

pub fn format_time(t: Option<NaiveDateTime>) -> String {
    t.map(|t| t.format("%b %-d, %Y  %-I:%M %p").to_string())
        .unwrap_or_default()
}

pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Last path component, for display.
pub fn base_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

/// The element's client size (CSS px), kept current with a `ResizeObserver`.
pub fn observe_size<E>(node: leptos::prelude::NodeRef<E>) -> leptos::prelude::RwSignal<(f64, f64)>
where
    E: leptos::html::ElementType,
    E::Output: JsCast + Clone + 'static,
{
    use leptos::prelude::*;
    let size = RwSignal::new((0.0, 0.0));
    type Observer = (web_sys::ResizeObserver, Closure<dyn FnMut()>);
    let observer = StoredValue::new_local(None::<Observer>);
    let disconnect = move || {
        if let Some((ro, _)) = observer.try_update_value(Option::take).flatten() {
            ro.disconnect();
        }
    };
    Effect::new(move |_| {
        let Some(el) = node.get() else { return };
        let Ok(el) = el.dyn_into::<web_sys::Element>() else {
            return;
        };
        disconnect();
        let measure = {
            let el = el.clone();
            move || {
                let _ = size.try_set((el.client_width() as f64, el.client_height() as f64));
            }
        };
        measure();
        let cb = Closure::<dyn FnMut()>::new(measure);
        if let Ok(ro) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            ro.observe(&el);
            observer.set_value(Some((ro, cb)));
        }
    });
    on_cleanup(disconnect);
    size
}

/// The cells of a virtualized list worth rendering: those overlapping the viewport
/// (`offset`..`offset + extent`, in pixels along the scroll axis, after any leading
/// padding) plus `overscan` on each side. Returns a half-open range of cell indices,
/// not clamped to the list length.
pub fn visible_span(offset: f64, extent: f64, cell: f64, overscan: usize) -> (usize, usize) {
    if cell <= 0.0 {
        return (0, 0);
    }
    let offset = offset.max(0.0);
    let first = ((offset / cell).floor() as usize).saturating_sub(overscan);
    let last = ((offset + extent.max(0.0)) / cell).ceil() as usize + overscan;
    (first, last)
}

/// Where to scroll so a cell at `start..start + size` stays in view. `None` while it's
/// comfortably inside; once it's within `margin` of an edge (or outside), center it, so
/// stepping through cells one at a time scrolls in occasional jumps, not every step.
pub fn keep_in_view(start: f64, size: f64, scroll: f64, extent: f64, margin: f64) -> Option<f64> {
    let margin = margin.min((extent - size).max(0.0) / 2.0);
    if start >= scroll + margin && start + size <= scroll + extent - margin {
        return None;
    }
    Some((start + size / 2.0 - extent / 2.0).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_span_covers_the_viewport_plus_overscan() {
        assert_eq!(visible_span(0.0, 300.0, 100.0, 2), (0, 5));
        assert_eq!(visible_span(250.0, 300.0, 100.0, 2), (0, 8));
        assert_eq!(visible_span(1000.0, 300.0, 100.0, 1), (9, 14));
        assert_eq!(visible_span(-50.0, 300.0, 100.0, 0), (0, 3));
        assert_eq!(visible_span(0.0, 300.0, 0.0, 2), (0, 0));
        // 100k cells cost the same as 100: only the window around the viewport.
        let (a, b) = visible_span(9_000_000.0, 1500.0, 92.0, 6);
        assert!(b - a < 40, "{a}..{b}");
    }

    #[test]
    fn keep_in_view_recenters_only_near_the_edges() {
        // Viewport 0..1000, cells 100 wide, margin 100.
        assert_eq!(keep_in_view(500.0, 100.0, 0.0, 1000.0, 100.0), None);
        assert_eq!(keep_in_view(100.0, 100.0, 0.0, 1000.0, 100.0), None);
        assert_eq!(keep_in_view(850.0, 100.0, 0.0, 1000.0, 100.0), Some(400.0));
        assert_eq!(
            keep_in_view(5000.0, 100.0, 0.0, 1000.0, 100.0),
            Some(4550.0)
        );
        assert_eq!(keep_in_view(50.0, 100.0, 0.0, 1000.0, 100.0), Some(0.0));
        assert_eq!(keep_in_view(300.0, 100.0, 1000.0, 1000.0, 100.0), Some(0.0));
        // A viewport narrower than the margins shrinks them.
        assert_eq!(keep_in_view(25.0, 100.0, 0.0, 150.0, 100.0), None);
        assert_eq!(keep_in_view(0.0, 100.0, 0.0, 150.0, 100.0), Some(0.0));
    }
}

/// An `<img>` whose picture never blanks when its source changes: the new picture is
/// loaded off-screen and swapped in once ready, so the old one stays up meanwhile (a
/// regenerated preview after an edit, for instance). If loads finish out of order,
/// only the latest source is shown.
#[leptos::component]
pub fn SteadyImg(#[prop(into)] src: leptos::prelude::Signal<String>) -> impl leptos::IntoView {
    use leptos::prelude::*;
    let shown = RwSignal::new(src.get_untracked());
    Effect::new(move |_| {
        let next = src.get();
        if next == shown.get_untracked() {
            return;
        }
        let Ok(img) = web_sys::HtmlImageElement::new() else {
            shown.set(next);
            return;
        };
        let target = next.clone();
        let onload = Closure::once_into_js(move || {
            if src.try_get_untracked().as_ref() == Some(&target) {
                let _ = shown.try_set(target);
            }
        });
        img.set_onload(Some(onload.unchecked_ref()));
        img.set_src(&next);
    });
    view! { <img src=move || shown.get() decoding="async" draggable="false" alt="" /> }
}
