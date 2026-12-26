//! In-browser develop on the GPU (WebGPU through wgpu).
//!
//! The photo's editing proxy (scene-linear, 2560 px, ~8 MB) is downloaded once and
//! uploaded as a texture; after that every slider move is a single draw call, computed
//! by the same Rust `plan()` and the WGSL port of the CPU pipeline (golden-tested to
//! match it within one level). No network round trip per frame.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::{ArcRwSignal, Update};
use safelight_core::PhotoId;
use safelight_gpu::{Renderer, Source, wgpu};
use safelight_pipeline::DevelopSettings;
use safelight_pipeline::histogram::Histogram;
use safelight_pipeline::proxy::{self, ProxyInfo};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

/// Device and queue, shared by every canvas for the life of the page.
struct Shared {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

thread_local! {
    static SHARED: RefCell<Option<Rc<Shared>>> = const { RefCell::new(None) };
    static LOST: ArcRwSignal<u32> = ArcRwSignal::new(0);
}

/// Goes up each time the browser takes the GPU away (phones do, from an app left in the
/// background): canvases made before then draw nothing, and need making again.
pub fn lost() -> ArcRwSignal<u32> {
    LOST.with(Clone::clone)
}

/// Whether the browser exposes WebGPU at all (`navigator.gpu`).
pub fn webgpu_exposed() -> bool {
    web_sys::window()
        .map(|w| js_sys::Reflect::has(&w.navigator(), &"gpu".into()).unwrap_or(false))
        .unwrap_or(false)
}

async fn shared() -> Result<Rc<Shared>, String> {
    if let Some(s) = SHARED.with(|s| s.borrow().clone()) {
        return Ok(s);
    }
    if !webgpu_exposed() {
        return Err("this browser doesn't support WebGPU".into());
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::BROWSER_WEBGPU,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("no WebGPU adapter: {e}"))?;
    let (device, queue) = adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("safelight"),
            ..Default::default()
        })
        .await
        .map_err(|e| format!("WebGPU device: {e}"))?;
    device.set_device_lost_callback(|reason, message| {
        // (Destroyed: we let go of it ourselves.)
        if reason == wgpu::DeviceLostReason::Destroyed {
            return;
        }
        web_sys::console::warn_1(&format!("the GPU was taken away: {message}").into());
        SHARED.with(|cell| *cell.borrow_mut() = None);
        lost().update(|n| *n += 1);
    });
    let s = Rc::new(Shared {
        instance,
        adapter,
        device,
        queue,
    });
    SHARED.with(|cell| *cell.borrow_mut() = Some(s.clone()));
    Ok(s)
}

/// Download a photo's editing proxy.
pub async fn fetch_proxy(id: PhotoId) -> Result<Vec<u8>, String> {
    fetch_url(&format!("/proxy/{id}")).await
}

async fn fetch_url(url: &str) -> Result<Vec<u8>, String> {
    let window = web_sys::window().ok_or("no window")?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "not a Response")?;
    if !response.ok() {
        return Err(format!("proxy: HTTP {}", response.status()));
    }
    let buffer = JsFuture::from(response.array_buffer().map_err(|e| format!("{e:?}"))?)
        .await
        .map_err(|e| format!("{e:?}"))?;
    Ok(js_sys::Uint8Array::new(&buffer).to_vec())
}

/// Download a detection (`/detect/...`); errors carry the server's explanation.
pub async fn fetch_detection(url: &str) -> Result<Vec<u8>, String> {
    let window = web_sys::window().ok_or("no window")?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "not a Response")?;
    if !response.ok() {
        let text = match response.text() {
            Ok(p) => JsFuture::from(p).await.ok().and_then(|t| t.as_string()),
            Err(_) => None,
        };
        return Err(text.unwrap_or_else(|| format!("HTTP {}", response.status())));
    }
    let buffer = JsFuture::from(response.array_buffer().map_err(|e| format!("{e:?}"))?)
        .await
        .map_err(|e| format!("{e:?}"))?;
    Ok(js_sys::Uint8Array::new(&buffer).to_vec())
}

/// Download a photo's proxy into the browser's HTTP cache without decoding it, so
/// opening the photo later only revalidates it (and the server has built it by then).
pub fn prefetch_proxy(id: PhotoId) {
    if !webgpu_exposed() {
        return;
    }
    leptos::task::spawn_local(async move {
        let _ = fetch_proxy(id).await;
    });
}

