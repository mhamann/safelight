//! Develop view: the photo re-rendered live as sliders move.
//!
//! Two renderers, same pipeline:
//! - **GPU** (WebGPU): once the photo's editing proxy has downloaded (~8 MB, cached by
//!   the browser), every change is one draw call on the next animation frame.
//! - **Server**: used until the proxy arrives, and always when WebGPU is unavailable
//!   or turned off. Latest-wins: while one render is loading, newer requests replace
//!   each other and only the newest is sent next, so the image never lags the sliders
//!   by more than one frame. 1280 px while a slider moves (~15 ms server time), 2560 px
//!   once it rests.
//!
//! Either way the edit is saved after the sliders rest.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_protocol::{
    DevelopInfo, DevelopSettings, Request, Response, WhiteBalance, render_url,
};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::api;
use crate::crop_view::{self, CropOverlay, Framing};
use crate::develop_panels::{GroupForm, HistoryPanel, PhotoHistory, PresetsPanel, load_history};
use crate::develop_touch::{self, Rail, Section, TopBar};
use crate::gestures::{self, Actions, ViewShift};
use crate::gpu::{self, CanvasRenderer};
use crate::histogram_view::HistogramView;
use crate::masks_view::{MaskOverlay, MaskUi, MasksPanel};
use crate::spots_view::{SpotOverlay, SpotUi, SpotsPanel};
use crate::state::App;
use crate::state::DevelopCommand;
use crate::zoom_view::ZoomView;
use safelight_pipeline::Crop;
use safelight_pipeline::histogram::Histogram;
use safelight_pipeline::{CURRENT_PROCESS, ProfileChoice};
use safelight_protocol::{PresetInfo, SettingGroups};

const DRAG_WIDTH: u32 = 1280;
const FULL_WIDTH: u32 = 2560;
const SETTLE_MS: i32 = 200;
const SAVE_MS: i32 = 700;
const MIN_KELVIN: f32 = 2000.0;
const MAX_KELVIN: f32 = 12000.0;
const RENDERER_KEY: &str = "safelight.renderer";
/// Padding around the photo in the image box (CSS px)...
const IMAGE_PAD: f64 = 16.0;
/// ...on touch screens, where room is short...
const TOUCH_PAD: f64 = 8.0;
/// ...except while cropping: the corners stay clear of the screen's edge, where a swipe
/// means something to the system.
const TOUCH_CROP_PAD: f64 = 26.0;

