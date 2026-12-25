//! Spot removal in Develop: click a blemish to heal it from a matching spot nearby,
//! drag either circle to adjust, Delete to remove. The panel sets the mode, size,
//! feather and opacity (of the selected spot, and of new ones).
//!
//! Spots are stored on the displayed, uncropped photo (see
//! `safelight_pipeline::spots`); the overlay maps them through the same [`Framing`] the
//! image uses.

use leptos::prelude::*;
use safelight_pipeline::spots::{MAX_SPOTS, Spot, SpotMode};
use safelight_pipeline::{Crop, DevelopSettings};

use crate::crop_view::Framing;

#[derive(Clone, Copy)]
pub struct SpotUi {
    pub selected: RwSignal<Option<usize>>,
    /// For new spots: radius (long-edge fraction), feather, opacity, mode.
    pub radius: RwSignal<f32>,
    pub feather: RwSignal<f32>,
    pub opacity: RwSignal<f32>,
    pub mode: RwSignal<SpotMode>,
    /// Pointer position (box pixels), for the brush outline.
    pub cursor: RwSignal<Option<(f64, f64)>>,
}

impl SpotUi {
    pub fn new() -> Self {
        Self {
            selected: RwSignal::new(None),
            radius: RwSignal::new(0.015),
            feather: RwSignal::new(0.3),
            opacity: RwSignal::new(1.0),
            mode: RwSignal::new(SpotMode::Heal),
            cursor: RwSignal::new(None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    /// Moving spot `i`'s destination or source, grabbed this far from its center
    /// (display fractions).
    Dest(usize, [f32; 2]),
    Source(usize, [f32; 2]),
}

#[component]
pub fn SpotOverlay(
    ui: SpotUi,
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
    framing: Signal<Framing>,
    photo: Signal<(f64, f64)>,
    crop: Signal<Crop>,
    /// Where to heal a new spot from (display fractions), if the photo's pixels are at
    /// hand.
    find_source: Callback<([f32; 2], f32), Option<[f32; 2]>>,
) -> impl IntoView {
    let root = NodeRef::<leptos::html::Div>::new();
    let drag = StoredValue::new(None::<Drag>);
    let to_photo = move |ev: &web_sys::PointerEvent| -> Option<[f32; 2]> {
        let el = root.get_untracked()?;
        let r = el.get_bounding_client_rect();
        let (u, v) = framing.get_untracked().photo_at(
            photo.get_untracked(),
            &crop.get_untracked(),
            ev.client_x() as f64 - r.left(),
            ev.client_y() as f64 - r.top(),
        );
        Some([u as f32, v as f32])
    };
    let screen = move |p: [f32; 2]| {
        framing
            .get()
            .screen_at(photo.get(), &crop.get(), p[0] as f64, p[1] as f64)
    };
    let px_radius = move |r: f32| {
        let (w, h) = photo.get();
        r as f64 * w.max(h) * framing.get().k
    };

    let on_down = move |ev: web_sys::PointerEvent| {
        let Some(p) = to_photo(&ev) else { return };
        let handle = ev
            .target()
            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
            .and_then(|el| el.get_attribute("data-spot"));
        let grab = match handle.as_deref().and_then(|h| h.split_once(':')) {
            Some((kind, i)) => {
                let Ok(i) = i.parse::<usize>() else { return };
                let Some(spot) = settings.with_untracked(|s| s.spots.get(i).copied()) else {
                    return;
                };
                ui.selected.set(Some(i));
                if kind == "src" {
                    Drag::Source(i, [p[0] - spot.source[0], p[1] - spot.source[1]])
                } else {
                    Drag::Dest(i, [p[0] - spot.dest[0], p[1] - spot.dest[1]])
                }
            }
            None => {
                if !(0.0..=1.0).contains(&p[0]) || !(0.0..=1.0).contains(&p[1]) {
                    ui.selected.set(None);
                    return;
                }
                if settings.with_untracked(|s| s.spots.len()) >= MAX_SPOTS {
                    return;
                }
                let radius = ui.radius.get_untracked();
                let source = find_source.run((p, radius)).unwrap_or_else(|| {
                    // Beside it, toward the middle of the photo.
                    let (w, h) = photo.get_untracked();
                    let dx = 2.5 * radius * (w.max(h) / w) as f32;
                    [if p[0] < 0.5 { p[0] + dx } else { p[0] - dx }, p[1]]
                });
                let spot = Spot {
                    dest: p,
                    source,
                    radius,
                    feather: ui.feather.get_untracked(),
                    opacity: ui.opacity.get_untracked(),
                    mode: ui.mode.get_untracked(),
                };
                let mut index = 0;
                last_label.set("Spot removal".into());
                settings.update(|s| {
                    s.spots.push(spot);
                    index = s.spots.len() - 1;
                });
                ui.selected.set(Some(index));
                // Keep the button held to move it straight away.
                Drag::Dest(index, [0.0, 0.0])
            }
        };
        ev.prevent_default();
        ev.stop_propagation();
        if let Some(el) = root.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        drag.set_value(Some(grab));
    };
    let on_move = move |ev: web_sys::PointerEvent| {
        if let Some(el) = root.get_untracked() {
            let r = el.get_bounding_client_rect();
            ui.cursor.set(Some((
                ev.client_x() as f64 - r.left(),
                ev.client_y() as f64 - r.top(),
            )));
        }
        let Some(d) = drag.get_value() else { return };
        let Some(p) = to_photo(&ev) else { return };
        ev.stop_propagation();
        last_label.set("Spot removal".into());
        settings.update(|s| match d {
            Drag::Dest(i, g) => {
                if let Some(spot) = s.spots.get_mut(i) {
                    // The source moves along, keeping its offset.
                    let to = [p[0] - g[0], p[1] - g[1]];
                    let delta = [to[0] - spot.dest[0], to[1] - spot.dest[1]];
                    spot.dest = to;
                    spot.source = [spot.source[0] + delta[0], spot.source[1] + delta[1]];
                }
            }
            Drag::Source(i, g) => {
                if let Some(spot) = s.spots.get_mut(i) {
                    spot.source = [p[0] - g[0], p[1] - g[1]];
                }
            }
        });
    };
    let on_up = move |ev: web_sys::PointerEvent| {
        if drag.get_value().is_some() {
            ev.stop_propagation();
            drag.set_value(None);
        }
    };

    let on_cancel = move |_: web_sys::PointerEvent| {
        drag.set_value(None);
        ui.cursor.set(None);
    };

    let circles = move || {
        let selected = ui.selected.get();
        settings
            .with(|s| s.spots.clone())
            .into_iter()
            .enumerate()
            .map(|(i, spot)| {
                let (d, src) = (screen(spot.dest), screen(spot.source));
                let r = px_radius(spot.radius);
                let current = selected == Some(i);
                // The connecting line runs between the circles' edges.
                let (dx, dy) = (src.0 - d.0, src.1 - d.1);
                let len = (dx * dx + dy * dy).sqrt().max(1e-6);
                let (ux, uy) = (dx / len, dy / len);
                let show_line = len > 2.0 * r;
                view! {
                    <g class="spot" class:current=current>
                        {show_line.then(|| view! {
                            <line class="spot-link" x1=d.0 + ux * r y1=d.1 + uy * r
                                x2=src.0 - ux * r y2=src.1 - uy * r />
                        })}
                        // (Small spots still take a finger.)
                        <circle class="spot-hit src" data-spot=format!("src:{i}") cx=src.0 cy=src.1 r=r.max(14.0) />
                        <circle class="spot-hit" data-spot=format!("dest:{i}") cx=d.0 cy=d.1 r=r.max(20.0) />
                        <circle class="spot-src" data-spot=format!("src:{i}") cx=src.0 cy=src.1 r=r />
                        <circle class="spot-dest" data-spot=format!("dest:{i}") cx=d.0 cy=d.1 r=r />
                    </g>
                }
            })
            .collect_view()
    };

    view! {
        <div class="mask-layer drawing spot-layer" node_ref=root
            on:pointerleave=move |_| ui.cursor.set(None)
            on:pointerdown=on_down on:pointermove=on_move on:pointerup=on_up
            on:pointercancel=on_cancel
            on:click=|ev| ev.stop_propagation()>
            <svg class="mask-svg">
                {circles}
                {move || {
                    let (x, y) = ui.cursor.get()?;
                    drag.get_value().is_none().then(|| view! {
                        <circle class="brush-cursor" cx=x cy=y r=px_radius(ui.radius.get()) />
                    })
                }}
            </svg>
        </div>
    }
}

/// The panel section.
#[component]
pub fn SpotsPanel(
    ui: SpotUi,
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
    active: RwSignal<bool>,
    toggle: Callback<()>,
    touch: Memo<bool>,
) -> impl IntoView {
    let count = move || settings.with(|s| s.spots.len());
    let selected = move || {
        let i = ui.selected.get()?;
        settings.with(|s| s.spots.get(i).copied())
    };
    // Sliders set the selected spot if there is one, and new spots either way.
    let set = move |label: &str, f: &dyn Fn(&mut Spot)| {
        if let Some(i) = ui.selected.get_untracked() {
            last_label.set(label.to_owned());
            settings.update(|s| {
                if let Some(spot) = s.spots.get_mut(i) {
                    f(spot);
                }
            });
        }
    };
    let slider = move |label: &'static str,
                       max: f32,
                       get: fn(&SpotUi, Option<Spot>) -> f32,
                       put: fn(&SpotUi, f32),
                       apply: fn(&mut Spot, f32)| {
        view! {
            <div class="dev-slider">
                <label><span>{label}</span>
                    <span class="value">{move || format!("{:.0}", get(&ui, selected()))}</span></label>
                <input type="range" min="1" max=max step="1" aria-label=label
                    prop:value=move || get(&ui, selected()).to_string()
                    on:input=move |ev| {
                        if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                            put(&ui, v);
                            set(&format!("Spot {label}"), &|s| apply(s, v));
                        }
                    } />
            </div>
        }
    };
    let mode_button = move |mode: SpotMode, label: &'static str| {
        view! {
            <button class:on=move || selected().map_or(ui.mode.get(), |s| s.mode) == mode
                on:click=move |_| {
                    ui.mode.set(mode);
                    set("Spot mode", &|s| s.mode = mode);
                }>{label}</button>
        }
    };
    view! {
        <details class="dev-section" open=move || { touch.get() || count() > 0 || active.get() }>
            <summary>
                "Spot removal"
                <span class="mini-group">
                    <button class="mini not-touch" class:on=move || active.get()
                        title="Click blemishes to heal them (Q)"
                        on:click=move |ev| { ev.prevent_default(); toggle.run(()) }>
                        {move || if active.get() { "Done" } else { "Heal (Q)" }}
                    </button>
                </span>
            </summary>
            <Show when=move || active.get()>
                <Show when=move || count() == 0><p class="dev-hint touch-only">"Tap a blemish. Drag its circle, or the one it's copied from, to adjust; two fingers zoom."</p></Show>
                <p class="dev-hint not-touch">"Click a spot to remove it. Drag a circle to move it, or the source to pick where it's copied from. Delete removes the selected spot."</p>
                <div class="brush-options">
                    {mode_button(SpotMode::Heal, "Heal")}
                    {mode_button(SpotMode::Clone, "Clone")}
                    <button class="touch-only" disabled=move || selected().is_none()
                        on:click=move |_| {
                            if let Some(i) = ui.selected.get_untracked() {
                                last_label.set("Delete spot".into());
                                ui.selected.set(None);
                                settings.update(|s| if i < s.spots.len() { s.spots.remove(i); });
                            }
                        }>"Delete"</button>
                </div>
                {slider("Size", 150.0,
                    |ui, s| s.map_or(ui.radius.get(), |s| s.radius) * 1000.0,
                    |ui, v| ui.radius.set(v / 1000.0),
                    |s, v| s.radius = v / 1000.0)}
                {slider("Feather", 100.0,
                    |ui, s| s.map_or(ui.feather.get(), |s| s.feather) * 100.0,
                    |ui, v| ui.feather.set(v / 100.0),
                    |s, v| s.feather = v / 100.0)}
                {slider("Opacity", 100.0,
                    |ui, s| s.map_or(ui.opacity.get(), |s| s.opacity) * 100.0,
                    |ui, v| ui.opacity.set(v / 100.0),
                    |s, v| s.opacity = v / 100.0)}
            </Show>
            <Show when=move || { count() > 0 }>
                <div class="develop-actions">
                    <span class="dev-hint">{move || match count() { 1 => "1 spot".to_owned(), n => format!("{n} spots") }}</span>
                    <button on:click=move |_| {
                        last_label.set("Clear spots".into());
                        ui.selected.set(None);
                        settings.update(|s| s.spots.clear());
                    }>"Clear all"</button>
                </div>
            </Show>
        </details>
    }
}