/// A decoded proxy, ready to upload.
pub struct Decoded {
    pub id: PhotoId,
    pub info: ProxyInfo,
    pub rgba_f16: Vec<u8>,
    /// For local highlights/shadows.
    pub guide: safelight_pipeline::ToneGuide,
    /// Lens-corrected version.
    pub lens: bool,
}

pub fn decode(id: PhotoId, bytes: &[u8]) -> Result<Decoded, String> {
    let (info, rgba_f16) = proxy::decode_rgba_f16(bytes).map_err(|e| e.to_string())?;
    let guide = proxy::guide_from_rgba_f16(&info, &rgba_f16);
    Ok(Decoded {
        id,
        info,
        rgba_f16,
        guide,
        lens: false,
    })
}

/// Download and decode a photo's proxy: in the proxy worker when it's available (no
/// main-thread pause, and the decode's scratch memory stays out of the app's heap),
/// otherwise right here.
pub async fn load_proxy(id: PhotoId, lens: bool) -> Result<Decoded, String> {
    let url = if lens {
        format!("/proxy/{id}?lens=1")
    } else {
        format!("/proxy/{id}")
    };
    let mut decoded = load_url(id, url).await?;
    decoded.lens = lens;
    decoded.info.color.profile = fetch_profile(id).await;
    Ok(decoded)
}

/// The photo's camera profile, if it has one (proxies don't carry it).
async fn fetch_profile(id: PhotoId) -> Option<std::sync::Arc<safelight_pipeline::dcp::Profile>> {
    // Versioned: cached for an hour, and its format changes with the protocol.
    let bytes = fetch_url(&format!(
        "/profile/{id}?v={}",
        safelight_protocol::PROTOCOL_VERSION
    ))
    .await
    .ok()?;
    safelight_protocol::decode::<Option<safelight_pipeline::dcp::Profile>>(&bytes)
        .ok()
        .flatten()
        .map(std::sync::Arc::new)
}

/// A region of a photo at full resolution (fractions of the displayed photo), as a
/// proxy, for 100% zoom. Its `guide` is the tile's own; render it with the whole
/// photo's (see [`CanvasRenderer::load_region`]).
pub async fn load_region_proxy(
    id: PhotoId,
    region: (f64, f64, f64, f64),
    lens: bool,
    spots: &[safelight_pipeline::spots::Spot],
) -> Result<Decoded, String> {
    let mut decoded = load_url(
        id,
        safelight_protocol::region_proxy_url(id, region, lens, spots),
    )
    .await?;
    decoded.lens = lens;
    Ok(decoded)
}

async fn load_url(id: PhotoId, url: String) -> Result<Decoded, String> {
    if let Some(rx) = worker::request(id, &url) {
        match rx.await {
            Ok(result) => return result,
            Err(_) => web_sys::console::warn_1(&"proxy worker went away; decoding here".into()),
        }
    }
    let bytes = fetch_url(&url).await?;
    decode(id, &bytes)
}

/// The proxy worker (`src/bin/proxy_worker.rs`, built by trunk as `proxy-worker`).
mod worker {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    use futures_channel::oneshot;
    use js_sys::{Float32Array, Object, Reflect, Uint8Array};
    use safelight_core::PhotoId;
    use safelight_pipeline::develop::CameraColor;
    use safelight_pipeline::proxy::ProxyInfo;
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;

    use super::Decoded;

    const SCRIPT: &str = "/proxy-worker_loader.js";
    type Reply = oneshot::Sender<Result<Decoded, String>>;

    struct State {
        worker: web_sys::Worker,
        ready: bool,
        queued: Vec<JsValue>,
        pending: HashMap<u32, (PhotoId, Reply)>,
        next: u32,
    }

    enum Slot {
        Untried,
        Running(Rc<RefCell<State>>),
        Broken,
    }

    thread_local! {
        static WORKER: RefCell<Slot> = const { RefCell::new(Slot::Untried) };
    }

    fn get(key: &str, obj: &JsValue) -> JsValue {
        Reflect::get(obj, &key.into()).unwrap_or(JsValue::UNDEFINED)
    }