/// Which renderer draws the image.
#[derive(Debug, Clone, PartialEq)]
enum Gpu {
    /// Turned off by the user (stored in localStorage).
    Off,
    /// WebGPU can't be used here; the reason is shown.
    Unavailable(String),
    /// Downloading/decoding the proxy for this photo (server renders meanwhile).
    Loading(PhotoId),
    /// The proxy for this photo is on the GPU.
    Ready(PhotoId),
    /// The proxy for this photo failed; the server renders it.
    Failed(PhotoId, String),
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

/// Whether the user wants GPU rendering (on unless turned off).
pub(crate) fn gpu_preferred() -> bool {
    storage()
        .and_then(|s| s.get_item(RENDERER_KEY).ok()?)
        .is_none_or(|v| v != "server")
}

fn set_gpu_preferred(on: bool) {
    if let Some(s) = storage() {
        let _ = s.set_item(RENDERER_KEY, if on { "gpu" } else { "server" });
    }
}

fn log(msg: &str) {
    web_sys::console::log_1(&msg.into());
}

fn now_ms() -> f64 {
    js_sys::Date::now()
}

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
pub(crate) struct Loader {
    inner: Rc<RefCell<LoaderState>>,
}

#[derive(Default)]
struct LoaderState {
    busy: bool,
    next: Option<(String, OnLoad)>,
}

/// Called with each image as it finishes loading (with its own request's callback).
pub(crate) type OnLoad = Rc<dyn Fn(&web_sys::HtmlImageElement)>;

impl Loader {
    pub(crate) fn request(&self, url: String, shown: RwSignal<String>, on_load: OnLoad) {
        {
            let mut s = self.inner.borrow_mut();
            if s.busy {
                s.next = Some((url, on_load));
                return;
            }
            s.busy = true;
        }
        let Ok(img) = web_sys::HtmlImageElement::new() else {
            return;
        };
        let loader = self.clone();
        let done_url = url.clone();
        let loaded = img.clone();
        let done = Closure::once_into_js(move || {
            shown.set(done_url);
            if loaded.complete() && loaded.natural_width() > 0 {
                on_load(&loaded);
            }
            let next = {
                let mut s = loader.inner.borrow_mut();
                s.busy = false;
                s.next.take()
            };
            if let Some((next, next_on_load)) = next {
                loader.request(next, shown, next_on_load);
            }
        });
        img.set_onload(Some(done.unchecked_ref()));
        img.set_onerror(Some(done.unchecked_ref()));
        img.set_src(&url);
    }
}

/// Ask the GPU for a histogram of what it last drew. If one is already being read back,
/// ask again when it arrives (the edit has moved on since).
fn request_gpu_histogram(
    renderer: Rc<RefCell<CanvasRenderer>>,
    out: RwSignal<Option<Histogram>>,
    again: Rc<Cell<bool>>,
) {
    let (r, a) = (renderer.clone(), again.clone());
    let started = renderer.borrow().request_histogram(move |h| {
        if let Some(h) = h {
            out.set(Some(h));
        }
        if a.replace(false) {
            request_gpu_histogram(r, out, a);
        }
    });
    if !started {
        again.set(true);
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
    let pending_save = StoredValue::new(None::<PhotoId>);
    let photo = Memo::new(move |_| {
        let index = app.focus.get()?;
        app.items.with(|items| items.get(index).map(|i| i.id))
    });
    let gpu_state = RwSignal::new(if gpu_preferred() {
        Gpu::Loading(0)
    } else {
        Gpu::Off
    });
    let canvas_ref = NodeRef::<leptos::html::Canvas>::new();
    let canvas: StoredValue<Option<Rc<RefCell<CanvasRenderer>>>, LocalStorage> =
        StoredValue::new_local(None);
    let frame_pending = StoredValue::new_local(Rc::new(Cell::new(false)));
    let histogram = RwSignal::new(None::<Histogram>);
    let history = RwSignal::new(None::<PhotoHistory>);
    // Undo/redo: saved states of this photo's edit in this session.
    let undo_stack = StoredValue::new(Vec::<DevelopSettings>::new());
    let redo_stack = StoredValue::new(Vec::<DevelopSettings>::new());
    let restoring = StoredValue::new(false);
    let syncing = RwSignal::new(false);
    // 100% zoom: center of the view (fractions of the photo).
    let zoom = RwSignal::new(None::<(f64, f64)>);
    // What the image shows: the edit (or the default look for "before"), always
    // uncropped: the crop is shown by framing the image (see `crop_view`), so editing it
    // never re-renders.
    let render_settings = Memo::new(move |_| {
        let mut s = if app.before.get() {
            DevelopSettings::default()
        } else {
            settings.get()
        };
        s.crop = Crop::FULL;
        s
    });
    // Crop tool: the crop being dragged (committed to `settings` on release) and the
    // aspect ratio it's locked to (width / height in pixels).
    let crop_draft = RwSignal::new(None::<Crop>);
    let mask_ui = MaskUi::new();
    let spot_ui = SpotUi::new();
    // A different photo: nothing selected or being drawn.
    Effect::new(move |_| {
        photo.track();
        mask_ui.selected.set(None);
        mask_ui.drawing.set(None);
        spot_ui.selected.set(None);
    });
    // Working on masks ends the spot tool.
    Effect::new(move |_| {
        if mask_ui.selected.get().is_some() || mask_ui.drawing.get().is_some() {
            app.spot_mode.set(false);
        }
    });
    on_cleanup(move || {
        let _ = app.spot_mode.try_set(false);
    });
    let aspect = RwSignal::new(None::<f64>);
    // Fingers: how far the photo is magnified in its box (0: fitted), and whether a
    // tool's stroke is under way, with the edit as it was before it.
    let shift = RwSignal::new(ViewShift::FIT);
    let stroke = StoredValue::new(None::<(PhotoId, DevelopSettings)>);
    let touch = Memo::new(move |_| app.form.get().touch);
    let panel = NodeRef::<leptos::html::Aside>::new();
    let image_ref = NodeRef::<leptos::html::Div>::new();
    let box_size = crate::util::observe_size(image_ref);
    let sync_status = RwSignal::new(None::<String>);
    let histogram_again = StoredValue::new_local(Rc::new(Cell::new(false)));
    let gpu_ready_for = move |id: PhotoId| {
        gpu_state
            .try_with_untracked(|g| *g == Gpu::Ready(id))
            .unwrap_or(false)
    };

    let current_settings = move || render_settings.get_untracked();

    // Draw on the next animation frame (coalescing every change made before it).
    let draw_gpu = move || {
        let pending = frame_pending.get_value();
        if pending.replace(true) {
            return;
        }
        let cb = Closure::once_into_js(move || {
            pending.set(false);
            let Some(renderer) = canvas.get_value() else {
                return;
            };
            let Some(id) = photo.get_untracked() else {
                return;
            };
            if !gpu_ready_for(id) || renderer.borrow().photo() != Some(id) {
                return;
            }
            // The render is of the whole photo; the histogram counts what the crop
            // keeps (the plan's crop is only for that).
            let mut s = current_settings();
            s.crop = crop_draft
                .get_untracked()
                .unwrap_or_else(|| settings.with_untracked(|s| s.crop));
            let drawn = renderer.borrow().draw(&s);
            match drawn {
                Ok(()) => request_gpu_histogram(renderer, histogram, histogram_again.get_value()),
                Err(e) => {
                    log(&format!("GPU draw failed, using server rendering: {e}"));
                    gpu_state.set(Gpu::Failed(id, e));
                }
            }
        });
        if let Some(w) = web_sys::window() {
            let _ = w.request_animation_frame(cb.unchecked_ref());
        }
    };

    // Get the photo's proxy onto the GPU (server rendering covers the wait).
    let load_gpu = move |id: PhotoId| {
        if matches!(gpu_state.get_untracked(), Gpu::Off | Gpu::Unavailable(_)) {
            return;
        }
        let lens = settings.with_untracked(|s| s.lens_correction);
        if canvas.get_value().is_some_and(|r| {
            let r = r.borrow();
            r.photo() == Some(id) && r.lens() == lens
        }) {
            gpu_state.set(Gpu::Ready(id));
            draw_gpu();
            return;
        }
        gpu_state.set(Gpu::Loading(id));
        leptos::task::spawn_local(async move {
            let renderer = match canvas.get_value() {
                Some(r) => r,
                None => {
                    let Some(el) = canvas_ref.get_untracked() else {
                        return;
                    };
                    match CanvasRenderer::new(el).await {
                        Ok(r) => {
                            let r = Rc::new(RefCell::new(r));
                            canvas.set_value(Some(r.clone()));
                            r
                        }
                        Err(e) => {
                            log(&format!("WebGPU unavailable, using server rendering: {e}"));
                            gpu_state.set(Gpu::Unavailable(e));
                            return;
                        }
                    }
                }
            };
            let started = now_ms();
            let proxy = gpu::load_proxy(id, lens).await;
            if let Ok(p) = &proxy {
                log(&format!(
                    "proxy {id}: {}×{} ready in {:.0} ms",
                    p.info.width,
                    p.info.height,
                    now_ms() - started
                ));
            }
            if photo.try_get_untracked().flatten() != Some(id)
                || gpu_state.try_get_untracked() != Some(Gpu::Loading(id))
                || settings.try_with_untracked(|s| s.lens_correction) != Some(lens)
                || !canvas
                    .try_get_value()
                    .flatten()
                    .is_some_and(|now| Rc::ptr_eq(&now, &renderer))
            {
                return; // moved on (turned off, or the GPU lost) meanwhile
            }
            match proxy {
                Ok(p) => {
                    let long = p.info.width.max(p.info.height) as f32;
                    let full = info.with_untracked(|i| {
                        i.as_ref()
                            .map(|d| d.full_width.max(d.full_height) as f32)
                            .unwrap_or(long)
                    });
                    renderer.borrow_mut().load(p);
                    renderer
                        .borrow()
                        .set_detail_scale((long / full.max(1.0)).min(1.0));
                    gpu_state.set(Gpu::Ready(id));
                    draw_gpu();
                }
                Err(e) => {
                    log(&format!(
                        "proxy for photo {id} failed, using server rendering: {e}"
                    ));
                    gpu_state.set(Gpu::Failed(id, e));
                }
            }
        });
    };

    // The GPU was taken away (the app was in the background): start over on a new one.
    // The server renders meanwhile.
    Effect::new(move |before: Option<u32>| {
        let n = gpu::lost().get();
        if before.is_some_and(|b| b != n) {
            canvas.set_value(None);
            if let Some(id) = info.with_untracked(|i| i.as_ref().map(|d| d.id)) {
                load_gpu(id);
            }
        }
        n
    });

    // Call off a tool's stroke under way: the edit is what it was before it.
    let drop_stroke = move || {
        let Some((id, before)) = stroke.try_update_value(Option::take).flatten() else {
            return;
        };
        crop_draft.set(None);
        if info.with_untracked(|i| i.as_ref().map(|d| d.id)) == Some(id)
            && settings.with_untracked(|s| *s != before)
        {
            settings.set(before);
        }
        let (spots, masks) = settings.with_untracked(|s| (s.spots.len(), s.masks.len()));
        spot_ui.selected.update(|i| *i = i.filter(|i| *i < spots));
        mask_ui.selected.update(|i| *i = i.filter(|i| *i < masks));
    };

    // Save the waiting edit now. It's sent after the sliders rest, or right away when
    // the focus moves to another photo or Develop closes, so a quick edit just before
    // switching isn't lost.
    let save_now = move || {
        let Some(id) = pending_save.try_update_value(Option::take).flatten() else {
            return;
        };
        // Undo/redo manage the stacks themselves.
        let was_restoring = restoring.get_value();
        restoring.set_value(false);
        let current = settings.get_untracked();
        let previous = saved.get_untracked();
        if current == previous {
            return;
        }
        if !was_restoring {
            undo_stack.update_value(|u| u.push(previous));
            redo_stack.update_value(Vec::clear);
        }
        saved.set(current.clone());
        let req = Request::SetDevelop {
            ids: vec![id],
            settings: current,
            label: Some(last_label.get_untracked()),
        };
        leptos::task::spawn_local(async move {
            if api::request(req).await.is_ok() {
                load_history(id, history, photo);
            }
        });
    };

    // Load the edit whenever the focused photo changes (or someone pastes onto it).
    Effect::new(move |_| {
        let Some(id) = photo.get() else { return };
        app.develop_reload.track();
        drop_stroke();
        // `settings` still holds the previous photo's edit: send it before it's replaced.
        // (A reload of the same photo means a paste landed on it, which wins.)
        if pending_save.get_value().is_some_and(|p| p != id) {
            save_now();
        }
        info.set(None);
        leptos::task::spawn_local(async move {
            if let Ok(Response::Develop(d)) = api::request(Request::GetDevelop { id }).await
                && photo.get_untracked() == Some(d.id)
            {
                settings.set(d.settings.clone());
                saved.set(d.settings.clone());
                zoom.set(None);
                undo_stack.set_value(Vec::new());
                redo_stack.set_value(Vec::new());
                restoring.set_value(false);
                let id = d.id;
                info.set(Some(d));
                load_gpu(id);
                load_history(id, history, photo);
            }
        });
    });

    // The edit changed elsewhere (another device, the assistant): take it, unless
    // there are changes here not saved yet (those win; they'll be saved over it).
    // Our own saves come back as the same settings and change nothing.
    Effect::new(move |prev: Option<()>| {
        app.develop_changed.track();
        if prev.is_none() {
            return;
        }
        let Some(id) = photo.get_untracked() else {
            return;
        };
        leptos::task::spawn_local(async move {
            let Ok(Response::Develop(d)) = api::request(Request::GetDevelop { id }).await else {
                return;
            };
            if photo.get_untracked() != Some(id) {
                return;
            }
            let unsaved = settings.with_untracked(|s| saved.with_untracked(|v| s != v));
            if !unsaved && saved.with_untracked(|v| *v != d.settings) {
                // Undoable like any change.
                undo_stack.update_value(|u| u.push(saved.get_untracked()));
                redo_stack.set_value(Vec::new());
                settings.set(d.settings.clone());
                saved.set(d.settings);
                load_history(id, history, photo);
            }
        });
    });

    // Lens corrections change the pixels themselves: load the matching proxy.
    let lens_on = Memo::new(move |_| settings.with(|s| s.lens_correction));
    Effect::new(move |prev: Option<bool>| {
        let on = lens_on.get();
        if prev.is_some_and(|p| p != on)
            && let Some(id) = info.with_untracked(|i| i.as_ref().map(|d| d.id))
        {
            load_gpu(id);
        }
        on
    });

    let render = move |id: PhotoId, width: u32| {
        let s = current_settings();
        // Server renders feed the histogram only while the GPU isn't showing the photo.
        let on_load: OnLoad = Rc::new(move |img: &web_sys::HtmlImageElement| {
            let crop = crop_draft
                .get_untracked()
                .unwrap_or_else(|| settings.with_untracked(|s| s.crop));
            if !gpu_ready_for(id)
                && let Some(h) = crate::histogram_view::from_image(img, &crop)
            {
                histogram.set(Some(h));
            }
        });
        loader.with_value(|l| l.request(render_url(id, width, Some(&s)), shown, on_load));
    };

    // A new crop changes what the histogram counts (GPU: redraw, it's cheap).
    Effect::new(move |_| {
        let _ = crop_draft.get();
        let _ = settings.with(|s| s.crop);
        if let Some(id) = photo.get_untracked()
            && gpu_ready_for(id)
        {
            draw_gpu();
        }
    });

    // Re-render on every change (GPU: next frame; server: small now, full size once
    // things settle).
    let detections = crate::detect::changed();
    Effect::new(move |_| {
        render_settings.track();
        detections.track();
        let Some(d) = info.get() else { return };
        if gpu_ready_for(d.id) {
            draw_gpu();
        } else {
            render(d.id, DRAG_WIDTH);
            let ticket = settle_ticket.get_untracked().wrapping_add(1);
            settle_ticket.set(ticket);
            crate::util::set_timeout(SETTLE_MS, move || {
                if settle_ticket.try_get_untracked() == Some(ticket) && !gpu_ready_for(d.id) {
                    render(d.id, FULL_WIDTH);
                }
            });
        }
    });
    // Save once the sliders rest.
    Effect::new(move |_| {
        settings.track();
        let Some(d) = info.get() else { return };
        pending_save.set_value(Some(d.id));
        let ticket = save_ticket.get_untracked().wrapping_add(1);
        save_ticket.set(ticket);
        crate::util::set_timeout(SAVE_MS, move || {
            // (A stroke under way isn't an edit yet: a second finger may call it off.
            // Its end saves it.)
            if save_ticket.try_get_untracked() == Some(ticket) && stroke.with_value(Option::is_none)
            {
                save_now();
            }
        });
    });
    // Leaving Develop with an edit still waiting: save it now (without a stroke that
    // isn't finished).
    on_cleanup(move || {
        drop_stroke();
        save_now();
    });

    // Falling back from the GPU mid-edit: the server image may be stale, so refresh it.
    Effect::new(move |prev: Option<bool>| {
        let on_gpu = info.with(|i| {
            i.as_ref()
                .is_some_and(|d| gpu_state.with(|g| *g == Gpu::Ready(d.id)))
        });
        if prev == Some(true)
            && !on_gpu
            && let Some(d) = info.get_untracked()
        {
            render(d.id, FULL_WIDTH);
        }
        on_gpu
    });

    let undo = move || {
        let current = settings.get_untracked();
        let base = saved.get_untracked();
        // Unsaved changes undo to the last saved state first (but a pending undo/redo
        // isn't "unsaved changes": it's already a step in the stacks).
        let target = if current != base && !restoring.get_value() {
            Some(base)
        } else {
            undo_stack.try_update_value(Vec::pop).flatten()
        };
        if let Some(target) = target {
            redo_stack.update_value(|r| r.push(current));
            restoring.set_value(true);
            last_label.set("Undo".into());
            settings.set(target);
        }
    };
    let redo = move || {
        if let Some(target) = redo_stack.try_update_value(Vec::pop).flatten() {
            undo_stack.update_value(|u| u.push(settings.get_untracked()));
            restoring.set_value(true);
            last_label.set("Redo".into());
            settings.set(target);
        }
    };
    let can_undo = move || {
        settings.track();
        saved.track();
        settings.get_untracked() != saved.get_untracked()
            || undo_stack.with_value(|u| !u.is_empty())
    };
    let can_redo = move || {
        settings.track();
        redo_stack.with_value(|r| !r.is_empty())
    };
    let restore = Callback::new(move |(target, label): (DevelopSettings, String)| {
        last_label.set(label);
        settings.set(target);
    });
    let apply_preset = Callback::new(move |(preset, label): (PresetInfo, String)| {
        last_label.set(label);
        settings.update(|s| *s = preset.groups.apply(&preset.settings, s));
    });
    // Other selected photos (Sync applies the current settings to them).
    let sync_targets = move || {
        let current = photo.get();
        app.selection.with(|sel| {
            sel.iter()
                .copied()
                .filter(|id| Some(*id) != current)
                .collect::<Vec<_>>()
        })
    };
    let sync = Callback::new(move |(_, groups): (String, SettingGroups)| {
        syncing.set(false);
        let ids = sync_targets();
        let n = ids.len();
        let req = Request::ApplyDevelop {
            ids,
            settings: settings.get_untracked(),
            groups,
            label: Some("Sync settings".into()),
        };
        leptos::task::spawn_local(async move {
            let msg = match api::request(req).await {
                Ok(Response::Changed { count }) => format!(
                    "Synced: {count} of {n} photo{} changed",
                    if n == 1 { "" } else { "s" }
                ),
                Ok(_) => "Synced".to_owned(),
                Err(e) => format!("Sync failed: {e}"),
            };
            sync_status.set(Some(msg));
            crate::util::set_timeout(3000, move || sync_status.set(None));
        });
    });

    // Where the photo sits in the image box (see `crop_view`).
    let photo_size = Signal::derive(move || {
        info.with(|i| {
            i.as_ref()
                .map(|d| (d.width as f64, d.height as f64))
                .unwrap_or((1.0, 1.0))
        })
    });
    let shown_crop = Signal::derive(move || {
        crop_draft
            .get()
            .unwrap_or_else(|| settings.with(|s| s.crop))
    });
    let framing = Signal::derive(move || {
        let (bw, bh) = box_size.get();
        let pad = match (touch.get(), app.crop_mode.get()) {
            (false, _) => IMAGE_PAD,
            (true, false) => TOUCH_PAD,
            (true, true) => TOUCH_CROP_PAD,
        };
        let view = if app.crop_mode.get() {
            [0.0, 0.0, 1.0, 1.0]
        } else {
            crop_view::edges(&shown_crop.get())
        };
        let mut f = Framing::fit(
            ((bw - 2.0 * pad).max(1.0), (bh - 2.0 * pad).max(1.0)),
            photo_size.get(),
            view,
        );
        f.ox += pad;
        f.oy += pad;
        // Magnified about the middle of the box: everything drawn on the photo (masks,
        // spots) follows, since it's placed by this.
        let v = shift.get();
        f.k *= v.scale;
        f.ox = bw / 2.0 + (f.ox - bw / 2.0) * v.scale + v.x;
        f.oy = bh / 2.0 + (f.oy - bh / 2.0) * v.scale + v.y;
        f
    });
    let window_style = move || {
        let (bw, bh) = box_size.get();
        let (l, t, w, h) = if app.crop_mode.get() {
            (0.0, 0.0, bw, bh)
        } else {
            framing
                .get()
                .rect(photo_size.get(), crop_view::edges(&shown_crop.get()))
        };
        format!("left:{l}px;top:{t}px;width:{w}px;height:{h}px")
    };
    let frame_style = move || {
        let f = framing.get();
        let (w, h) = photo_size.get();
        let (wl, wt) = if app.crop_mode.get() {
            (0.0, 0.0)
        } else {
            let (l, t, _, _) = f.rect((w, h), crop_view::edges(&shown_crop.get()));
            (l, t)
        };
        format!(
            "left:{}px;top:{}px;width:{}px;height:{}px;transform:rotate({}deg)",
            f.ox - wl,
            f.oy - wt,
            w * f.k,
            h * f.k,
            shown_crop.get().angle
        )
    };

    // The point of the photo (fractions, in the crop's frame) at a place in the box, if
    // the crop keeps it.
    let photo_point = move |x: f64, y: f64| {
        let (u, v) = framing
            .get_untracked()
            .frame_at(photo_size.get_untracked(), x, y);
        let c = shown_crop.get_untracked();
        ((c.left as f64..=c.right as f64).contains(&u)
            && (c.top as f64..=c.bottom as f64).contains(&v))
        .then_some((u, v))
    };
    // How much 100% magnifies the fitted photo.
    let full_scale = move || {
        let k = framing.get_untracked().k / shift.get_untracked().scale;
        let dpr = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
        let full = info.with_untracked(|i| i.as_ref().map(|d| d.full_width as f64));
        let shown = photo_size.get_untracked().0 * k * dpr;
        full.map_or(gestures::MAX_SCALE, |f| f / shown.max(1.0))
    };
    // The size of what's shown when it's fitted in a box (all of the photo while
    // cropping).
    let fitted_size = move |(bw, bh): (f64, f64)| {
        let cropping = app.crop_mode.get_untracked();
        let [l, t, r, b] = if cropping {
            [0.0, 0.0, 1.0, 1.0]
        } else {
            crop_view::edges(&shown_crop.get_untracked())
        };
        let pad = 2.0 * if cropping { TOUCH_CROP_PAD } else { TOUCH_PAD };
        let (w, h) = photo_size.get_untracked();
        let (w, h) = ((r - l) * w, (b - t) * h);
        let k = ((bw - pad).max(1.0) / w).min((bh - pad).max(1.0) / h);
        (w * k, h * k)
    };
    // The box changed shape (turned, the tray opened): a magnified photo stays within it.
    Effect::new(move |_| {
        let b = box_size.get();
        let v = shift.get_untracked();
        let settled = v.settled(b, fitted_size(b));
        if settled != v {
            shift.set(settled);
        }
    });
    // From the 100% view to the same place magnified by the frame, where tools work.
    let leave_full = move || {
        let Some(center) = zoom.get_untracked() else {
            return;
        };
        // (What's in the middle there: near an edge it isn't quite what was tapped.)
        let full = info
            .with_untracked(|i| {
                i.as_ref()
                    .map(|d| (d.full_width as f64, d.full_height as f64))
            })
            .unwrap_or((1.0, 1.0));
        let (u, v) = crate::zoom_view::shown_center(
            center,
            box_size.get_untracked(),
            full,
            &shown_crop.get_untracked(),
        );
        zoom.set(None);
        shift.set(ViewShift::FIT);
        let (w, h) = photo_size.get_untracked();
        let (f, (bw, bh)) = (framing.get_untracked(), box_size.get_untracked());
        let scale = full_scale().clamp(1.0, 12.0);
        let (x, y) = (f.ox + u * w * f.k - bw / 2.0, f.oy + v * h * f.k - bh / 2.0);
        let there = ViewShift {
            scale,
            x: -x * scale,
            y: -y * scale,
        };
        shift.set(there.settled((bw, bh), fitted_size((bw, bh))));
    };
    // Whether the last pointer on the photo was a finger or pen (its clicks are the
    // gestures' business).
    let by_touch = StoredValue::new(false);
    let photo_actions = move || {
        let mut a = Actions::new(shift);
        a.content = Rc::new(fitted_size);
        a.max_scale = Rc::new(move || full_scale().clamp(gestures::MAX_SCALE, 12.0));
        a.tool = Rc::new(|t| t.closest(gestures::TOOL_LAYERS).ok().flatten().is_some());
        a.stroke = Rc::new(move |on| {
            if on {
                let id = info.with_untracked(|i| i.as_ref().map(|d| d.id));
                stroke.set_value(id.map(|id| (id, settings.get_untracked())));
            } else if stroke.try_update_value(Option::take).flatten().is_some() {
                // (Lets the save that waited for it go ahead.)
                settings.notify();
            }
        });
        a.stroke_cancelled = Rc::new(move |_| drop_stroke());
        a.pinch = Rc::new(move |_| {
            // Out of the 100% view: carry on from the same place.
            if zoom.get_untracked().is_some() {
                leave_full();
            }
        });
        // (Letting go gives back what the Before button says.)
        let button = Rc::new(Cell::new(false));
        a.hold = Rc::new(move |on| {
            if on && zoom.try_get_untracked().flatten().is_none() {
                button.set(app.before.get_untracked());
                app.before.set(true);
            } else if !on {
                app.before.set(button.replace(false));
            }
        });
        a.double_tap = Rc::new(move |(x, y)| {
            if app.crop_mode.get_untracked() {
                return;
            }
            if zoom.get_untracked().is_some() || shift.get_untracked().zoomed() {
                zoom.set(None);
                shift.set(ViewShift::FIT);
                return;
            }
            let (bw, bh) = box_size.get_untracked();
            if let Some(p) = photo_point(x + bw / 2.0, y + bh / 2.0) {
                zoom.set(Some(p));
            }
        });
        a
    };
    let photo_listeners = StoredValue::new_local(crate::touch_slider::Listeners::new());
    Effect::new(move |_| {
        if let Some(el) = image_ref.get() {
            let el: web_sys::Element = el.unchecked_into();
            photo_listeners.set_value(gestures::install(&el, photo_actions()));
        }
    });
    // Another photo, or cropping: the whole photo.
    Effect::new(move |_| {
        photo.track();
        app.crop_mode.track();
        shift.set(ViewShift::FIT);
    });

    // Click the photo to see that spot at 100%.
    let zoom_at = move |ev: web_sys::MouseEvent| {
        if by_touch.get_value()
            || zoom.get_untracked().is_some()
            || app.crop_mode.get_untracked()
            || app.spot_mode.get_untracked()
            || mask_ui.active()
        {
            return; // the zoom view and the crop tool handle their own clicks
        }
        let Some(el) = ev
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok())
        else {
            return;
        };
        let r = el.get_bounding_client_rect();
        // Zoom centers on the clicked point, in the crop's frame.
        if let Some(p) = photo_point(
            ev.client_x() as f64 - r.left(),
            ev.client_y() as f64 - r.top(),
        ) {
            zoom.set(Some(p));
        }
    };

    // Auto white balance / tone: computed by the server from the photo, applied as an
    // ordinary edit (undoable, saved like any slider move).
    let auto_busy = RwSignal::new(false);
    let run_auto = move |white_balance: bool, tone: bool| {
        let Some(id) = info.with_untracked(|i| i.as_ref().map(|d| d.id)) else {
            return;
        };
        auto_busy.set(true);
        let req = Request::Auto {
            id,
            settings: settings.get_untracked(),
            white_balance,
            tone,
        };
        leptos::task::spawn_local(async move {
            let result = api::request(req).await;
            let _ = auto_busy.try_set(false);
            if let Ok(Response::AutoSettings {
                id: got,
                settings: s,
            }) = result
                && photo.try_get_untracked().flatten() == Some(got)
            {
                last_label.set(
                    if tone {
                        "Auto tone"
                    } else {
                        "Auto white balance"
                    }
                    .into(),
                );
                settings.set(s);
            }
        });
    };

    // Crop tool actions.
    let crop_base = StoredValue::new(None::<Crop>);
    let set_crop = move |label: &str, crop: Crop| {
        crop_base.set_value(Some(crop));
        last_label.set(label.to_owned());
        settings.update(|s| s.crop = crop);
    };
    let toggle_spots = move || {
        let on = !app.spot_mode.get_untracked();
        if on {
            // Repairs are made close up: stay there (on touch screens, where the tool
            // works magnified).
            if touch.get_untracked() {
                leave_full();
            }
            zoom.set(None);
            if app.crop_mode.get_untracked() {
                app.crop_mode.set(false);
            }
            mask_ui.selected.set(None);
            mask_ui.drawing.set(None);
        } else {
            spot_ui.selected.set(None);
        }
        app.spot_mode.set(on);
    };
    // Where to heal a new spot from: matched on the GPU proxy's pixels when loaded.
    let find_spot_source = Callback::new(move |(dest, radius): ([f32; 2], f32)| {
        let id = photo.get_untracked()?;
        let r = canvas.get_value()?;
        let r = r.borrow();
        (r.photo() == Some(id))
            .then(|| r.find_spot_source(dest, radius))
            .flatten()
    });
    let toggle_crop = move || {
        zoom.set(None);
        crop_draft.set(None);
        crop_base.set_value(None);
        app.crop_mode.update(|m| *m = !*m);
    };
    on_cleanup(move || {
        let _ = app.crop_mode.try_set(false);
    });
    // Straightening shrinks the crop to keep its corners on the photo; it starts from
    // the crop as last set by hand, so going back to 0° gives that crop back.
    let straighten = move |angle: f32| {
        let (w, h) = photo_size.get_untracked();
        let base = crop_base
            .get_value()
            .unwrap_or_else(|| settings.with_untracked(|s| s.crop));
        crop_base.set_value(Some(base));
        let c = Crop { angle, ..base };
        last_label.set("Straighten".to_owned());
        settings.update(|s| s.crop = c.constrained(w as f32, h as f32));
    };
    let choose_aspect = move |value: String| {
        let (w, h) = photo_size.get_untracked();
        let ratio = match value.as_str() {
            "original" => Some(w / h),
            "free" => None,
            v => v
                .split_once(':')
                .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?)),
        };
        // Follow the crop's current orientation (a portrait crop gets 4:5, not 5:4).
        let crop = settings.with_untracked(|s| s.crop);
        let portrait = (crop.bottom - crop.top) as f64 * h > (crop.right - crop.left) as f64 * w;
        let ratio = ratio.map(|r| if portrait == (r > 1.0) { 1.0 / r } else { r });
        aspect.set(ratio);
        if let Some(r) = ratio {
            set_crop("Crop aspect", crop_view::with_aspect(&crop, r, w, h));
        }
    };

    Effect::new(move |prev: Option<u32>| {
        let (n, command) = app.develop_command.get();
        if prev.is_some_and(|p| p != n) {
            match command {
                DevelopCommand::Undo => {
                    drop_stroke();
                    undo()
                }
                DevelopCommand::Redo => {
                    drop_stroke();
                    redo()
                }
                DevelopCommand::ToggleCrop => toggle_crop(),
                DevelopCommand::ToggleSpots => toggle_spots(),
                DevelopCommand::DeleteSpot => {
                    if let Some(i) = spot_ui.selected.get_untracked() {
                        last_label.set("Delete spot".into());
                        spot_ui.selected.set(None);
                        settings.update(|s| {
                            if i < s.spots.len() {
                                s.spots.remove(i);
                            }
                        });
                    }
                }
                DevelopCommand::ToggleZoom => {
                    // Into the middle of the crop.
                    let c = settings.with_untracked(|s| s.crop);
                    let middle = (
                        ((c.left + c.right) / 2.0) as f64,
                        ((c.top + c.bottom) / 2.0) as f64,
                    );
                    zoom.update(|z| *z = if z.is_some() { None } else { Some(middle) })
                }
            }
        }
        n
    });

    // Another section: a stroke of the last one's tool ends with it.
    Effect::new(move |_| {
        app.section.track();
        drop_stroke();
        // ...and its controls show from the top.
        if touch.get_untracked()
            && let Some(p) = panel.get_untracked()
        {
            p.set_scroll_top(0);
        }
    });
    develop_touch::sync_tools(app, toggle_crop, toggle_spots, move || {
        mask_ui.selected.set(None);
        mask_ui.drawing.set(None);
    });
    // Masks work magnified too, not in the 100% view.
    Effect::new(move |_| {
        if app.section.get() == Section::Masks && touch.get_untracked() {
            leave_full();
        }
    });
    // Turn the crop on its side (4 × 5 ⇄ 5 × 4).
    let swap_aspect = move || {
        let (w, h) = photo_size.get_untracked();
        let crop = settings.with_untracked(|s| s.crop);
        let now = aspect.get_untracked().unwrap_or_else(|| {
            (crop.right - crop.left) as f64 * w / ((crop.bottom - crop.top) as f64 * h)
        });
        aspect.set(aspect.get_untracked().map(|_| 1.0 / now));
        set_crop(
            "Crop aspect",
            crop_view::with_aspect(&crop, 1.0 / now, w, h),
        );
    };

    let toggle_gpu = move |_| {
        let on = matches!(gpu_state.get_untracked(), Gpu::Off);
        set_gpu_preferred(on);
        if on {
            gpu_state.set(Gpu::Loading(0));
            if let Some(id) = info.with_untracked(|i| i.as_ref().map(|d| d.id)) {
                load_gpu(id);
            }
        } else {
            gpu_state.set(Gpu::Off);
        }
    };
    let on_gpu = move || {
        info.with(|i| {
            i.as_ref()
                .is_some_and(|d| gpu_state.with(|g| *g == Gpu::Ready(d.id)))
        })
    };
    let renderer_status = move || match gpu_state.get() {
        Gpu::Off => (
            "Server".to_owned(),
            "GPU rendering is off. Click to turn it on.".to_owned(),
        ),
        Gpu::Unavailable(e) => ("Server".to_owned(), format!("WebGPU unavailable: {e}")),
        Gpu::Loading(_) => (
            "Server…".to_owned(),
            "Loading the photo for GPU editing; the server renders meanwhile.".to_owned(),
        ),
        Gpu::Ready(_) => (
            "GPU".to_owned(),
            "Edited on this device's GPU. Click to render on the server instead.".to_owned(),
        ),
        Gpu::Failed(_, e) => (
            "Server".to_owned(),
            format!("GPU editing failed for this photo: {e}"),
        ),
    };

    crate::touch_slider::use_touch_sliders(panel, Some(app.sliding));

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
                    aria-label=label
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
        <div class=develop_touch::tray_class(app)>
            <Show when=move || touch.get()>
                <TopBar app=app can_undo=Signal::derive(can_undo) can_redo=Signal::derive(can_redo) />
            </Show>
            <div class="develop-image" node_ref=image_ref
                on:pointerdown=move |ev: web_sys::PointerEvent| by_touch.set_value(ev.pointer_type() != "mouse")
                class:zoomable=move || zoom.with(Option::is_none) && !app.crop_mode.get()
                on:click=zoom_at>
                <div class="photo-window" style=window_style>
                    <div class="photo-frame" style=frame_style>
                        <canvas node_ref=canvas_ref class:hidden=move || !on_gpu()></canvas>
                        {move || {
                            let src = shown.get();
                            (!src.is_empty() && !on_gpu())
                                .then(|| view! { <img src=src alt="" draggable="false" /> })
                        }}
                        {move || {
                            // What the selected detected mask found, tinted.
                            let i = mask_ui.selected.get()?;
                            let what = settings.with(|s| s.masks.get(i).and_then(|m| m.shape.detect()))?;
                            if !mask_ui.show_detection.get() || app.crop_mode.get() {
                                return None;
                            }
                            let url = crate::detect::url(photo.get()?, what, lens_on.get(), true);
                            let style = format!("mask-image:url({url});-webkit-mask-image:url({url})");
                            Some(view! { <div class="mask-tint" style=style></div> })
                        }}
                    </div>
                </div>
                <Show when=move || app.spot_mode.get() && !app.crop_mode.get()
                    && zoom.with(Option::is_none) && info.with(Option::is_some)>
                    <SpotOverlay ui=spot_ui settings=settings last_label=last_label
                        framing=framing photo=photo_size crop=shown_crop find_source=find_spot_source />
                </Show>
                <Show when=move || (mask_ui.selected.get().is_some() || mask_ui.drawing.get().is_some())
                    && !app.crop_mode.get() && !app.spot_mode.get() && zoom.with(Option::is_none) && info.with(Option::is_some)>
                    <MaskOverlay ui=mask_ui settings=settings last_label=last_label
                        framing=framing photo=photo_size crop=shown_crop />
                </Show>
                <Show when=move || app.crop_mode.get() && info.with(Option::is_some)>
                    <CropOverlay crop=shown_crop framing=framing photo=photo_size
                        aspect=Signal::derive(move || aspect.get())
                        on_change=Callback::new(move |c| crop_draft.set(Some(c)))
                        on_commit=Callback::new(move |c| {
                            crop_draft.set(None);
                            set_crop("Crop", c);
                        })
                        on_level=Callback::new(move |line: f64| {
                            straighten(crop_view::level_angle(shown_crop.get_untracked().angle, line));
                        }) />
                </Show>
                <Show when=move || zoom.with(Option::is_some)>
                    <ZoomView info=info zoom=zoom render_settings=render_settings
                        crop=shown_crop main=canvas gpu_ready=Signal::derive(on_gpu) />
                </Show>
                <Show when=move || app.before.get()>
                    <div class="before-badge">"Before"</div>
                </Show>
                <Show when=move || zoom.with(Option::is_some)>
                    <div class="zoom-badge">"100%"</div>
                </Show>
                <Show when=move || info.with(Option::is_none)>
                    <div class="develop-loading">"Loading…"</div>
                </Show>
                // (Not over the crop's handles.)
                <Show when=move || touch.get() && !app.crop_mode.get()>
                    <develop_touch::HistogramChip histogram=histogram />
                </Show>
            </div>
            <Show when=move || touch.get()>
                <Rail app=app settings=settings />
                <develop_touch::SlidePill app=app />
            </Show>
            <aside class="develop-panel" node_ref=panel>
                <Show when=move || !touch.get()>
                    <HistogramView histogram=histogram />
                </Show>
            <section class="dev-group" class:active=move || app.section.get() == Section::Crop>
                <h3>"Crop"
                    <button class="mini not-touch" title="Crop & straighten (R)" class:on=move || app.crop_mode.get()
                        on:click=move |_| toggle_crop()>
                        {move || if app.crop_mode.get() { "Done" } else { "Edit" }}
                    </button>
                </h3>
                <Show when=move || app.crop_mode.get()>
                    <div class="dev-slider" data-fine="0.3">
                        <label title="Double-click to reset"
                            on:dblclick=move |_| straighten(0.0)>
                            <span>"Straighten"</span>
                            <span class="value">{move || format!("{:+.1}°", shown_crop.get().angle)}</span>
                        </label>
                        <input type="range" min="-45" max="45" step="0.1"
                            prop:value=move || shown_crop.get().angle.to_string()
                            on:input=move |ev| {
                                if let Ok(a) = event_target_value(&ev).parse::<f32>() {
                                    straighten(a);
                                }
                            } />
                    </div>
                    <div class="crop-actions">
                        <select title="Aspect ratio" on:change=move |ev| choose_aspect(event_target_value(&ev))>
                            <option value="free" selected>"Free"</option>
                            <option value="original">"Original"</option>
                            <option value="1:1">"1 : 1"</option>
                            <option value="5:4">"4 : 5"</option>
                            <option value="7:5">"5 : 7"</option>
                            <option value="3:2">"2 : 3"</option>
                            <option value="16:9">"16 : 9"</option>
                        </select>
                        <button class="touch-only" aria-label="Turn the crop on its side"
                            on:click=move |_| swap_aspect()>{move || {
                                let c = shown_crop.get();
                                let (w, h) = info.with(|i| i.as_ref().map_or((0.0, 0.0), |d| (d.full_width as f32, d.full_height as f32)));
                                format!("{:.0} × {:.0} ⇄", (c.right - c.left) * w, (c.bottom - c.top) * h)
                            }}</button>
                        <button title="Back to the whole photo"
                            on:click=move |_| {
                                aspect.set(None);
                                set_crop("Reset crop", Crop::FULL);
                            }>"Reset"</button>
                    </div>
                </Show>
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Color>
                <div class="dev-profile" title="Safelight's color, or the camera's profile (Adobe Standard from the DNG, or Adobe's installed profile for the camera)">
                    <span>"Profile"</span>
                    <select on:change=move |ev| {
                        let v = event_target_value(&ev);
                        let (choice, look) = match v.as_str() {
                            "safelight" => (ProfileChoice::Safelight, None),
                            "camera" => (ProfileChoice::Camera, None),
                            _ => (
                                ProfileChoice::Camera,
                                v.strip_prefix("look:").map(safelight_pipeline::look::LookRef::named),
                            ),
                        };
                        last_label.set("Profile".into());
                        settings.update(|s| s.choose_profile(choice, look));
                    }>
                        <option value="safelight"
                            // (Also what a photo without a camera profile gets.)
                            selected=move || settings.with(|s| s.profile == ProfileChoice::Safelight
                                || (s.look.is_none() && info.with(|i| i.as_ref().is_some_and(|d| d.profile_name.is_none()))))>
                            "Safelight"
                        </option>
                        <option value="camera"
                            disabled=move || info.with(|i| i.as_ref().is_none_or(|d| d.profile_name.is_none()))
                            selected=move || settings.with(|s| s.profile == ProfileChoice::Camera && s.look.is_none())
                                && info.with(|i| i.as_ref().is_none_or(|d| d.profile_name.is_some()))>
                            {move || info.with(|i| i.as_ref().and_then(|d| d.profile_name.clone()))
                                .unwrap_or_else(|| "Camera (none)".to_owned())}
                        </option>
                        // Looks on the camera profile (Adobe Color...), as installed; an
                        // edit's look that isn't is listed too.
                        {move || {
                            let mut looks = info.with(|i| i.as_ref().map(|d| d.looks.clone()).unwrap_or_default());
                            let current = settings.with(|s| s.look.as_ref().map(|l| l.name.clone()));
                            let missing = current.clone().filter(|c| !looks.iter().any(|(_, n)| n == c));
                            if let Some(m) = &missing {
                                looks.push(("Not installed".to_owned(), m.clone()));
                            }
                            // Grouped as Adobe files them (Adobe Raw, B&W, Modern...).
                            let mut groups: Vec<(String, Vec<String>)> = Vec::new();
                            for (g, n) in looks {
                                match groups.iter_mut().find(|(k, _)| *k == g) {
                                    Some((_, v)) => v.push(n),
                                    None => groups.push((g, vec![n])),
                                }
                            }
                            groups.into_iter().map(|(g, names)| {
                                let absent = g == "Not installed" && missing.is_some();
                                let options = names.into_iter().map(|n| {
                                    let selected = settings.with(|s| s.profile == ProfileChoice::Camera)
                                        && current.as_deref() == Some(n.as_str());
                                    view! { <option value=format!("look:{n}") selected=selected disabled=absent>{n.clone()}</option> }
                                }).collect_view();
                                view! { <optgroup label=g>{options}</optgroup> }
                            }).collect_view()
                        }}
                    </select>
                </div>
                // A look's strength (Lightroom's profile Amount, 0–200%).
                <Show when=move || settings.with(|s| s.look.is_some() && s.profile == ProfileChoice::Camera)>
                    <div class="dev-slider">
                        <label title="Double-click to reset"
                            on:dblclick=move |_| {
                                last_label.set("Reset profile amount".into());
                                settings.update(|s| if let Some(l) = &mut s.look { l.amount = 1.0 });
                            }>
                            <span>"Amount"</span>
                            <span class="value">{move || format!("{:.0}%",
                                settings.with(|s| s.look.as_ref().map_or(100.0, |l| l.amount * 100.0)))}</span>
                        </label>
                        <input type="range" min="0" max="200" step="1"
                            prop:value=move || settings.with(|s| s.look.as_ref().map_or(100.0, |l| l.amount * 100.0)).to_string()
                            on:input=move |ev| {
                                if let Ok(v) = event_target_value(&ev).parse::<f32>() {
                                    last_label.set("Profile amount".into());
                                    settings.update(|s| if let Some(l) = &mut s.look { l.amount = v / 100.0 });
                                }
                            } />
                    </div>
                </Show>
                <h3>"White balance"
                    <span class="mini-group">
                    <button class="mini" title="Estimate the light from the photo"
                        disabled=move || auto_busy.get()
                        on:click=move |_| run_auto(true, false)>"Auto"</button>
                    <button class="mini" title="Use the camera's white balance"
                        on:click=move |_| {
                            last_label.set("White balance: as shot".into());
                            settings.update(|s| s.white_balance = WhiteBalance::AsShot);
                        }>"As shot"</button>
                    </span>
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
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Light>
                <h3>"Tone"
                    <span class="mini-group">
                    <button class="mini" title="Set exposure, highlights, shadows, whites and blacks for this photo"
                        disabled=move || auto_busy.get()
                        on:click=move |_| run_auto(false, true)>"Auto"</button>
                    <Show when=move || {
                        let camera = info.with(|i| i.as_ref().is_some_and(|d| d.profile_name.is_some()));
                        info.with(Option::is_some) && settings.with(|s| s.outdated(camera))
                    }>
                        <button class="mini" title="This edit was made with an older version of Safelight's develop, and keeps how it looked. Since version 2, Highlights and Shadows adjust by neighborhood brightness, recovering skies and opening shadows without flattening detail. Since version 3, Safelight's own profile is as bright as Lightroom's default. Updating will change how this photo looks."
                            on:click=move |_| {
                                last_label.set(format!("Process version {CURRENT_PROCESS}"));
                                settings.update(|s| s.process = CURRENT_PROCESS);
                            }>{format!("Update to v{CURRENT_PROCESS}")}</button>
                    </Show>
                    </span>
                </h3>
                {slider("Exposure", -5.0, 5.0, 0.05, |s| s.exposure, |s, v| s.exposure = v, |v| format!("{v:+.2}"))}
                {slider("Contrast", -100.0, 100.0, 1.0, |s| s.contrast, |s, v| s.contrast = v, signed)}
                {slider("Highlights", -100.0, 100.0, 1.0, |s| s.highlights, |s, v| s.highlights = v, signed)}
                {slider("Shadows", -100.0, 100.0, 1.0, |s| s.shadows, |s, v| s.shadows = v, signed)}
                {slider("Whites", -100.0, 100.0, 1.0, |s| s.whites, |s, v| s.whites = v, signed)}
                {slider("Blacks", -100.0, 100.0, 1.0, |s| s.blacks, |s, v| s.blacks = v, signed)}
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Effects>
                <h3>"Presence"</h3>
                {slider("Texture", -100.0, 100.0, 1.0, |s| s.detail.texture, |s, v| s.detail.texture = v, signed)}
                {slider("Clarity", -100.0, 100.0, 1.0, |s| s.clarity, |s, v| s.clarity = v, signed)}
                {slider("Dehaze", -100.0, 100.0, 1.0, |s| s.dehaze, |s, v| s.dehaze = v, signed)}
                {slider("Vibrance", -100.0, 100.0, 1.0, |s| s.vibrance, |s, v| s.vibrance = v, signed)}
                {slider("Saturation", -100.0, 100.0, 1.0, |s| s.saturation, |s, v| s.saturation = v, signed)}
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Masks>
                <MasksPanel ui=mask_ui settings=settings last_label=last_label
                    photo=Signal::derive(move || photo.get()) touch=touch />
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Heal>
                <SpotsPanel ui=spot_ui settings=settings last_label=last_label
                    active=app.spot_mode toggle=Callback::new(move |()| toggle_spots()) touch=touch />
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Curve>
                <details class="dev-section" open=move || touch.get()>
                    <summary>"Curve"</summary>
                    <crate::adjust_panels::CurveEditor settings=settings last_label=last_label />
                    <crate::adjust_panels::ParametricCurve settings=settings last_label=last_label />
                </details>
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Mixer>
                <details class="dev-section" open=move || touch.get()>
                    <summary>"Color mixer"</summary>
                    <crate::adjust_panels::ColorMixer settings=settings last_label=last_label />
                </details>
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Grading>
                <details class="dev-section"
                    open=move || touch.get() || settings.with(|s| !s.color_grading.is_identity())>
                    <summary>"Color grading"</summary>
                    <crate::adjust_panels::ColorGradingPanel settings=settings last_label=last_label />
                </details>
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Detail>
                <h3>"Lens"</h3>
                <label class="dev-check"
                    title=move || info.with(|i| i.as_ref().and_then(|d| d.lens_profile.clone()))
                        .map(|p| format!("Correct distortion and vignetting with Adobe's profile: {p}"))
                        .unwrap_or_else(|| "No installed lens profile for this photo's lens".into())>
                    <input type="checkbox"
                        disabled=move || info.with(|i| i.as_ref().is_none_or(|d| d.lens_profile.is_none()))
                        prop:checked=move || settings.with(|s| s.lens_correction)
                        on:change=move |ev| {
                            let on = event_target_checked(&ev);
                            last_label.set(if on { "Lens corrections on" } else { "Lens corrections off" }.into());
                            settings.update(|s| s.lens_correction = on);
                        } />
                    <span>"Lens corrections"</span>
                    <span class="value">{move || info.with(|i| i.as_ref().and_then(|d| d.lens_profile.clone())).unwrap_or_else(|| "no profile".into())}</span>
                </label>
                <h3>"Detail"
                    <button class="mini touch-only" class:on=move || zoom.with(Option::is_some)
                        on:click=move |_| {
                            shift.set(ViewShift::FIT);
                            app.send_develop_command(DevelopCommand::ToggleZoom);
                        }>"100%"</button>
                </h3>
                {slider("Sharpening", 0.0, 150.0, 1.0, |s| s.detail.sharpen, |s, v| s.detail.sharpen = v, |v| format!("{v:.0}"))}
                {slider("Radius", 0.5, 3.0, 0.1, |s| s.detail.sharpen_radius,
                    |s, v| s.detail.sharpen_radius = if v == 0.0 { 1.0 } else { v }, |v| format!("{v:.1}"))}
                {slider("Masking", 0.0, 100.0, 1.0, |s| s.detail.masking, |s, v| s.detail.masking = v, |v| format!("{v:.0}"))}
                {slider("Noise reduction", 0.0, 100.0, 1.0, |s| s.detail.noise, |s, v| s.detail.noise = v, |v| format!("{v:.0}"))}
                {slider("Color noise", 0.0, 100.0, 1.0, |s| s.detail.color_noise, |s, v| s.detail.color_noise = v, |v| format!("{v:.0}"))}
                <p class="dev-hint">"Detail is sized for the full-resolution photo: judge it at 100% (Z)."</p>
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::More>

                <div class="develop-actions">
                    <button class="not-touch" title="Before / after (\\)" class:on=move || app.before.get()
                        on:click=move |_| app.before.update(|b| *b = !*b)>"Before"</button>
                    <button title="Copy settings (⌘⇧C)" on:click=move |_| app.clipboard.set(Some(settings.get_untracked()))>"Copy"</button>
                    <button title="Paste settings (⌘⇧V)" disabled=move || app.clipboard.with(Option::is_none)
                        on:click=move |_| app.paste_develop()>"Paste"</button>
                    <button title="Reset all" on:click=move |_| {
                        last_label.set("Reset".into());
                        settings.set(DevelopSettings::default());
                    }>"Reset"</button>
                </div>
                <div class="develop-actions">
                    <button class="not-touch" title="Undo (⌘Z)" disabled=move || !can_undo() on:click=move |_| undo()>"Undo"</button>
                    <button class="not-touch" title="Redo (⌘⇧Z)" disabled=move || !can_redo() on:click=move |_| redo()>"Redo"</button>
                    <button title="Apply these settings to the other selected photos"
                        disabled=move || sync_targets().is_empty()
                        class:on=move || syncing.get()
                        on:click=move |_| syncing.update(|s| *s = !*s)>
                        {move || match sync_targets().len() {
                            0 if touch.get() => "Sync: select photos in the grid first".to_owned(),
                            0 => "Sync…".to_owned(),
                            n => format!("Sync to {n}…"),
                        }}
                    </button>
                </div>
                <Show when=move || syncing.get()>
                    // (On a phone, where it's quickly done and hard to look over: not what
                    // belongs to one photo's own picture.)
                    <GroupForm submit_label="Sync" with_name=false
                        initial=if touch.get_untracked() {
                            SettingGroups { crop: false, masks: false, spots: false, ..SettingGroups::ALL }
                        } else {
                            SettingGroups::ALL
                        }
                        on_submit=sync on_cancel=Callback::new(move |_| syncing.set(false)) />
                </Show>
                {move || sync_status.get().map(|m| view! { <div class="dev-status">{m}</div> })}
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::Presets>
                <PresetsPanel app=app settings=settings apply=apply_preset />
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::History>
                <HistoryPanel photo=photo history=history settings=settings restore=restore touch=touch />
            </section>
            <section class="dev-group" class:active=move || app.section.get() == Section::More>
                <button class="dev-renderer" class:gpu=on_gpu
                    title=move || renderer_status().1
                    on:click=toggle_gpu>
                    "Rendering: " {move || renderer_status().0}
                </button>
            </section>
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
