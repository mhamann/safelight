//! Masks in Develop: the list and adjustments in the panel, and an overlay on the
//! photo for drawing and editing the selected mask.
//!
//! Geometry is stored on the displayed, uncropped photo (see
//! `safelight_pipeline::masks`); the overlay maps it to the screen through the same
//! [`Framing`] the image uses, so it follows crops and straightening.

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_pipeline::masks::{LocalAdjust, MAX_MASKS, Mask, MaskShape, Target};
use safelight_pipeline::{Crop, DevelopSettings};

use crate::crop_view::Framing;

/// What the user is drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drawing {
    Linear,
    Radial,
    /// Painting strokes into the selected brush mask (until Done).
    Brush,
}

/// Shared state of the masks UI.
#[derive(Clone, Copy)]
pub struct MaskUi {
    pub selected: RwSignal<Option<usize>>,
    pub drawing: RwSignal<Option<Drawing>>,
    /// Brush settings: radius (long-edge fraction), feather (0–1), erase.
    pub brush_radius: RwSignal<f32>,
    pub brush_feather: RwSignal<f32>,
    pub brush_erase: RwSignal<bool>,
    /// Where the brush is (box pixels), for its outline.
    pub cursor: RwSignal<Option<(f64, f64)>>,
    /// Tint what a selected detected mask found.
    pub show_detection: RwSignal<bool>,
}

impl MaskUi {
    pub fn new() -> Self {
        Self {
            selected: RwSignal::new(None),
            drawing: RwSignal::new(None),
            brush_radius: RwSignal::new(0.04),
            brush_feather: RwSignal::new(0.5),
            brush_erase: RwSignal::new(false),
            cursor: RwSignal::new(None),
            show_detection: RwSignal::new(true),
        }
    }

    /// The overlay is taking clicks (so clicking the photo shouldn't zoom).
    pub fn active(&self) -> bool {
        self.selected.get_untracked().is_some() || self.drawing.get_untracked().is_some()
    }
}

fn mask_name(m: &Mask, i: usize) -> String {
    let kind = match m.shape {
        MaskShape::Linear { .. } => "Linear",
        MaskShape::Radial { .. } => "Radial",
        MaskShape::Brush { .. } => "Brush",
        MaskShape::Detected { target, .. } => target.label(),
    };
    match m.shape {
        MaskShape::Detected {
            target,
            person: Some(_),
            ..
        } if target.is_people() => format!("{} {} (one person)", kind, i + 1),
        _ => format!("{} {}", kind, i + 1),
    }
}

/// What a handle drag changes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Handle {
    /// Drawing a new mask from this anchor (display fractions).
    New([f64; 2]),
    LinearStart,
    LinearEnd,
    /// Moving the whole mask, from this grab point.
    Move([f64; 2]),
    RadialX,
    RadialY,
    /// Painting a stroke (its index in the mask's strokes).
    Paint(usize),
}

