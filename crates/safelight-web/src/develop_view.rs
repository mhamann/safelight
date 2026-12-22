//! Develop view: the photo rendered live by the server as sliders move.
//!
//! Rendering is latest-wins: while one render is loading, newer requests replace each
//! other and only the newest is sent next, so the image never lags behind the sliders by
//! more than one frame. While a slider is moving we render at 1280 px (~15 ms server
//! time); once it rests we render at 2560 px and save the edit.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_protocol::{
    DevelopInfo, DevelopSettings, Request, Response, WhiteBalance, render_url,
};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::api;
use crate::state::App;

const DRAG_WIDTH: u32 = 1280;
const FULL_WIDTH: u32 = 2560;
const SETTLE_MS: i32 = 200;
const SAVE_MS: i32 = 700;
const MIN_KELVIN: f32 = 2000.0;
const MAX_KELVIN: f32 = 12000.0;

/// Kelvin ↔ slider position (0–1000), evenly spaced in mireds like Lightroom's slider.
fn kelvin_to_pos(k: f32) -> f32 {
    let (lo, hi) = (1e6 / MIN_KELVIN, 1e6 / MAX_KELVIN);
    ((lo - 1e6 / k.clamp(MIN_KELVIN, MAX_KELVIN)) / (lo - hi) * 1000.0).clamp(0.0, 1000.0)
}

fn pos_to_kelvin(p: f32) -> f32 {
    let (lo, hi) = (1e6 / MIN_KELVIN, 1e6 / MAX_KELVIN);
    let k = 1e6 / (lo - p / 1000.0 * (lo - hi));
    (k / 50.0).round() * 50.0
}

/// Loads images one at a time, always jumping to the newest requested URL.
#[derive(Clone, Default)]
struct Loader {
    inner: Rc<RefCell<LoaderState>>,
}

#[derive(Default)]
struct LoaderState {
    busy: bool,
    next: Option<String>,
}

impl Loader {
    fn request(&self, url: String, shown: RwSignal<String>) {
        {
            let mut s = self.inner.borrow_mut();
            if s.busy {
                s.next = Some(url);
                return;
            }
            s.busy = true;
        }
        let Ok(img) = web_sys::HtmlImageElement::new() else {
            return;
        };
        let loader = self.clone();
        let done_url = url.clone();
        let done = Closure::once_into_js(move || {
            shown.set(done_url);
            let next = {
                let mut s = loader.inner.borrow_mut();
                s.busy = false;
                s.next.take()
            };
            if let Some(next) = next {
                loader.request(next, shown);
            }
        });
        img.set_onload(Some(done.unchecked_ref()));
        img.set_onerror(Some(done.unchecked_ref()));
        img.set_src(&url);
    }
}