    fn parse(id: PhotoId, data: &JsValue) -> Result<Decoded, String> {
        if let Some(e) = get("error", data).as_string() {
            return Err(e);
        }
        let num = |k| {
            get(k, data)
                .as_f64()
                .ok_or_else(|| format!("proxy worker: no {k}"))
        };
        let c = Float32Array::new(&get("color", data)).to_vec();
        if c.len() != 14 {
            return Err("proxy worker: bad color".into());
        }
        let info = ProxyInfo {
            width: num("width")? as u32,
            height: num("height")? as u32,
            color: CameraColor {
                xyz_to_cam: [[c[0], c[1], c[2]], [c[3], c[4], c[5]], [c[6], c[7], c[8]]],
                as_shot: [c[9], c[10], c[11]],
                baseline_exposure: c[12],
                model_exposure: c[13],
                display_referred: get("displayReferred", data).as_bool().unwrap_or(false),
                profile: None,
            },
        };
        let (gw, gh) = (num("guideWidth")? as usize, num("guideHeight")? as usize);
        let g = Float32Array::new(&get("guide", data)).to_vec();
        let atmosphere = Float32Array::new(&get("atmosphere", data)).to_vec();
        if gw == 0 || gh == 0 || g.len() != gw * gh * 4 || atmosphere.len() != 3 {
            return Err("proxy worker: bad tone guide".into());
        }
        Ok(Decoded {
            id,
            info,
            rgba_f16: Uint8Array::new(&get("rgba", data)).to_vec(),
            guide: safelight_pipeline::ToneGuide {
                width: gw,
                height: gh,
                coeffs: g
                    .chunks_exact(4)
                    .map(|c| [c[0], c[1], c[2], c[3]])
                    .collect(),
                atmosphere: [atmosphere[0], atmosphere[1], atmosphere[2]],
            },
            lens: false,
        })
    }

    /// Give up on the worker: fail what's in flight (callers fall back) and stop using it.
    fn break_worker(reason: &str) {
        web_sys::console::warn_1(&format!("proxy worker unavailable: {reason}").into());
        let old = WORKER.with(|w| std::mem::replace(&mut *w.borrow_mut(), Slot::Broken));
        if let Slot::Running(state) = old {
            let mut s = state.borrow_mut();
            s.worker.terminate();
            for (_, (_, reply)) in s.pending.drain() {
                drop(reply); // receiver sees Canceled → decodes on the main thread
            }
        }
    }

    fn start() -> Option<Rc<RefCell<State>>> {
        let options = web_sys::WorkerOptions::new();
        let worker = web_sys::Worker::new_with_options(SCRIPT, &options).ok()?;
        let state = Rc::new(RefCell::new(State {
            worker: worker.clone(),
            ready: false,
            queued: Vec::new(),
            pending: HashMap::new(),
            next: 0,
        }));
        let weak = Rc::downgrade(&state);
        let on_message =
            Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |ev: web_sys::MessageEvent| {
                let Some(state) = weak.upgrade() else { return };
                let data = ev.data();
                if data.as_string().as_deref() == Some("ready") {
                    let (worker, queued) = {
                        let mut s = state.borrow_mut();
                        s.ready = true;
                        (s.worker.clone(), std::mem::take(&mut s.queued))
                    };
                    for msg in queued {
                        let _ = worker.post_message(&msg);
                    }
                    return;
                }
                let Some(req) = get("req", &data).as_f64() else {
                    return;
                };
                let entry = state.borrow_mut().pending.remove(&(req as u32));
                if let Some((id, reply)) = entry {
                    let _ = reply.send(parse(id, &data));
                }
            });
        let on_error = Closure::<dyn FnMut(JsValue)>::new(move |_| break_worker("failed to load"));
        worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        on_message.forget();
        on_error.forget();
        Some(state)
    }

    /// Ask the worker for a photo's proxy; `None` if there's no usable worker.
    pub fn request(id: PhotoId, url: &str) -> Option<oneshot::Receiver<Result<Decoded, String>>> {
        let state = WORKER.with(|w| {
            let mut slot = w.borrow_mut();
            match &*slot {
                Slot::Running(s) => Some(s.clone()),
                Slot::Broken => None,
                Slot::Untried => match start() {
                    Some(s) => {
                        *slot = Slot::Running(s.clone());
                        Some(s)
                    }
                    None => {
                        *slot = Slot::Broken;
                        None
                    }
                },
            }
        })?;
        let (tx, rx) = oneshot::channel();
        let mut s = state.borrow_mut();
        let req = s.next;
        s.next = s.next.wrapping_add(1);
        s.pending.insert(req, (id, tx));
        let msg = Object::new();
        let _ = Reflect::set(&msg, &"req".into(), &req.into());
        let _ = Reflect::set(&msg, &"url".into(), &url.into());
        if s.ready {
            let _ = s.worker.post_message(&msg);
        } else {
            s.queued.push(msg.into());
        }
        Some(rx)
    }
}