#[component]
pub fn MaskOverlay(
    ui: MaskUi,
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
    framing: Signal<Framing>,
    photo: Signal<(f64, f64)>,
    crop: Signal<Crop>,
) -> impl IntoView {
    let root = NodeRef::<leptos::html::Div>::new();
    // (handle, mask at drag start)
    let drag = StoredValue::new(None::<(Handle, Option<Mask>)>);
    let long = move || {
        let (w, h) = photo.get_untracked();
        w.max(h)
    };
    // Pointer → display fractions of the photo.
    let to_photo = move |ev: &web_sys::PointerEvent| -> Option<[f64; 2]> {
        let el = root.get_untracked()?;
        let r = el.get_bounding_client_rect();
        let (u, v) = framing.get_untracked().photo_at(
            photo.get_untracked(),
            &crop.get_untracked(),
            ev.client_x() as f64 - r.left(),
            ev.client_y() as f64 - r.top(),
        );
        Some([u, v])
    };
    let screen = move |u: f64, v: f64| framing.get().screen_at(photo.get(), &crop.get(), u, v);
    let set_mask = move |i: usize, m: Mask| {
        settings.update(|s| {
            if let Some(slot) = s.masks.get_mut(i) {
                *slot = m;
            }
        });
    };

    let on_down = move |ev: web_sys::PointerEvent| {
        let Some(p) = to_photo(&ev) else { return };
        let target = ev
            .target()
            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
            .and_then(|el| el.get_attribute("data-handle"));
        let handle = match (ui.drawing.get_untracked(), target.as_deref()) {
            (Some(Drawing::Brush), _) => {
                let Some(i) = ui.selected.get_untracked() else {
                    return;
                };
                let stroke = safelight_pipeline::masks::Stroke {
                    points: vec![[p[0] as f32, p[1] as f32]],
                    radius: ui.brush_radius.get_untracked(),
                    feather: ui.brush_feather.get_untracked(),
                    erase: ui.brush_erase.get_untracked() || ev.alt_key(),
                };
                let mut index = 0;
                last_label.set("Brush".into());
                settings.update(|s| {
                    if let Some(strokes) = s.masks.get_mut(i).and_then(|m| m.shape.strokes_mut()) {
                        strokes.push(stroke.clone());
                        index = strokes.len() - 1;
                    }
                });
                Handle::Paint(index)
            }
            (Some(kind), _) => {
                // Start a new mask here.
                let (u, v) = (p[0] as f32, p[1] as f32);
                let shape = match kind {
                    Drawing::Linear => MaskShape::Linear {
                        start: [u, v],
                        end: [u, v],
                    },
                    Drawing::Radial => MaskShape::Radial {
                        center: [u, v],
                        radius: [0.01, 0.01],
                        angle: 0.0,
                        feather: 0.5,
                    },
                    Drawing::Brush => unreachable!("handled above"),
                };
                let mut index = 0;
                last_label.set("Add mask".into());
                settings.update(|s| {
                    s.masks.push(Mask {
                        shape,
                        invert: false,
                        adjust: LocalAdjust {
                            exposure: -0.5,
                            ..Default::default()
                        },
                    });
                    index = s.masks.len() - 1;
                });
                ui.selected.set(Some(index));
                Handle::New(p)
            }
            (None, Some("start")) => Handle::LinearStart,
            (None, Some("end")) => Handle::LinearEnd,
            (None, Some("rx")) => Handle::RadialX,
            (None, Some("ry")) => Handle::RadialY,
            (None, Some("move")) => Handle::Move(p),
            _ => return,
        };
        ev.prevent_default();
        ev.stop_propagation();
        if let Some(el) = root.get_untracked() {
            let _ = el.set_pointer_capture(ev.pointer_id());
        }
        let mask = ui
            .selected
            .get_untracked()
            .and_then(|i| settings.with_untracked(|s| s.masks.get(i).cloned()));
        drag.set_value(Some((handle, mask)));
    };
    let on_move = move |ev: web_sys::PointerEvent| {
        if let Some(el) = root.get_untracked() {
            let r = el.get_bounding_client_rect();
            ui.cursor.set(Some((
                ev.client_x() as f64 - r.left(),
                ev.client_y() as f64 - r.top(),
            )));
        }
        let Some((handle, Some(start))) = drag.get_value() else {
            return;
        };
        if let Handle::Paint(k) = handle {
            let (Some(i), Some(p)) = (ui.selected.get_untracked(), to_photo(&ev)) else {
                return;
            };
            ev.stop_propagation();
            let (w, h) = photo.get_untracked();
            let long = w.max(h);
            settings.update(|s| {
                if let Some(strokes) = s.masks.get_mut(i).and_then(|m| m.shape.strokes_mut())
                    && let Some(stroke) = strokes.get_mut(k)
                {
                    // Thin the points: a quarter radius apart is plenty.
                    let last = *stroke.points.last().expect("strokes start with a point");
                    let (dx, dy) = (
                        (p[0] - last[0] as f64) * w / long,
                        (p[1] - last[1] as f64) * h / long,
                    );
                    if (dx * dx + dy * dy).sqrt() >= stroke.radius as f64 / 4.0 {
                        stroke.points.push([p[0] as f32, p[1] as f32]);
                    }
                }
            });
            return;
        }
        let Some(i) = ui.selected.get_untracked() else {
            return;
        };
        let Some(p) = to_photo(&ev) else { return };
        ev.stop_propagation();
        let (pu, pv) = (p[0] as f32, p[1] as f32);
        let (w, h) = photo.get_untracked();
        let long = long() as f32;
        let mut m = start;
        match (handle, &mut m.shape) {
            (Handle::New(_), MaskShape::Linear { end, .. })
            | (Handle::LinearEnd, MaskShape::Linear { end, .. }) => {
                *end = [pu, pv];
            }
            (Handle::LinearStart, MaskShape::Linear { start, .. }) => *start = [pu, pv],
            (Handle::New(a), MaskShape::Radial { radius, .. }) => {
                let (dx, dy) = ((pu - a[0] as f32) * w as f32, (pv - a[1] as f32) * h as f32);
                let r = ((dx * dx + dy * dy).sqrt() / long).max(0.01);
                *radius = [r, r];
            }
            (Handle::Move(a), shape) => {
                let (du, dv) = (pu - a[0] as f32, pv - a[1] as f32);
                match shape {
                    MaskShape::Linear { start, end } => {
                        *start = [start[0] + du, start[1] + dv];
                        *end = [end[0] + du, end[1] + dv];
                    }
                    MaskShape::Radial { center, .. } => {
                        *center = [center[0] + du, center[1] + dv];
                    }
                    // Brush and detected masks change by painting.
                    MaskShape::Brush { .. } | MaskShape::Detected { .. } => {}
                }
            }
            (
                Handle::RadialX | Handle::RadialY,
                MaskShape::Radial {
                    center,
                    radius,
                    angle,
                    ..
                },
            ) => {
                // Distance along the ellipse's own axis.
                let (dx, dy) = ((pu - center[0]) * w as f32, (pv - center[1]) * h as f32);
                let (s, c) = angle.to_radians().sin_cos();
                let (u, v) = (dx * c + dy * s, -dx * s + dy * c);
                if handle == Handle::RadialX {
                    radius[0] = (u.abs() / long).max(0.01);
                } else {
                    radius[1] = (v.abs() / long).max(0.01);
                }
            }
            _ => {}
        }
        last_label.set("Mask".into());
        set_mask(i, m);
    };
    let on_up = move |ev: web_sys::PointerEvent| {
        if drag.get_value().is_none() {
            return;
        }
        ev.stop_propagation();
        drag.set_value(None);
        // Painting continues stroke after stroke; shapes are drawn once.
        if ui.drawing.get_untracked() != Some(Drawing::Brush) {
            ui.drawing.set(None);
        }
    };

    // The pointer was taken away (a second finger, the system): not a stroke after all.
    let on_cancel = move |_: web_sys::PointerEvent| {
        if let Some((Handle::New(_), _)) = drag.get_value() {
            ui.selected.set(None);
        }
        drag.set_value(None);
        ui.cursor.set(None);
    };

    // The selected mask's outline and handles, in box pixels.
    let shapes = move || {
        let i = ui.selected.get()?;
        let m = settings.with(|s| s.masks.get(i).cloned())?;
        let (w, h) = photo.get();
        let k = framing.get().k;
        let angle = crop.get().angle as f64;
        Some(match m.shape {
            MaskShape::Brush { strokes } | MaskShape::Detected { strokes, .. } => {
                let long = w.max(h);
                strokes
                    .into_iter()
                    .map(|s| {
                        let pts: Vec<String> = s
                            .points
                            .iter()
                            .map(|p| {
                                let (x, y) = screen(p[0] as f64, p[1] as f64);
                                format!("{x:.1},{y:.1}")
                            })
                            .collect();
                        let width = 2.0 * s.radius as f64 * long * k;
                        let class = if s.erase {
                            "brush-stroke erase"
                        } else {
                            "brush-stroke"
                        };
                        // A dot for single-point strokes.
                        let d = if pts.len() == 1 {
                            format!("M{} l0.01,0", pts[0])
                        } else {
                            format!("M{}", pts.join(" L"))
                        };
                        view! { <path class=class d=d stroke-width=width /> }
                    })
                    .collect_view()
                    .into_any()
            }
            MaskShape::Linear { start, end } => {
                let a = screen(start[0] as f64, start[1] as f64);
                let b = screen(end[0] as f64, end[1] as f64);
                let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let len = (dx * dx + dy * dy).sqrt().max(1e-6);
                let (nx, ny) = (-dy / len * 3000.0, dx / len * 3000.0);
                let line = |p: (f64, f64), class: &'static str| {
                    view! {
                        <line class=class x1=p.0 - nx y1=p.1 - ny x2=p.0 + nx y2=p.1 + ny />
                    }
                };
                view! {
                    {line(a, "mask-line")}
                    {line(mid, "mask-line faint")}
                    {line(b, "mask-line")}
                    <line class="mask-axis" x1=a.0 y1=a.1 x2=b.0 y2=b.1 />
                    <circle class="mask-hit" data-handle="start" cx=a.0 cy=a.1 r="22" />
                    <circle class="mask-handle" data-handle="start" cx=a.0 cy=a.1 r="7" />
                    <circle class="mask-hit" data-handle="end" cx=b.0 cy=b.1 r="22" />
                    <circle class="mask-handle end" data-handle="end" cx=b.0 cy=b.1 r="6" />
                    <circle class="mask-hit" data-handle="move" cx=mid.0 cy=mid.1 r="22" />
                    <circle class="mask-handle pin" data-handle="move" cx=mid.0 cy=mid.1 r="6" />
                }
                .into_any()
            }
            MaskShape::Radial {
                center,
                radius,
                angle: a,
                feather,
            } => {
                let c = screen(center[0] as f64, center[1] as f64);
                let long = w.max(h);
                let (rx, ry) = (radius[0] as f64 * long * k, radius[1] as f64 * long * k);
                let rot = a as f64 + angle;
                let (s, co) = rot.to_radians().sin_cos();
                let hx = (c.0 + rx * co, c.1 + rx * s);
                let hy = (c.0 - ry * s, c.1 + ry * co);
                let inner = 1.0 - feather as f64;
                view! {
                    <ellipse class="mask-line" cx=c.0 cy=c.1 rx=rx ry=ry
                        transform=format!("rotate({rot} {} {})", c.0, c.1) />
                    <ellipse class="mask-line faint" cx=c.0 cy=c.1 rx=rx * inner ry=ry * inner
                        transform=format!("rotate({rot} {} {})", c.0, c.1) />
                    <circle class="mask-hit" data-handle="move" cx=c.0 cy=c.1 r="22" />
                    <circle class="mask-handle pin" data-handle="move" cx=c.0 cy=c.1 r="7" />
                    <circle class="mask-hit" data-handle="rx" cx=hx.0 cy=hx.1 r="22" />
                    <circle class="mask-handle" data-handle="rx" cx=hx.0 cy=hx.1 r="6" />
                    <circle class="mask-hit" data-handle="ry" cx=hy.0 cy=hy.1 r="22" />
                    <circle class="mask-handle" data-handle="ry" cx=hy.0 cy=hy.1 r="6" />
                }
                .into_any()
            }
        })
    };

    view! {
        <div class="mask-layer" node_ref=root
            class:drawing=move || ui.drawing.get().is_some()
            on:pointerleave=move |_| ui.cursor.set(None)
            on:pointerdown=on_down on:pointermove=on_move on:pointerup=on_up
            on:pointercancel=on_cancel
            on:click=|ev| ev.stop_propagation()>
            <svg class="mask-svg">
                {shapes}
                {move || {
                    let painting = ui.drawing.get() == Some(Drawing::Brush);
                    let (x, y) = ui.cursor.get()?;
                    let (w, h) = photo.get();
                    let r = ui.brush_radius.get() as f64 * w.max(h) * framing.get().k;
                    painting.then(|| view! {
                        <circle class="brush-cursor" cx=x cy=y r=r />
                        <circle class="brush-cursor inner" cx=x cy=y r=r * (1.0 - ui.brush_feather.get() as f64) />
                    })
                }}
            </svg>
        </div>
    }
}