#[component]
pub fn DevelopView(app: App) -> impl IntoView {
    let info = RwSignal::new(None::<DevelopInfo>);
    let settings = RwSignal::new(DevelopSettings::default());
    let saved = RwSignal::new(DevelopSettings::default());
    let shown = RwSignal::new(String::new());
    let loader = StoredValue::new_local(Loader::default());
    let last_label = RwSignal::new(String::from("Edit"));
    let settle_ticket = RwSignal::new(0u32);
    let save_ticket = RwSignal::new(0u32);
    let photo = Memo::new(move |_| {
        let index = app.focus.get()?;
        app.items.with(|items| items.get(index).map(|i| i.id))
    });

    // Load the edit whenever the focused photo changes (or someone pastes onto it).
    Effect::new(move |_| {
        let Some(id) = photo.get() else { return };
        app.develop_reload.track();
        info.set(None);
        leptos::task::spawn_local(async move {
            if let Ok(Response::Develop(d)) = api::request(Request::GetDevelop { id }).await
                && photo.get_untracked() == Some(d.id)
            {
                settings.set(d.settings.clone());
                saved.set(d.settings.clone());
                info.set(Some(d));
            }
        });
    });

    let render = move |id: PhotoId, width: u32| {
        let s = if app.before.get_untracked() {
            DevelopSettings::default()
        } else {
            settings.get_untracked()
        };
        loader.with_value(|l| l.request(render_url(id, width, Some(&s)), shown));
    };

    // Re-render on every change: small now, full size once things settle, save after.
    Effect::new(move |_| {
        settings.track();
        app.before.track();
        let Some(d) = info.get() else { return };
        render(d.id, DRAG_WIDTH);
        let ticket = settle_ticket.get_untracked().wrapping_add(1);
        settle_ticket.set(ticket);
        crate::util::set_timeout(SETTLE_MS, move || {
            if settle_ticket.get_untracked() == ticket {
                render(d.id, FULL_WIDTH);
            }
        });
        let ticket = save_ticket.get_untracked().wrapping_add(1);
        save_ticket.set(ticket);
        crate::util::set_timeout(SAVE_MS, move || {
            let current = settings.get_untracked();
            if save_ticket.get_untracked() == ticket && current != saved.get_untracked() {
                saved.set(current.clone());
                api::fire(Request::SetDevelop {
                    ids: vec![d.id],
                    settings: current,
                    label: Some(last_label.get_untracked()),
                });
            }
        });
    });

    let slider = move |label: &'static str,
                       min: f32,
                       max: f32,
                       step: f32,
                       get: fn(&DevelopSettings) -> f32,
                       set: fn(&mut DevelopSettings, f32),
                       fmt: fn(f32) -> String| {
        view! {
            <div class="dev-slider">
                <label
                    title="Double-click to reset"
                    on:dblclick=move |_| {
                        last_label.set(format!("Reset {label}"));
                        settings.update(|s| set(s, 0.0));
                    }
                >
                    <span>{label}</span>
                    <span class="value">{move || fmt(settings.with(get))}</span>
                </label>
                <input
                    type="range"
                    min=min
                    max=max
                    step=step
                    prop:value=move || settings.with(get).to_string()
                    on:input=move |ev| {
                        if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                            last_label.set(label.to_owned());
                            settings.update(|s| set(s, v));
                        }
                    }
                />
            </div>
        }
    };
    let signed = |v: f32| {
        if v.abs() < 0.5 {
            "0".to_owned()
        } else {
            format!("{v:+.0}")
        }
    };

    // White balance: show as-shot values until the user moves a slider.
    let wb_values = move || match settings.with(|s| s.white_balance) {
        WhiteBalance::Temperature { kelvin, tint } => (kelvin, tint),
        _ => info.with(|i| {
            i.as_ref()
                .map(|i| (i.as_shot_kelvin, i.as_shot_tint))
                .unwrap_or((5500.0, 0.0))
        }),
    };
    let set_wb = move |kelvin: f32, tint: f32| {
        last_label.set("White balance".into());
        settings.update(|s| s.white_balance = WhiteBalance::Temperature { kelvin, tint });
    };

    view! {
        <div class="develop">
            <div class="develop-image">
                {move || {
                    let src = shown.get();
                    (!src.is_empty()).then(|| view! { <img src=src alt="" draggable="false" /> })
                }}
                <Show when=move || app.before.get()>
                    <div class="before-badge">"Before"</div>
                </Show>
                <Show when=move || info.with(Option::is_none)>
                    <div class="develop-loading">"Loading…"</div>
                </Show>
            </div>
            <aside class="develop-panel">
                <h3>"White balance"
                    <button class="mini" title="Use the camera's white balance"
                        on:click=move |_| {
                            last_label.set("White balance: as shot".into());
                            settings.update(|s| s.white_balance = WhiteBalance::AsShot);
                        }>"As shot"</button>
                </h3>
                <div class="dev-slider">
                    <label>
                        <span>"Temp"</span>
                        <span class="value">{move || format!("{:.0} K", wb_values().0)}</span>
                    </label>
                    <input type="range" min="0" max="1000" step="1" class="temp"
                        prop:value=move || kelvin_to_pos(wb_values().0).to_string()
                        on:input=move |ev| {
                            if let Ok(p) = event_target_value(&ev).parse::<f32>() {
                                set_wb(pos_to_kelvin(p), wb_values().1);
                            }
                        } />
                </div>
                <div class="dev-slider">
                    <label>
                        <span>"Tint"</span>
                        <span class="value">{move || signed(wb_values().1)}</span>
                    </label>
                    <input type="range" min="-150" max="150" step="1" class="tint"
                        prop:value=move || wb_values().1.to_string()
                        on:input=move |ev| {
                            if let Ok(t) = event_target_value(&ev).parse::<f32>() {
                                set_wb(wb_values().0, t);
                            }
                        } />
                </div>

                <h3>"Tone"</h3>
                {slider("Exposure", -5.0, 5.0, 0.05, |s| s.exposure, |s, v| s.exposure = v, |v| format!("{v:+.2}"))}
                {slider("Contrast", -100.0, 100.0, 1.0, |s| s.contrast, |s, v| s.contrast = v, signed)}
                {slider("Highlights", -100.0, 100.0, 1.0, |s| s.highlights, |s, v| s.highlights = v, signed)}
                {slider("Shadows", -100.0, 100.0, 1.0, |s| s.shadows, |s, v| s.shadows = v, signed)}
                {slider("Whites", -100.0, 100.0, 1.0, |s| s.whites, |s, v| s.whites = v, signed)}
                {slider("Blacks", -100.0, 100.0, 1.0, |s| s.blacks, |s, v| s.blacks = v, signed)}

                <h3>"Presence"</h3>
                {slider("Vibrance", -100.0, 100.0, 1.0, |s| s.vibrance, |s, v| s.vibrance = v, signed)}
                {slider("Saturation", -100.0, 100.0, 1.0, |s| s.saturation, |s, v| s.saturation = v, signed)}

                <div class="develop-actions">
                    <button title="Before / after (\\)" class:on=move || app.before.get()
                        on:click=move |_| app.before.update(|b| *b = !*b)>"Before"</button>
                    <button title="Copy settings (⌘⇧C)" on:click=move |_| app.clipboard.set(Some(settings.get_untracked()))>"Copy"</button>
                    <button title="Paste settings (⌘⇧V)" disabled=move || app.clipboard.with(Option::is_none)
                        on:click=move |_| app.paste_develop()>"Paste"</button>
                    <button title="Reset all" on:click=move |_| {
                        last_label.set("Reset".into());
                        settings.set(DevelopSettings::default());
                    }>"Reset"</button>
                </div>
            </aside>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kelvin_slider_mapping_round_trips() {
        for k in [2000.0, 3200.0, 5500.0, 6500.0, 12000.0] {
            let back = pos_to_kelvin(kelvin_to_pos(k));
            assert!((back - k).abs() <= 50.0, "{k} → {back}");
        }
        assert!(
            kelvin_to_pos(5500.0) > 500.0,
            "mired spacing gives warm temperatures more room"
        );
    }
}