#[cfg(target_arch = "wasm32")]
fn create_surface(
    instance: &wgpu::Instance,
    canvas: &web_sys::HtmlCanvasElement,
) -> Result<wgpu::Surface<'static>, String> {
    instance
        .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("WebGPU canvas: {e}"))
}

/// Native builds (tests, clippy) have no canvases.
#[cfg(not(target_arch = "wasm32"))]
fn create_surface(
    _: &wgpu::Instance,
    _: &web_sys::HtmlCanvasElement,
) -> Result<wgpu::Surface<'static>, String> {
    Err("WebGPU canvases need a browser".into())
}

/// One `<canvas>` drawn by the GPU pipeline.
pub struct CanvasRenderer {
    shared: Rc<Shared>,
    canvas: web_sys::HtmlCanvasElement,
    surface: wgpu::Surface<'static>,
    format: wgpu::TextureFormat,
    renderer: Renderer,
    loaded: Option<Loaded>,
    /// Render size ÷ full-resolution size, for sizing sharpening/noise reduction.
    detail_scale: std::cell::Cell<f32>,
}

/// Spots patched into a proxy, and the rectangles (`x, y, w, h`) they cover.
type Patched = (
    Vec<safelight_pipeline::spots::Spot>,
    Vec<(usize, usize, usize, usize)>,
);

struct Loaded {
    id: PhotoId,
    lens: bool,
    info: ProxyInfo,
    /// The whole photo's tone guide (also for its zoom tiles).
    guide: safelight_pipeline::ToneGuide,
    /// Whole photos: the proxy's own pixels (RGBA f16), for spot removal to patch
    /// over and restore from. Zoom tiles come with their spots baked in.
    original: Option<Vec<u8>>,
    /// The spots patched in, and the rectangles they cover.
    spots: RefCell<Patched>,
}

impl CanvasRenderer {
    pub async fn new(canvas: web_sys::HtmlCanvasElement) -> Result<Self, String> {
        let shared = shared().await?;
        let surface = create_surface(&shared.instance, &canvas)?;
        let caps = surface.get_capabilities(&shared.adapter);
        // The tone curve already encodes sRGB: draw into a plain 8-bit format.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .ok_or("no 8-bit canvas format")?;
        let renderer = Renderer::new(&shared.device, format);
        Ok(Self {
            shared,
            canvas,
            surface,
            format,
            renderer,
            loaded: None,
            detail_scale: std::cell::Cell::new(1.0),
        })
    }

    /// Bring the source's spot repairs up to date: restore what the last spots
    /// covered, then write the new repairs (only those rectangles are uploaded).
    fn patch_spots(&self, spots: &[safelight_pipeline::spots::Spot]) {
        use safelight_pipeline::spots::{self, RgbaF16};
        let Some(Loaded {
            info,
            original: Some(original),
            spots: applied,
            ..
        }) = &self.loaded
        else {
            return;
        };
        let mut applied = applied.borrow_mut();
        if applied.0 == spots {
            return;
        }
        let (w, h) = (info.width as usize, info.height as usize);
        let queue = &self.shared.queue;
        for &(x, y, pw, ph) in &applied.1 {
            let mut bytes = Vec::with_capacity(pw * ph * 8);
            for row in y..y + ph {
                bytes.extend_from_slice(&original[(row * w + x) * 8..(row * w + x + pw) * 8]);
            }
            self.renderer
                .patch_source(queue, x as u32, y as u32, pw as u32, ph as u32, &bytes);
        }
        // Proxies are in display orientation already.
        let frame = safelight_pipeline::masks::MaskFrame::new(
            w,
            h,
            [0.0, 0.0, 1.0, 1.0],
            1,
            (w as f32, h as f32),
        );
        let pixels = RgbaF16 {
            width: w,
            height: h,
            data: original,
        };
        let patches = spots::patches(&pixels, &spots::spots_in(spots, &frame));
        for p in &patches {
            self.renderer.patch_source(
                queue,
                p.x as u32,
                p.y as u32,
                p.width as u32,
                p.height as u32,
                &p.to_rgba_f16(),
            );
        }
        *applied = (
            spots.to_vec(),
            patches
                .iter()
                .map(|p| (p.x, p.y, p.width, p.height))
                .collect(),
        );
    }

    /// Where to heal a new spot at `dest` from (display fractions), matched against
    /// the photo's pixels. `None` without a whole photo loaded.
    pub fn find_spot_source(&self, dest: [f32; 2], radius: f32) -> Option<[f32; 2]> {
        let l = self.loaded.as_ref()?;
        let original = l.original.as_ref()?;
        let pixels = safelight_pipeline::spots::RgbaF16 {
            width: l.info.width as usize,
            height: l.info.height as usize,
            data: original,
        };
        Some(safelight_pipeline::spots::find_source(
            &pixels, dest, radius,
        ))
    }