/// The panel section: add, select, adjust and delete masks.
#[component]
pub fn MasksPanel(
    ui: MaskUi,
    settings: RwSignal<DevelopSettings>,
    last_label: RwSignal<String>,
    photo: Signal<Option<PhotoId>>,
    touch: Memo<bool>,
) -> impl IntoView {
    let count = move || settings.with(|s| s.masks.len());
    let selected_mask = move || {
        let i = ui.selected.get()?;
        settings.with(|s| s.masks.get(i).cloned()).map(|m| (i, m))
    };
    let add_detected = move |target: Target| {
        last_label.set(format!("Select {}", target.label().to_lowercase()));
        let mut index = 0;
        settings.update(|s| {
            s.masks.push(Mask {
                shape: MaskShape::detected(target),
                invert: false,
                adjust: LocalAdjust {
                    exposure: if target == Target::Sky { -0.3 } else { 0.3 },
                    ..Default::default()
                },
            });
            index = s.masks.len() - 1;
        });
        ui.drawing.set(None);
        ui.selected.set(Some(index));
    };
    // What the selected detected mask's detection is doing (it's fetched, and made on
    // the server, on first use).
    let detections = RwSignal::from(crate::detect::changed());
    let detection_note = move || {
        detections.track();
        let (_, m) = selected_mask()?;
        let what = m.shape.detect()?;
        let target = what.target;
        let lens = settings.with(|s| s.lens_correction);
        Some(match crate::detect::status(photo.get()?, what, lens) {
            crate::detect::Status::Loading => match target {
                Target::Subject => "Finding the subject…".to_owned(),
                Target::Sky => "Finding the sky…".to_owned(),
                t if t.is_landscape() => {
                    "Reading the landscape… (a second or two the first time)".to_owned()
                }
                _ => "Finding people… (a few seconds the first time)".to_owned(),
            },
            crate::detect::Status::Failed(e) => e,
            crate::detect::Status::Ready(a) => {
                let covered = a.data.iter().filter(|v| **v > 0.5).count();
                // People parts can be tiny (teeth in a group photo): any will do.
                let none = if target.is_people() {
                    covered < 16
                } else {
                    covered * 500 < a.data.len()
                };
                if none && what.person.is_some() {
                    format!(
                        "No {} found on this person. Paint to add to the mask.",
                        target.label().to_lowercase()
                    )
                } else if none {
                    format!("No {} found. Paint to add to the mask.", target.name())
                } else {
                    if touch.get() {
                        "Add or Subtract, then paint on the photo.".to_owned()
                    } else {
                        "Paint to add to the mask; Alt (or Erase) to subtract.".to_owned()
                    }
                }
            }
        })
    };
    let start = move |kind: Drawing| {
        ui.drawing.set(Some(kind));
        ui.selected.set(None);
    };
    let update = move |label: &str, f: &dyn Fn(&mut Mask)| {
        let Some(i) = ui.selected.get_untracked() else {
            return;
        };
        last_label.set(label.to_owned());
        settings.update(|s| {
            if let Some(m) = s.masks.get_mut(i) {
                f(m);
            }
        });
    };
    // People masks: everyone, or one person (picked by face).
    let people_mask = move || {
        selected_mask()
            .and_then(|(_, m)| m.shape.detect())
            .filter(|d| d.target.is_people())
    };
    let set_person = move |person: Option<[f32; 2]>| {
        let label = if person.is_some() {
            "Select one person"
        } else {
            "Select everyone"
        };
        update(label, &move |m| {
            if let MaskShape::Detected { person: p, .. } = &mut m.shape {
                *p = person;
            }
        });
    };
    let person_picker = move || {
        detections.track();
        let what = people_mask()?;
        let lens = settings.with(|s| s.lens_correction);
        let id = photo.get()?;
        let (faces, aspect) = match crate::detect::faces(id, lens) {
            crate::detect::Faces::Ready(f, a) => (f, a),
            crate::detect::Faces::Loading => {
                return Some(view! { <p class="dev-hint">"Finding faces…"</p> }.into_any());
            }
            crate::detect::Faces::Failed(e) => {
                return Some(view! { <p class="dev-hint">{e}</p> }.into_any());
            }
        };
        if faces.is_empty() {
            return None;
        }
        // The chosen face: the one nearest the mask's point (it's on that person).
        let chosen = what.person.and_then(|[px, py]| {
            (0..faces.len()).min_by(|&a, &b| {
                let d = |f: &[f32; 4]| {
                    let (cx, cy) = (f[0] + f[2] / 2.0, f[1] + f[3] / 2.0);
                    ((cx - px) * aspect).powi(2) + (cy - py).powi(2)
                };
                d(&faces[a]).total_cmp(&d(&faces[b]))
            })
        });
        // The photo uncropped, unedited, as the chips' backdrop.
        let backdrop = safelight_protocol::render_url(id, 640, Some(&DevelopSettings::default()));
        let chips = faces
            .iter()
            .enumerate()
            .map(|(k, f)| {
                let center = [f[0] + f[2] / 2.0, f[1] + f[3] / 2.0];
                let style = face_style(&backdrop, f, aspect);
                view! {
                    <button class="face-chip" class:on=move || chosen == Some(k)
                        title=format!("Person {} only", k + 1)
                        style=style
                        on:click=move |_| set_person(Some(center))></button>
                }
            })
            .collect_view();
        Some(
            view! {
                <div class="person-pick">
                    <button class="face-chip everyone" class:on=move || chosen.is_none()
                        title="Everyone in the photo"
                        on:click=move |_| set_person(None)>"All"</button>
                    {chips}
                </div>
            }
            .into_any(),
        )
    };
    let slider = move |label: &'static str,
                       min: f32,
                       max: f32,
                       step: f32,
                       get: fn(&Mask) -> f32,
                       set: fn(&mut Mask, f32)| {
        view! {
            <div class="dev-slider">
                <label title="Double-click to reset"
                    on:dblclick=move |_| update(&format!("Mask {label}"), &|m| set(m, 0.0))>
                    <span>{label}</span>
                    <span class="value">{move || selected_mask().map(|(_, m)| {
                        let v = get(&m);
                        if step < 1.0 { format!("{v:+.2}") } else if v.abs() < 0.5 { "0".into() } else { format!("{v:+.0}") }
                    })}</span>
                </label>
                <input type="range" min=min max=max step=step aria-label=label
                    prop:value=move || selected_mask().map(|(_, m)| get(&m)).unwrap_or(0.0).to_string()
                    on:input=move |ev| {
                        if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                            update(&format!("Mask {label}"), &|m| set(m, v));
                        }
                    } />
            </div>
        }
    };
    view! {
        <details class="dev-section" open=move || { touch.get() || count() > 0 }>
            <summary>
                "Masks"
                <span class="mini-group">
                    <button class="mini" title="Draw a linear gradient: drag across the photo"
                        disabled=move || { count() >= MAX_MASKS }
                        class:on=move || ui.drawing.get() == Some(Drawing::Linear)
                        on:click=move |ev| { ev.prevent_default(); start(Drawing::Linear) }>"+ Linear"</button>
                    <button class="mini" title="Paint a mask with a brush (hold Alt to erase)"
                        disabled=move || { count() >= MAX_MASKS }
                        on:click=move |ev| {
                            ev.prevent_default();
                            last_label.set("Add brush mask".into());
                            let mut index = 0;
                            settings.update(|s| {
                                s.masks.push(Mask {
                                    shape: MaskShape::Brush { strokes: Vec::new() },
                                    invert: false,
                                    adjust: LocalAdjust { exposure: 0.5, ..Default::default() },
                                });
                                index = s.masks.len() - 1;
                            });
                            ui.selected.set(Some(index));
                            ui.drawing.set(Some(Drawing::Brush));
                        }>"+ Brush"</button>
                    <button class="mini" title="Draw a radial mask: drag out from the center"
                        disabled=move || { count() >= MAX_MASKS }
                        class:on=move || ui.drawing.get() == Some(Drawing::Radial)
                        on:click=move |ev| { ev.prevent_default(); start(Drawing::Radial) }>"+ Radial"</button>
                    <button class="mini" title="Select the photo's subject (people, animals, objects in focus)"
                        disabled=move || { count() >= MAX_MASKS }
                        on:click=move |ev| { ev.prevent_default(); add_detected(Target::Subject) }>"+ Subject"</button>
                    <button class="mini" title="Select the sky"
                        disabled=move || { count() >= MAX_MASKS }
                        on:click=move |ev| { ev.prevent_default(); add_detected(Target::Sky) }>"+ Sky"</button>
                    <select class="mini people-pick" title="Select a part of the people in the photo"
                        disabled=move || { count() >= MAX_MASKS }
                        on:click=|ev| ev.stop_propagation()
                        on:change=move |ev| {
                            let v = event_target_value(&ev);
                            if let Some(t) = Target::from_name(&v) {
                                add_detected(t);
                            }
                            if let Some(el) = ev.target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlSelectElement>(t).ok()) {
                                el.set_value("");
                            }
                        }>
                        <option value="" selected>"+ People"</option>
                        {Target::PEOPLE.into_iter().map(|t| view! { <option value=t.name()>{t.label()}</option> }).collect_view()}
                    </select>
                    <select class="mini people-pick" title="Select water, vegetation, mountains, buildings or ground"
                        disabled=move || { count() >= MAX_MASKS }
                        on:click=|ev| ev.stop_propagation()
                        on:change=move |ev| {
                            let v = event_target_value(&ev);
                            if let Some(t) = Target::from_name(&v) {
                                add_detected(t);
                            }
                            if let Some(el) = ev.target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlSelectElement>(t).ok()) {
                                el.set_value("");
                            }
                        }>
                        <option value="" selected>"+ Landscape"</option>
                        {Target::LANDSCAPE.into_iter().map(|t| view! { <option value=t.name()>{t.label()}</option> }).collect_view()}
                    </select>
                </span>
            </summary>
            <Show when=move || ui.drawing.get().is_some()>
                <p class="dev-hint">{move || match ui.drawing.get() {
                    Some(Drawing::Linear) => "Drag across the photo: full effect where you start, none where you let go.",
                    Some(Drawing::Brush) if touch.get() => "Paint with one finger; two fingers zoom and move the photo.",
                    Some(Drawing::Brush) => "Paint on the photo. Hold Alt (or check Erase) to erase.",
                    _ => "Drag out from the center of the area.",
                }}</p>
            </Show>
            <ul class="dev-list">
                {move || settings.with(|s| s.masks.clone()).into_iter().enumerate().map(|(i, m)| view! {
                    <li class:current=move || ui.selected.get() == Some(i)>
                        <button class="dev-item"
                            on:click=move |_| ui.selected.update(|sel| *sel = if *sel == Some(i) { None } else { Some(i) })>
                            <span>{mask_name(&m, i)}</span>
                        </button>
                        <button class="dev-x" title="Delete mask"
                            on:click=move |_| {
                                last_label.set("Delete mask".into());
                                ui.selected.set(None);
                                settings.update(|s| { if i < s.masks.len() { s.masks.remove(i); } });
                            }>"×"</button>
                    </li>
                }).collect_view()}
            </ul>
            <Show when=move || selected_mask().is_some()>
                <div class="mask-controls">
                {person_picker}
                {slider("Exposure", -4.0, 4.0, 0.05, |m| m.adjust.exposure, |m, v| m.adjust.exposure = v)}
                {slider("Contrast", -100.0, 100.0, 1.0, |m| m.adjust.contrast, |m, v| m.adjust.contrast = v)}
                {slider("Highlights", -100.0, 100.0, 1.0, |m| m.adjust.highlights, |m, v| m.adjust.highlights = v)}
                {slider("Shadows", -100.0, 100.0, 1.0, |m| m.adjust.shadows, |m, v| m.adjust.shadows = v)}
                {slider("Temperature", -100.0, 100.0, 1.0, |m| m.adjust.temperature, |m, v| m.adjust.temperature = v)}
                {slider("Tint", -100.0, 100.0, 1.0, |m| m.adjust.tint, |m, v| m.adjust.tint = v)}
                {slider("Saturation", -100.0, 100.0, 1.0, |m| m.adjust.saturation, |m, v| m.adjust.saturation = v)}
                {slider("Clarity", -100.0, 100.0, 1.0, |m| m.adjust.clarity, |m, v| m.adjust.clarity = v)}
                {slider("Dehaze", -100.0, 100.0, 1.0, |m| m.adjust.dehaze, |m, v| m.adjust.dehaze = v)}
                <div class="mask-color">
                    {slider("Color", 0.0, 359.0, 1.0, |m| m.adjust.color_hue, |m, v| m.adjust.color_hue = v)}
                    <span class="hue-swatch" style=move || selected_mask().map(|(_, m)| format!(
                        "background: hsl({}deg 80% 50% / {})", m.adjust.color_hue,
                        0.15 + 0.85 * m.adjust.color_saturation / 100.0)).unwrap_or_default()></span>
                </div>
                {slider("Color amount", 0.0, 100.0, 1.0, |m| m.adjust.color_saturation, |m, v| m.adjust.color_saturation = v)}
                <Show when=move || matches!(selected_mask(), Some((_, Mask { shape: MaskShape::Radial { .. }, .. })))>
                    {slider("Feather", 0.0, 100.0, 1.0,
                        |m| match m.shape { MaskShape::Radial { feather, .. } => feather * 100.0, _ => 0.0 },
                        |m, v| if let MaskShape::Radial { feather, .. } = &mut m.shape { *feather = (v / 100.0).max(0.01) })}
                    {slider("Angle", -90.0, 90.0, 1.0,
                        |m| match m.shape { MaskShape::Radial { angle, .. } => angle, _ => 0.0 },
                        |m, v| if let MaskShape::Radial { angle, .. } = &mut m.shape { *angle = v })}
                </Show>
                {move || detection_note().map(|t| view! { <p class="dev-hint">{t}</p> })}
                <Show when=move || matches!(selected_mask(), Some((_, Mask { shape: MaskShape::Detected { .. }, .. })))>
                    <label class="dev-check">
                        <input type="checkbox" prop:checked=move || ui.show_detection.get()
                            on:change=move |ev| ui.show_detection.set(event_target_checked(&ev)) />
                        <span>"Show selection"</span>
                    </label>
                </Show>
                <Show when=move || selected_mask().is_some_and(|(_, m)| m.shape.uses_alpha())>
                    <div class="brush-tools" class:painting=move || ui.drawing.get() == Some(Drawing::Brush)>
                    // Touch: one tap to paint more in, or out.
                    <div class="brush-options touch-only">
                        {[(false, "Add"), (true, "Subtract")].into_iter().map(|(erase, label)| {
                            let on = move || ui.drawing.get() == Some(Drawing::Brush) && ui.brush_erase.get() == erase;
                            view! {
                                <button class:on=on aria-pressed=move || on().to_string() on:click=move |_| {
                                    if untrack(on) {
                                        ui.drawing.set(None);
                                    } else {
                                        ui.brush_erase.set(erase);
                                        ui.drawing.set(Some(Drawing::Brush));
                                    }
                                }>{label}</button>
                            }
                        }).collect_view()}
                    </div>
                    <div class="brush-options not-touch">
                        <button class:on=move || ui.drawing.get() == Some(Drawing::Brush)
                            on:click=move |_| ui.drawing.update(|d| *d = if *d == Some(Drawing::Brush) { None } else { Some(Drawing::Brush) })>
                            {move || if ui.drawing.get() == Some(Drawing::Brush) { "Painting" } else { "Paint" }}
                        </button>
                        <label class="dev-check">
                            <input type="checkbox" prop:checked=move || ui.brush_erase.get()
                                on:change=move |ev| ui.brush_erase.set(event_target_checked(&ev)) />
                            <span>"Erase"</span>
                        </label>
                    </div>
                    <div class="dev-slider">
                        <label><span>"Brush size"</span>
                            <span class="value">{move || format!("{:.0}", ui.brush_radius.get() * 1000.0)}</span></label>
                        <input type="range" min="5" max="200" step="1"
                            prop:value=move || (ui.brush_radius.get() * 1000.0).to_string()
                            on:input=move |ev| { if let Ok(v) = event_target_value(&ev).parse::<f32>() { ui.brush_radius.set(v / 1000.0) } } />
                    </div>
                    <div class="dev-slider">
                        <label><span>"Brush feather"</span>
                            <span class="value">{move || format!("{:.0}", ui.brush_feather.get() * 100.0)}</span></label>
                        <input type="range" min="0" max="100" step="1"
                            prop:value=move || (ui.brush_feather.get() * 100.0).to_string()
                            on:input=move |ev| { if let Ok(v) = event_target_value(&ev).parse::<f32>() { ui.brush_feather.set(v / 100.0) } } />
                    </div>
                    </div>
                </Show>
                <label class="dev-check">
                    <input type="checkbox"
                        prop:checked=move || selected_mask().is_some_and(|(_, m)| m.invert)
                        on:change=move |ev| {
                            let on = event_target_checked(&ev);
                            update("Invert mask", &|m| m.invert = on);
                        } />
                    <span>"Invert"</span>
                </label>
                <div class="develop-actions">
                    <button on:click=move |_| {
                        ui.selected.set(None);
                        ui.drawing.set(None);
                    }>"Done"</button>
                </div>
                </div>
            </Show>
        </details>
    }
}

/// CSS for a face chip: `backdrop` (the whole displayed photo) scaled and placed so a
/// square around the face fills the chip. `face` is in fractions of the photo,
/// `aspect` its width / height.
fn face_style(backdrop: &str, face: &[f32; 4], aspect: f32) -> String {
    // In photo-height units, so the square is square.
    let (cx, cy) = ((face[0] + face[2] / 2.0) * aspect, face[1] + face[3] / 2.0);
    let side = 1.5 * (face[2] * aspect).max(face[3]);
    let (bw, bh) = (side / aspect, side);
    let (bx, by) = ((cx - side / 2.0) / aspect, cy - side / 2.0);
    // background-position percentages line up p% of the image with p% of the chip.
    let pos = |start: f32, size: f32| {
        if (1.0 - size).abs() < 1e-4 {
            0.0
        } else {
            start / (1.0 - size) * 100.0
        }
    };
    format!(
        "background-image:url('{backdrop}');background-size:{:.2}% {:.2}%;background-position:{:.2}% {:.2}%",
        100.0 / bw,
        100.0 / bh,
        pos(bx, bw),
        pos(by, bh)
    )
}
