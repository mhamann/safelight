//! Develop panels for point curves and the color mixer.

use leptos::prelude::*;
use safelight_pipeline::DevelopSettings;
use safelight_pipeline::adjust::{BAND_NAMES, Curve, Spline};
use wasm_bindgen::JsCast;

/// Which curve the editor shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Master,
    Red,
    Green,
    Blue,
}

impl Channel {
    const ALL: [Channel; 4] = [Channel::Master, Channel::Red, Channel::Green, Channel::Blue];

    fn label(self) -> &'static str {
        match self {
            Channel::Master => "RGB",
            Channel::Red => "R",
            Channel::Green => "G",
            Channel::Blue => "B",
        }
    }

    fn color(self) -> &'static str {
        match self {
            Channel::Master => "#ddd",
            Channel::Red => "#f66",
            Channel::Green => "#6d6",
            Channel::Blue => "#69f",
        }
    }

    fn get(self, s: &DevelopSettings) -> &Curve {
        match self {
            Channel::Master => &s.curves.master,
            Channel::Red => &s.curves.red,
            Channel::Green => &s.curves.green,
            Channel::Blue => &s.curves.blue,
        }
    }

    fn get_mut(self, s: &mut DevelopSettings) -> &mut Curve {
        match self {
            Channel::Master => &mut s.curves.master,
            Channel::Red => &mut s.curves.red,
            Channel::Green => &mut s.curves.green,
            Channel::Blue => &mut s.curves.blue,
        }
    }
}

/// Size of the editor in SVG units (the curve's 0–1 is scaled to this).
const SIZE: f64 = 200.0;
/// Closest two points may get horizontally.
const MIN_GAP: f32 = 0.02;

/// The curve as drawn: its points, or the diagonal's ends when it has none.
fn points_or_diagonal(c: &Curve) -> Curve {
    if c.len() >= 2 {
        let mut p = c.clone();
        p.sort_by(|a, b| a[0].total_cmp(&b[0]));
        p
    } else {
        vec![[0.0, 0.0], [1.0, 1.0]]
    }
}

