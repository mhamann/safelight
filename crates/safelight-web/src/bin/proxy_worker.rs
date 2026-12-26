//! Web Worker that downloads and decodes editing proxies off the main thread.
//!
//! Message in: `{ req, url }` (request number, proxy URL: a photo's or a region's). Message out, with the pixel
//! buffer transferred (not copied): `{ req, width, height, color, displayReferred, rgba }`
//! where `color` is `xyz_to_cam` (9, row-major), `as_shot` (3), `baseline_exposure` and `model_exposure` (2)
//! and `rgba` holds RGBA half floats, plus the tone guide for local highlights/shadows
//! as `guideWidth`, `guideHeight`, `guide` (interleaved a, b, ha, hb floats) and
//! `atmosphere` (3 floats); or
//! `{ req, error }`.

use js_sys::{Array, Float32Array, Object, Reflect, Uint8Array};
use safelight_pipeline::proxy;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{DedicatedWorkerGlobalScope, MessageEvent};

fn set(obj: &Object, key: &str, value: &JsValue) {
    let _ = Reflect::set(obj, &key.into(), value);
}

async fn fetch(scope: &DedicatedWorkerGlobalScope, url: &str) -> Result<Vec<u8>, String> {
    let response: web_sys::Response = JsFuture::from(scope.fetch_with_str(url))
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
    Ok(Uint8Array::new(&buffer).to_vec())
}

async fn handle(scope: DedicatedWorkerGlobalScope, req: JsValue, url: String) {
    let reply = Object::new();
    set(&reply, "req", &req);
    let transfer = Array::new();
    let result = async {
        let bytes = fetch(&scope, &url).await?;
        let (info, rgba) = proxy::decode_rgba_f16(&bytes).map_err(|e| e.to_string())?;
        let guide = proxy::guide_from_rgba_f16(&info, &rgba);
        Ok::<_, String>((info, rgba, guide))
    }
    .await;
    match result {
        Ok((info, rgba, guide)) => {
            let c = &info.color;
            let color: Vec<f32> = c
                .xyz_to_cam
                .iter()
                .flatten()
                .chain(&c.as_shot)
                .copied()
                .chain([c.baseline_exposure, c.model_exposure])
                .collect();
            set(&reply, "width", &info.width.into());
            set(&reply, "height", &info.height.into());
            set(&reply, "color", &Float32Array::from(&color[..]));
            set(&reply, "displayReferred", &c.display_referred.into());
            let coeffs: Vec<f32> = guide.coeffs.iter().flatten().copied().collect();
            let coeffs = Float32Array::from(&coeffs[..]);
            set(&reply, "guideWidth", &(guide.width as u32).into());
            set(&reply, "guideHeight", &(guide.height as u32).into());
            set(&reply, "guide", &coeffs.buffer());
            set(
                &reply,
                "atmosphere",
                &Float32Array::from(&guide.atmosphere[..]),
            );
            transfer.push(&coeffs.buffer());
            let pixels = Uint8Array::from(&rgba[..]);
            set(&reply, "rgba", &pixels.buffer());
            transfer.push(&pixels.buffer());
        }
        Err(e) => set(&reply, "error", &e.into()),
    }
    if let Err(e) = scope.post_message_with_transfer(&reply, &transfer) {
        web_sys::console::error_1(&e);
    }
}

fn main() {
    console_error_panic_hook::set_once();
    let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    let worker_scope = scope.clone();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
        let data = ev.data();
        let req = Reflect::get(&data, &"req".into()).unwrap_or(JsValue::NULL);
        let url = Reflect::get(&data, &"url".into())
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        wasm_bindgen_futures::spawn_local(handle(worker_scope.clone(), req, url));
    });
    scope.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    on_message.forget();
    // Tell the page we're ready (messages sent before this are queued by the browser
    // anyway; this is for diagnostics).
    let _ = scope.post_message(&"ready".into());
}