    /// The photo whose proxy is on the GPU.
    pub fn photo(&self) -> Option<PhotoId> {
        self.loaded.as_ref().map(|l| l.id)
    }

    /// How the loaded image's size relates to the full-resolution photo (1 for a 100%
    /// zoom tile, about 0.4 for a 2560 px proxy of a 24 MP photo).
    pub fn set_detail_scale(&self, scale: f32) {
        self.detail_scale.set(scale);
    }

    /// Whether the loaded image is the lens-corrected version.
    pub fn lens(&self) -> bool {
        self.loaded.as_ref().is_some_and(|l| l.lens)
    }

    /// The loaded photo's camera profile.
    pub fn profile(&self) -> Option<std::sync::Arc<safelight_pipeline::dcp::Profile>> {
        self.loaded
            .as_ref()
            .and_then(|l| l.info.color.profile.clone())
    }

    /// The loaded photo's tone guide.
    pub fn guide(&self) -> Option<&safelight_pipeline::ToneGuide> {
        self.loaded.as_ref().map(|l| &l.guide)
    }

    /// Show a whole photo's proxy.
    pub fn load(&mut self, proxy: Decoded) {
        self.load_part(proxy, None);
    }

    /// Show a 100% zoom tile: `rect` is the part of the photo it covers (`[x0, y0, x1,
    /// y1]` fractions) and `guide` the whole photo's, so local tone matches the fit view.
    pub fn load_region(
        &mut self,
        tile: Decoded,
        guide: safelight_pipeline::ToneGuide,
        rect: [f32; 4],
    ) {
        self.load_part(tile, Some((guide, rect)));
    }

    fn load_part(
        &mut self,
        proxy: Decoded,
        whole: Option<(safelight_pipeline::ToneGuide, [f32; 4])>,
    ) {
        let is_whole = whole.is_none();
        let (guide, rect) = whole.unwrap_or((proxy.guide, Source::WHOLE));
        let (w, h) = (proxy.info.width, proxy.info.height);
        self.canvas.set_width(w);
        self.canvas.set_height(h);
        self.surface.configure(
            &self.shared.device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: self.format,
                width: w,
                height: h,
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 2,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                view_formats: vec![],
                // Our output is sRGB-encoded already (the tone LUT ends in sRGB).
                color_space: wgpu::SurfaceColorSpace::Srgb,
            },
        );
        self.renderer.set_source(
            &self.shared.device,
            &self.shared.queue,
            &Source {
                width: w,
                height: h,
                rgba_f16: &proxy.rgba_f16,
                guide: &guide,
                rect,
            },
        );
        let original = is_whole.then_some(proxy.rgba_f16);
        self.loaded = Some(Loaded {
            id: proxy.id,
            lens: proxy.lens,
            info: proxy.info,
            guide,
            original,
            spots: RefCell::new((Vec::new(), Vec::new())),
        });
    }

    /// Histogram of the last draw, computed on the GPU; see
    /// [`Renderer::request_histogram`]. False if one is already in flight.
    #[cfg(target_arch = "wasm32")]
    pub fn request_histogram(&self, done: impl FnOnce(Option<Histogram>) + 'static) -> bool {
        self.renderer
            .request_histogram(&self.shared.device, &self.shared.queue, done)
    }

    /// Native builds (tests, clippy) never have a canvas renderer.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn request_histogram(&self, _done: impl FnOnce(Option<Histogram>) + 'static) -> bool {
        false
    }

    /// Render `settings` to the canvas.
    pub fn draw(&self, settings: &DevelopSettings) -> Result<(), String> {
        let Some(Loaded { info, id, lens, .. }) = &self.loaded else {
            return Err("nothing loaded".into());
        };
        let settings = &crate::detect::attach(*id, *lens, settings);
        self.patch_spots(&settings.spots);
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            other => return Err(format!("no frame: {other:?}")),
        };
        self.renderer.set_plan(
            &self.shared.queue,
            &safelight_pipeline::plan(&info.color, settings),
        );
        self.renderer.set_detail(
            &self.shared.queue,
            settings.detail.plan(self.detail_scale.get()),
        );
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = self
            .shared
            .device
            .create_command_encoder(&Default::default());
        self.renderer.draw(&mut encoder, &view);
        self.shared.queue.submit([encoder.finish()]);
        self.shared.queue.present(frame);
        Ok(())
    }
}