fn path(c: &Curve) -> String {
    let pts = points_or_diagonal(c);
    let spline = Spline::new(&pts);
    (0..=100)
        .map(|i| {
            let x = i as f32 / 100.0;
            let y = spline.as_ref().map_or(x, |s| s.eval(x));
            format!(
                "{}{:.1},{:.1}",
                if i == 0 { "M" } else { "L" },
                x as f64 * SIZE,
                (1.0 - y as f64) * SIZE
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[component]
pub fn CurveEditor(
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
) -> impl IntoView {
    let channel = RwSignal::new(Channel::Master);
    // Index (in the sorted points) of the point being dragged.
    let dragging = StoredValue::new(None::<usize>);
    // The point last touched (touch screens have a button to delete it).
    let picked = RwSignal::new(None::<usize>);
    // A touch off the points: a tap (adds a point) or the start of a scroll.
    let tap = StoredValue::new(None::<(f64, f64)>);
    let svg = NodeRef::<leptos::svg::Svg>::new();
    // The panel scrolls under a finger on the curve, except while it drags a point.
    let listeners = StoredValue::new_local(crate::touch_slider::Listeners::new());
    Effect::new(move |_| {
        if let Some(el) = svg.get() {
            let el: web_sys::Element = el.unchecked_into();
            listeners.set_value(crate::touch_slider::hold_scroll_while(&el, move || {
                dragging.try_get_value().flatten().is_some()
            }));
        }
    });

    // Pointer → curve coordinates (0–1, y up).
    let to_curve = move |ev: &web_sys::PointerEvent| -> Option<(f32, f32)> {
        let el: web_sys::Element = svg.get_untracked()?.unchecked_into();
        let r = el.get_bounding_client_rect();
        let x = ((ev.client_x() as f64 - r.left()) / r.width()).clamp(0.0, 1.0);
        let y = (1.0 - (ev.client_y() as f64 - r.top()) / r.height()).clamp(0.0, 1.0);
        Some((x as f32, y as f32))
    };
    let edit = move |f: &dyn Fn(&mut Curve)| {
        let ch = channel.get_untracked();
        last_label.set(format!("Curve {}", ch.label()));
        settings.update(|s| {
            let c = ch.get_mut(s);
            *c = points_or_diagonal(c);
            f(c);
            c.sort_by(|a, b| a[0].total_cmp(&b[0]));
        });
    };
    let on_down = move |ev: web_sys::PointerEvent| {
        let Some((x, y)) = to_curve(&ev) else { return };
        tap.set_value(None);
        ev.prevent_default();
        if let Some(el) = svg.get_untracked() {
            let el: web_sys::Element = el.unchecked_into();
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        let pts = settings.with_untracked(|s| points_or_diagonal(channel.get_untracked().get(s)));
        // Grab a point near the pointer, or add one on the curve's line.
        let near = pts
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                // (A finger is less exact.)
                let reach = if ev.pointer_type() == "mouse" {
                    1.0
                } else {
                    2.5
                };
                (p[0] - x).abs() < 0.04 * reach && (p[1] - y).abs() < 0.06 * reach
            })
            .min_by(|(_, a), (_, b)| {
                let d = |p: &[f32; 2]| (p[0] - x).powi(2) + (p[1] - y).powi(2);
                d(a).total_cmp(&d(b))
            })
            .map(|(i, _)| i);
        picked.set(near);
        match near {
            Some(i) => dragging.set_value(Some(i)),
            // Maybe a scroll: a touch adds a point only once it's lifted (`on_up`).
            None if ev.pointer_type() == "touch" => {
                tap.set_value(Some((ev.client_x() as f64, ev.client_y() as f64)));
            }
            None => {
                if pts.iter().any(|p| (p[0] - x).abs() < MIN_GAP) {
                    return;
                }
                let index = pts.iter().filter(|p| p[0] < x).count();
                edit(&|c| c.push([x, y]));
                dragging.set_value(Some(index));
            }
        }
    };
    let on_move = move |ev: web_sys::PointerEvent| {
        let Some(i) = dragging.get_value() else {
            return;
        };
        let Some((x, y)) = to_curve(&ev) else { return };
        edit(&|c| {
            if i >= c.len() {
                return;
            }
            // Keep the point between its neighbors (the ends stay at the edges).
            let lo = if i == 0 { 0.0 } else { c[i - 1][0] + MIN_GAP };
            let hi = if i + 1 == c.len() {
                1.0
            } else {
                c[i + 1][0] - MIN_GAP
            };
            let x = if i == 0 {
                0.0_f32.max(x.min(hi))
            } else if i + 1 == c.len() {
                1.0_f32.min(x.max(lo))
            } else {
                x.clamp(lo, hi)
            };
            c[i] = [x, y];
        });
    };
    let on_up = move |ev: web_sys::PointerEvent| {
        dragging.set_value(None);
        let Some((x0, y0)) = tap.get_value() else {
            return;
        };
        tap.set_value(None);
        let still = (ev.client_x() as f64 - x0).abs() < crate::touch_slider::SLOP
            && (ev.client_y() as f64 - y0).abs() < crate::touch_slider::SLOP;
        let Some((x, y)) = to_curve(&ev).filter(|_| still) else {
            return;
        };
        let pts = settings.with_untracked(|s| points_or_diagonal(channel.get_untracked().get(s)));
        if pts.iter().all(|p| (p[0] - x).abs() >= MIN_GAP) {
            picked.set(Some(pts.iter().filter(|p| p[0] < x).count()));
            edit(&|c| c.push([x, y]));
        }
    };
    let deletable = move || {
        let n = settings.with(|s| points_or_diagonal(channel.get().get(s)).len());
        picked.get().filter(|&i| i > 0 && i + 1 < n)
    };
    let on_cancel = move |_| {
        dragging.set_value(None);
        tap.set_value(None);
    };
    let on_dblclick = move |ev: web_sys::MouseEvent| {
        // Double-click a middle point to remove it.
        let Some(el) = svg.get_untracked() else {
            return;
        };
        let el: web_sys::Element = el.unchecked_into();
        let r = el.get_bounding_client_rect();
        let x = ((ev.client_x() as f64 - r.left()) / r.width()) as f32;
        edit(&|c| {
            if let Some(i) = c
                .iter()
                .position(|p| (p[0] - x).abs() < 0.04)
                .filter(|&i| i > 0 && i + 1 < c.len())
            {
                c.remove(i);
            }
        });
    };

    view! {
        <div class="curve-editor">
            <div class="curve-tabs">
                {Channel::ALL.into_iter().map(|ch| view! {
                    <button class:on=move || channel.get() == ch
                        style=format!("color:{}", ch.color())
                        on:click=move |_| { picked.set(None); channel.set(ch) }>{ch.label()}</button>
                }).collect_view()}
                <button class="touch-only" disabled=move || deletable().is_none()
                    on:click=move |_| {
                        if let Some(i) = untrack(deletable) {
                            picked.set(None);
                            edit(&|c| { c.remove(i); });
                        }
                    }>"Delete point"</button>
                <button class="curve-reset" title="Reset this curve"
                    on:click=move |_| {
                        let ch = channel.get_untracked();
                        last_label.set(format!("Reset curve {}", ch.label()));
                        settings.update(|s| ch.get_mut(s).clear());
                    }>"Reset"</button>
            </div>
            <svg node_ref=svg viewBox=format!("0 0 {SIZE} {SIZE}") class="curve-svg"
                on:pointerdown=on_down on:pointermove=on_move on:pointerup=on_up
                on:pointercancel=on_cancel on:dblclick=on_dblclick>
                <path class="curve-grid" d=format!(
                    "M{q},0 V{SIZE} M{h},0 V{SIZE} M{t},0 V{SIZE} M0,{q} H{SIZE} M0,{h} H{SIZE} M0,{t} H{SIZE}",
                    q = SIZE / 4.0, h = SIZE / 2.0, t = SIZE * 0.75) />
                <path class="curve-diagonal" d=format!("M0,{SIZE} L{SIZE},0") />
                // Other channels' curves, faintly.
                {move || Channel::ALL.into_iter().filter(|c| *c != channel.get()).map(|c| {
                    let d = settings.with(|s| path(c.get(s)));
                    view! { <path class="curve-other" d=d style=format!("stroke:{}", c.color()) /> }
                }).collect_view()}
                <path class="curve-line" d=move || settings.with(|s| path(channel.get().get(s)))
                    style=move || format!("stroke:{}", channel.get().color()) />
                {move || settings.with(|s| points_or_diagonal(channel.get().get(s))).into_iter().enumerate().map(|(i, p)| view! {
                    <circle class="curve-point" class:picked=move || picked.get() == Some(i) cx=p[0] as f64 * SIZE cy=(1.0 - p[1] as f64) * SIZE r="4" />
                }).collect_view()}
            </svg>
            <p class="dev-hint not-touch">"Click to add a point, drag to move, double-click to remove."</p>
        </div>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MixerTab {
    Hue,
    Saturation,
    Luminance,
}

const BAND_COLORS: [&str; 8] = [
    "#e44", "#f92", "#ec3", "#4c4", "#3cc", "#48f", "#94e", "#e4c",
];

#[component]
pub fn ColorMixer(
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
) -> impl IntoView {
    let tab = RwSignal::new(MixerTab::Saturation);
    let get = move |s: &DevelopSettings, i: usize| match tab.get_untracked() {
        MixerTab::Hue => s.hsl.hue[i],
        MixerTab::Saturation => s.hsl.saturation[i],
        MixerTab::Luminance => s.hsl.luminance[i],
    };
    view! {
        <div class="mixer">
            <div class="curve-tabs">
                {[(MixerTab::Hue, "Hue"), (MixerTab::Saturation, "Saturation"), (MixerTab::Luminance, "Luminance")]
                    .into_iter().map(|(t, label)| view! {
                        <button class:on=move || tab.get() == t on:click=move |_| tab.set(t)>{label}</button>
                    }).collect_view()}
            </div>
            {(0..8).map(|i| view! {
                <div class="dev-slider">
                    <label title="Double-click to reset"
                        on:dblclick=move |_| {
                            last_label.set(format!("Reset {}", BAND_NAMES[i]));
                            let t = tab.get_untracked();
                            settings.update(|s| match t {
                                MixerTab::Hue => s.hsl.hue[i] = 0.0,
                                MixerTab::Saturation => s.hsl.saturation[i] = 0.0,
                                MixerTab::Luminance => s.hsl.luminance[i] = 0.0,
                            });
                        }>
                        <span><span class="band-dot" style=format!("background:{}", BAND_COLORS[i])></span>{BAND_NAMES[i]}</span>
                        <span class="value">{move || { tab.track(); let v = settings.with(|s| get(s, i)); if v.abs() < 0.5 { "0".to_owned() } else { format!("{v:+.0}") } }}</span>
                    </label>
                    <input type="range" min="-100" max="100" step="1"
                        prop:value=move || { tab.track(); settings.with(|s| get(s, i)).to_string() }
                        on:input=move |ev| {
                            if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                                let t = tab.get_untracked();
                                last_label.set(format!("{} {}", BAND_NAMES[i], match t {
                                    MixerTab::Hue => "hue",
                                    MixerTab::Saturation => "saturation",
                                    MixerTab::Luminance => "luminance",
                                }));
                                settings.update(|s| match t {
                                    MixerTab::Hue => s.hsl.hue[i] = v,
                                    MixerTab::Saturation => s.hsl.saturation[i] = v,
                                    MixerTab::Luminance => s.hsl.luminance[i] = v,
                                });
                            }
                        } />
                </div>
            }).collect_view()}
        </div>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GradeTab {
    Shadows,
    Midtones,
    Highlights,
    Global,
}

impl GradeTab {
    fn wheel(self, g: &mut safelight_pipeline::adjust::ColorGrading) -> &mut Wheel {
        match self {
            GradeTab::Shadows => &mut g.shadows,
            GradeTab::Midtones => &mut g.midtones,
            GradeTab::Highlights => &mut g.highlights,
            GradeTab::Global => &mut g.global,
        }
    }

    fn name(self) -> &'static str {
        match self {
            GradeTab::Shadows => "Shadows",
            GradeTab::Midtones => "Midtones",
            GradeTab::Highlights => "Highlights",
            GradeTab::Global => "Global",
        }
    }
}

use safelight_pipeline::adjust::Wheel;

/// Color grading: a tab per wheel (hue, saturation, luminance), then blending and
/// balance. Each tab shows a swatch of its tint.
#[component]
pub fn ColorGradingPanel(
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
) -> impl IntoView {
    let tab = RwSignal::new(GradeTab::Shadows);
    let wheel = move |t: GradeTab| settings.with(|s| *t.wheel(&mut s.color_grading.clone()));
    let set = move |what: &str, f: &dyn Fn(&mut Wheel)| {
        let t = tab.get_untracked();
        last_label.set(format!("Grading {} {what}", t.name().to_lowercase()));
        settings.update(|s| f(t.wheel(&mut s.color_grading)));
    };
    let row = move |label: &'static str,
                    min: f32,
                    max: f32,
                    get: fn(&Wheel) -> f32,
                    put: fn(&mut Wheel, f32),
                    class: &'static str| {
        view! {
            <div class=format!("dev-slider {class}")>
                <label title="Double-click to reset"
                    on:dblclick=move |_| set(label, &|w| put(w, 0.0))>
                    <span>{label}</span>
                    <span class="value">{move || format!("{:.0}", get(&wheel(tab.get())))}</span>
                </label>
                <input type="range" min=min max=max step="1"
                    prop:value=move || get(&wheel(tab.get())).to_string()
                    on:input=move |ev| {
                        if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                            set(label, &|w| put(w, v));
                        }
                    } />
            </div>
        }
    };
    let global =
        move |label: &'static str,
              min: f32,
              max: f32,
              reset: f32,
              get: fn(&safelight_pipeline::adjust::ColorGrading) -> f32,
              put: fn(&mut safelight_pipeline::adjust::ColorGrading, f32)| {
            view! {
                <div class="dev-slider">
                    <label title="Double-click to reset"
                        on:dblclick=move |_| {
                            last_label.set(format!("Grading {}", label.to_lowercase()));
                            settings.update(|s| put(&mut s.color_grading, reset));
                        }>
                        <span>{label}</span>
                        <span class="value">{move || format!("{:.0}", settings.with(|s| get(&s.color_grading)))}</span>
                    </label>
                    <input type="range" min=min max=max step="1"
                        prop:value=move || settings.with(|s| get(&s.color_grading)).to_string()
                        on:input=move |ev| {
                            if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                                last_label.set(format!("Grading {}", label.to_lowercase()));
                                settings.update(|s| put(&mut s.color_grading, v));
                            }
                        } />
                </div>
            }
        };
    let swatch = move |t: GradeTab| {
        let w = wheel(t);
        format!(
            "background: hsl({}deg 80% 50% / {})",
            w.hue,
            0.1 + 0.9 * (w.saturation / 100.0).clamp(0.0, 1.0)
        )
    };
    view! {
        <div class="mixer grading">
            <div class="curve-tabs">
                {[GradeTab::Shadows, GradeTab::Midtones, GradeTab::Highlights, GradeTab::Global]
                    .into_iter().map(|t| view! {
                        <button class:on=move || tab.get() == t on:click=move |_| tab.set(t)>
                            <span class="hue-dot" style=move || swatch(t)></span>{t.name()}
                        </button>
                    }).collect_view()}
            </div>
            <div class="mask-color">
                {row("Hue", 0.0, 359.0, |w| w.hue, |w, v| w.hue = v, "")}
                <span class="hue-swatch" style=move || swatch(tab.get())></span>
            </div>
            {row("Saturation", 0.0, 100.0, |w| w.saturation, |w, v| w.saturation = v, "")}
            {row("Luminance", -100.0, 100.0, |w| w.luminance, |w, v| w.luminance = v, "")}
            {global("Blending", 0.0, 100.0, 50.0, |g| g.blending, |g, v| g.blending = v)}
            {global("Balance", -100.0, 100.0, 0.0, |g| g.balance, |g, v| g.balance = v)}
        </div>
    }
}

/// The parametric (region) curve: four region sliders and the three splits.
#[component]
pub fn ParametricCurve(
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
) -> impl IntoView {
    use safelight_pipeline::adjust::Parametric;
    let slider = move |label: &'static str,
                       min: f32,
                       max: f32,
                       reset: f32,
                       get: fn(&Parametric) -> f32,
                       put: fn(&mut Parametric, f32)| {
        let set = move |v: f32| {
            last_label.set(format!("Curve {}", label.to_lowercase()));
            settings.update(|s| put(&mut s.curves.parametric, v));
        };
        view! {
            <div class="dev-slider">
                <label title="Double-click to reset" on:dblclick=move |_| set(reset)>
                    <span>{label}</span>
                    <span class="value">{move || {
                        let v = settings.with(|s| get(&s.curves.parametric));
                        if min < 0.0 && v.abs() >= 0.5 { format!("{v:+.0}") } else { format!("{v:.0}") }
                    }}</span>
                </label>
                <input type="range" min=min max=max step="1"
                    prop:value=move || settings.with(|s| get(&s.curves.parametric)).to_string()
                    on:input=move |ev| {
                        if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                            set(v);
                        }
                    } />
            </div>
        }
    };
    view! {
        <div class="parametric">
            <h4>"Region"</h4>
            {slider("Highlights", -100.0, 100.0, 0.0, |p| p.highlights, |p, v| p.highlights = v)}
            {slider("Lights", -100.0, 100.0, 0.0, |p| p.lights, |p, v| p.lights = v)}
            {slider("Darks", -100.0, 100.0, 0.0, |p| p.darks, |p, v| p.darks = v)}
            {slider("Shadows", -100.0, 100.0, 0.0, |p| p.shadows, |p, v| p.shadows = v)}
            <details class="splits">
                <summary>"Splits"</summary>
                {slider("Shadow split", 5.0, 95.0, 25.0, |p| p.shadow_split, |p, v| p.shadow_split = v.min(p.midtone_split - 5.0))}
                {slider("Midtone split", 5.0, 95.0, 50.0, |p| p.midtone_split,
                    |p, v| p.midtone_split = v.clamp(p.shadow_split + 5.0, p.highlight_split - 5.0))}
                {slider("Highlight split", 5.0, 95.0, 75.0, |p| p.highlight_split, |p, v| p.highlight_split = v.max(p.midtone_split + 5.0))}
            </details>
        </div>
    }
}
