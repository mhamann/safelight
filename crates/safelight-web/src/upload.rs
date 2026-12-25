//! Uploading photos from this device (a phone's camera roll, a laptop's folder) for
//! import: each chosen file is hashed here, a slice at a time (videos can be
//! gigabytes), so the server can say which it lacks; those are sent in chunks, each
//! saying where it belongs, so an interrupted file resumes where it stopped.

use js_sys::Uint8Array;
use safelight_protocol::{UPLOAD_CHUNK, UploadFile, upload_url};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{File, Request, RequestInit};

/// Bytes read per slice while hashing.
const HASH_SLICE: u64 = 4 << 20;
/// Network failures tolerated per chunk before giving up on a file.
const RETRIES: u32 = 5;

fn js_err(e: wasm_bindgen::JsValue) -> String {
    e.as_string().unwrap_or_else(|| format!("{e:?}"))
}

/// Bytes `[from, to)` of `file`.
async fn read(file: &File, from: u64, to: u64) -> Result<Uint8Array, String> {
    let blob = file
        .slice_with_f64_and_f64(from as f64, to as f64)
        .map_err(js_err)?;
    let buffer = JsFuture::from(blob.array_buffer()).await.map_err(js_err)?;
    Ok(Uint8Array::new(&buffer))
}

/// What the server needs to know about `file`: its name, size, date and BLAKE3 hash.
/// `progress(bytes)` reports how much has been read.
pub async fn describe(file: &File, progress: &dyn Fn(u64)) -> Result<UploadFile, String> {
    let size = file.size() as u64;
    let mut hasher = blake3::Hasher::new();
    let mut at = 0;
    while at < size {
        let to = (at + HASH_SLICE).min(size);
        hasher.update(&read(file, at, to).await?.to_vec());
        progress(to - at);
        at = to;
    }
    Ok(UploadFile {
        name: file.name(),
        size,
        hash: *hasher.finalize().as_bytes(),
        modified_ms: file.last_modified() as i64,
    })
}

/// `PUT` one chunk: the status and the server's answer (bytes held, or why not).
async fn put(
    job: &str,
    index: u32,
    offset: u64,
    bytes: &Uint8Array,
) -> Result<(u16, String), String> {
    let init = RequestInit::new();
    init.set_method("PUT");
    init.set_body(bytes);
    let request =
        Request::new_with_str_and_init(&upload_url(job, index, offset), &init).map_err(js_err)?;
    let window = web_sys::window().ok_or("no window")?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(js_err)?
        .dyn_into()
        .map_err(js_err)?;
    let text = JsFuture::from(response.text().map_err(js_err)?)
        .await
        .map_err(js_err)?
        .as_string()
        .unwrap_or_default();
    Ok((response.status(), text))
}

/// Send `file` (upload `job`'s file `index`). `progress(bytes)` reports bytes that
/// newly reached the server.
pub async fn send(
    job: &str,
    index: u32,
    file: &File,
    progress: &dyn Fn(u64),
) -> Result<(), String> {
    let size = file.size() as u64;
    let mut offset = 0;
    let mut failures = 0;
    loop {
        let to = (offset + UPLOAD_CHUNK).min(size);
        let bytes = read(file, offset, to).await?;
        let (status, text) = match put(job, index, offset, &bytes).await {
            Ok(answer) => answer,
            Err(e) => {
                // Network trouble: wait a little, then ask again (a 409 says where the
                // server got to).
                failures += 1;
                if failures > RETRIES {
                    return Err(format!("{}: {e}", file.name()));
                }
                crate::util::sleep(1000 * failures).await;
                continue;
            }
        };
        let held = text.trim().parse::<u64>().ok();
        match (status, held) {
            (201, _) => {
                progress(size - offset);
                return Ok(());
            }
            (200, Some(held)) => {
                progress(held.saturating_sub(offset));
                offset = held;
                failures = 0;
            }
            (409, Some(held)) => offset = held,
            _ => return Err(format!("{}: {}", file.name(), text.trim())),
        }
    }
}

/// Short for a byte count ("12 MB", "1.4 GB").
pub fn megabytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.0} MB", (bytes as f64 / (1u64 << 20) as f64).max(1.0))
    }
}
