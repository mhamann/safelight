//! In-browser develop on the GPU (WebGPU through wgpu).
//!
//! The photo's editing proxy (scene-linear, 2560 px, ~8 MB) is downloaded once and
//! uploaded as a texture; after that every slider move is a single draw call, computed
//! by the same Rust `plan()` and the WGSL port of the CPU pipeline (golden-tested to
//! match it within one level). No network round trip per frame.

use std::cell::RefCell;
use std::rc::Rc;

use safelight_core::PhotoId;
use safelight_gpu::{Renderer, wgpu};
use safelight_pipeline::DevelopSettings;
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
    let window = web_sys::window().ok_or("no window")?;
    let response: web_sys::Response =
        JsFuture::from(window.fetch_with_str(&format!("/proxy/{id}")))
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

/// A decoded proxy, ready to upload.
pub struct Decoded {
    pub id: PhotoId,
    pub info: ProxyInfo,
    pub rgba_f16: Vec<u8>,
}

pub fn decode(id: PhotoId, bytes: &[u8]) -> Result<Decoded, String> {
    let (info, rgba_f16) = proxy::decode_rgba_f16(bytes).map_err(|e| e.to_string())?;
    Ok(Decoded { id, info, rgba_f16 })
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
    loaded: Option<(PhotoId, ProxyInfo)>,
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
        })
    }

    /// The photo whose proxy is on the GPU.
    pub fn photo(&self) -> Option<PhotoId> {
        self.loaded.as_ref().map(|(id, _)| *id)
    }

    pub fn load(&mut self, proxy: Decoded) {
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
            w,
            h,
            &proxy.rgba_f16,
        );
        self.loaded = Some((proxy.id, proxy.info));
    }

    /// Render `settings` to the canvas.
    pub fn draw(&self, settings: &DevelopSettings) -> Result<(), String> {
        let Some((_, info)) = &self.loaded else {
            return Err("nothing loaded".into());
        };
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            other => return Err(format!("no frame: {other:?}")),
        };
        self.renderer.set_plan(
            &self.shared.queue,
            &safelight_pipeline::plan(&info.color, settings),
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
