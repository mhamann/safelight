//! Uploading photos from this device (a phone's camera roll, a camera plugged into it, a
//! laptop's card).
//!
//! Files may sit on something slow, so each is read once: its first 256 KB tell whether
//! the library has it and hold a small picture of it; the rest is read when it's sent, in
//! parts, hashed on the way. The server imports photos as they arrive.
//!
//! `Uploads` belongs to the app, not to the Import dialog: it goes on while the dialog is
//! closed and other things are done.

use js_sys::{Function, Promise, Reflect, Uint8Array};
use leptos::prelude::*;
use safelight_core::MediaKind;
use safelight_core::peek::{self, HEAD};
use safelight_protocol::{Request, Response, UPLOAD_CHUNK, UploadPart};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Blob, File, RequestInit};

use crate::api;
use crate::awake::Awake;
use crate::state::App;
use crate::touch_slider::Listener;
use crate::util::sleep;

/// Waits before a part that didn't get through is sent again (ms): a phone's connection
/// comes and goes. After the last one the upload stops until told to go on.
const WAITS: [u32; 9] = [500, 1000, 2000, 4000, 8000, 15_000, 30_000, 30_000, 30_000];
/// An answer that takes longer than this isn't coming (ms).
const PART_TIMEOUT: i32 = 180_000;
/// Times a file is sent from its beginning again before giving up on it.
const RESTARTS: u32 = 3;
/// Files asked about at once, and how long the first may wait for others (ms).
const ASK: usize = 12;
const ASK_AFTER: f64 = 500.0;
/// Pictures without a small one inside are only decoded near the part being looked at.
const DECODE_AHEAD: usize = 24;
const DECODE_MOST: f64 = (60 << 20) as f64;

/// What's known about a chosen file.
#[derive(Debug, Clone, PartialEq)]
pub enum FileState {
    /// Not looked at yet.
    Waiting,
    /// The library doesn't have it.
    New,
    /// The library has it.
    Have,
    /// Not a photo or video.
    Other,
    Sending,
    Sent,
    Failed(String),
}

/// A chosen file, as shown.
#[derive(Clone)]
pub struct Tile {
    pub index: usize,
    pub name: String,
    pub video: bool,
    pub size: f64,
    pub state: ArcRwSignal<FileState>,
    /// A small picture (a URL).
    pub picture: ArcRwSignal<Option<String>>,
    /// Looked at, but had no small picture inside: decode it if it's looked at.
    decode: ArcRwSignal<bool>,
}

/// Where the upload is.
#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    /// Files may be chosen, but Import hasn't been pressed.
    Choosing,
    Sending,
    /// Stopped by an error, to be gone on with.
    Stopped(String),
}

/// Why a file, or all of them, didn't get there.
#[derive(Debug)]
enum Fault {
    /// Not wanted any more.
    Dropped,
    /// Cancelled on the server's side.
    Cancelled,
    /// This file can't be sent; others may.
    File(String),
    Failed(String),
}

/// How far a file was sent when the upload stopped.
#[derive(Clone)]
struct Partway {
    index: usize,
    offset: u64,
    hasher: blake3::Hasher,
}

#[derive(Clone, Copy)]
pub struct Uploads {
    files: StoredValue<Vec<File>, LocalStorage>,
    pub tiles: RwSignal<Vec<Tile>>,
    pub stage: RwSignal<Stage>,
    /// Bytes sent, of the file being sent too.
    sent_bytes: RwSignal<f64>,
    /// Changes when other files are chosen: work for the earlier ones ends.
    chosen: StoredValue<u32>,
    /// Changes when sending begins or stops.
    run: StoredValue<u32>,
    /// The first tile being looked at.
    looking_at: StoredValue<usize>,
    decoding: StoredValue<bool>,
    job: StoredValue<Option<String>>,
    partway: StoredValue<Option<Partway>, LocalStorage>,
    /// The Import dialog's settings: the library folder, and raw files to DNG.
    pub destination: RwSignal<String>,
    pub convert: RwSignal<bool>,
}

fn js_err(e: JsValue) -> String {
    e.dyn_ref::<js_sys::Error>()
        .map(|e| String::from(e.message()))
        .or_else(|| e.as_string())
        .unwrap_or_else(|| format!("{e:?}"))
}

/// Start reading bytes `[from, to)` of `file`.
fn begin_read(file: &File, from: u64, to: u64) -> Result<Promise, String> {
    file.slice_with_f64_and_f64(from as f64, to as f64)
        .map(|blob| blob.array_buffer())
        .map_err(js_err)
}

async fn read(reading: Promise) -> Result<Vec<u8>, String> {
    let buffer = JsFuture::from(reading).await.map_err(js_err)?;
    Ok(Uint8Array::new(&buffer).to_vec())
}

/// `PUT` one part: the status and the server's answer.
async fn put(part: &UploadPart<'_>, bytes: &[u8]) -> Result<(u16, String), String> {
    let window = web_sys::window().ok_or("no window")?;
    let init = RequestInit::new();
    init.set_method("PUT");
    init.set_body(&Uint8Array::from(bytes));
    let abort = web_sys::AbortController::new().map_err(js_err)?;
    init.set_signal(Some(&abort.signal()));
    crate::util::set_timeout(PART_TIMEOUT, move || abort.abort());
    let request = web_sys::Request::new_with_str_and_init(&part.url(), &init).map_err(js_err)?;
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
    Ok((response.status(), text.trim().to_owned()))
}

/// Add `bytes` to `hasher` a little at a time: all at once would hold the page up for a
/// fifth of a second.
async fn hash(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    for slice in bytes.chunks(256 << 10) {
        hasher.update(slice);
        sleep(0).await;
    }
}

/// A URL for `jpeg`.
fn picture_url(jpeg: &[u8]) -> Option<String> {
    let parts = js_sys::Array::of1(&Uint8Array::from(jpeg));
    let options = web_sys::BlobPropertyBag::new();
    options.set_type("image/jpeg");
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &options).ok()?;
    web_sys::Url::create_object_url_with_blob(&blob).ok()
}

/// The small picture inside a file that starts with `head`.
async fn picture_inside(file: &File, head: &[u8]) -> Option<String> {
    let t = peek::thumbnail(head)?;
    let jpeg = match t.within(head) {
        Some(j) => j.to_vec(),
        None => read(begin_read(file, t.start, t.start + t.len).ok()?)
            .await
            .ok()?,
    };
    picture_url(&peek::oriented(&jpeg, t.orientation))
}

/// A small picture of `file`, decoded by the browser (one may not know the format).
async fn decoded_picture(file: &File) -> Option<String> {
    const EDGE: f64 = 240.0;
    let window = web_sys::window()?;
    let make: Function = Reflect::get(&window, &"createImageBitmap".into())
        .ok()?
        .dyn_into()
        .ok()?;
    let bitmap = JsFuture::from(make.call1(&window, file).ok()?.dyn_into::<Promise>().ok()?)
        .await
        .ok()?
        .dyn_into::<web_sys::ImageBitmap>()
        .ok()?;
    let (w, h) = (bitmap.width() as f64, bitmap.height() as f64);
    let scale = (EDGE / w.min(h)).min(1.0);
    let canvas: web_sys::HtmlCanvasElement = window
        .document()?
        .create_element("canvas")
        .ok()?
        .dyn_into()
        .ok()?;
    canvas.set_width((w * scale) as u32);
    canvas.set_height((h * scale) as u32);
    let ctx: web_sys::CanvasRenderingContext2d = canvas.get_context("2d").ok()??.dyn_into().ok()?;
    let drawn =
        ctx.draw_image_with_image_bitmap_and_dw_and_dh(&bitmap, 0.0, 0.0, w * scale, h * scale);
    // (A phone hasn't memory for many of these.)
    bitmap.close();
    drawn.ok()?;
    canvas.to_data_url_with_type("image/jpeg").ok()
}

impl Uploads {
    pub fn new() -> Self {
        Self {
            files: StoredValue::new_local(Vec::new()),
            tiles: RwSignal::new(Vec::new()),
            stage: RwSignal::new(Stage::Choosing),
            sent_bytes: RwSignal::new(0.0),
            chosen: StoredValue::new(0),
            run: StoredValue::new(0),
            looking_at: StoredValue::new(0),
            decoding: StoredValue::new(false),
            job: StoredValue::new(None),
            partway: StoredValue::new_local(None),
            destination: RwSignal::new(String::new()),
            convert: RwSignal::new(true),
        }
    }

    /// Import was pressed: it goes on (or waits, after an error) without the dialog.
    pub fn begun(&self) -> bool {
        self.stage.with(|s| *s != Stage::Choosing)
    }

    /// How many files are in a state `is` says yes to.
    pub fn count(&self, is: impl Fn(&FileState) -> bool) -> usize {
        self.tiles
            .with(|t| t.iter().filter(|t| t.state.with(&is)).count())
    }

    /// Photos picked, but Import not pressed: they'd be lost if the dialog went away.
    pub fn undecided(&self) -> bool {
        !untrack(|| self.begun()) && !self.tiles.with_untracked(Vec::is_empty)
    }

    /// "12 of 38 · 220 of 900 MB".
    pub fn progress(&self) -> String {
        let sent = self.count(|s| *s == FileState::Sent);
        let wanted = self.count(FileState::is_wanted);
        format!(
            "{} of {wanted} · {} of {}",
            (sent + 1).min(wanted),
            megabytes(self.sent_bytes.get()),
            megabytes(self.wanted_bytes())
        )
    }

    fn wanted_bytes(&self) -> f64 {
        self.tiles.with(|t| {
            t.iter()
                .filter(|t| t.state.with(FileState::is_wanted))
                .map(|t| t.size)
                .sum()
        })
    }

    pub fn fraction(&self) -> f64 {
        (self.sent_bytes.get() / self.wanted_bytes().max(1.0)).min(1.0)
    }

    fn still(which: StoredValue<u32>, ticket: u32) -> bool {
        // (Not once signed out, either: it's all gone then.)
        which.try_get_value() == Some(ticket)
    }

    fn bump(which: StoredValue<u32>) -> u32 {
        which.update_value(|t| *t = t.wrapping_add(1));
        which.get_value()
    }

    /// Forget the chosen files.
    pub fn clear(&self) {
        Self::bump(self.chosen);
        Self::bump(self.run);
        for t in self.tiles.get_untracked() {
            if let Some(url) = t.picture.get_untracked() {
                let _ = web_sys::Url::revoke_object_url(&url);
            }
        }
        self.tiles.set(Vec::new());
        self.files.set_value(Vec::new());
        self.job.set_value(None);
        self.partway.set_value(None);
        self.sent_bytes.set(0.0);
        self.looking_at.set_value(0);
        self.stage.set(Stage::Choosing);
    }

    /// Stop sending; what arrived whole stays in the library.
    pub fn stop(&self, app: App) {
        if let Some(job) = self.job.get_value() {
            api::fire(Request::CancelUpload { job });
        }
        let sent = untrack(|| self.count(|s| *s == FileState::Sent));
        self.clear();
        let text = match sent {
            0 => "Upload stopped".to_owned(),
            1 => "Upload stopped. The photo that arrived is in the library".to_owned(),
            n => format!("Upload stopped. The {n} photos that arrived are in the library"),
        };
        crate::shell::notify(app, text, None);
    }

    pub fn choose(&self, files: Vec<File>) {
        // (Cancelling the picker may say "none": keep what was chosen.)
        if files.is_empty() {
            return;
        }
        self.clear();
        let tiles = files
            .iter()
            .enumerate()
            .map(|(index, f)| {
                let name = f.name();
                let kind = name
                    .rsplit_once('.')
                    .and_then(|(_, ext)| MediaKind::from_extension(ext));
                Tile {
                    index,
                    video: kind.is_some_and(MediaKind::is_video),
                    size: f.size(),
                    state: ArcRwSignal::new(match kind {
                        Some(_) if f.size() > 0.0 => FileState::Waiting,
                        _ => FileState::Other,
                    }),
                    picture: ArcRwSignal::new(None),
                    decode: ArcRwSignal::new(false),
                    name,
                }
            })
            .collect();
        self.files.set_value(files);
        self.tiles.set(tiles);
        let (up, ticket) = (*self, self.chosen.get_value());
        leptos::task::spawn_local(async move { up.look(ticket).await });
    }

    /// The tiles from `first` on are in view: look at those before the others.
    pub fn look_from(&self, first: usize) {
        self.looking_at.set_value(first);
        self.decode_near();
    }

    /// Read the start of each file, those in view first: is it new, and what's it like?
    async fn look(&self, ticket: u32) {
        let files = self.files.get_value();
        let tiles = self.tiles.get_untracked();
        let mut looked: Vec<bool> = tiles
            .iter()
            .map(|t| t.state.with_untracked(|s| *s != FileState::Waiting))
            .collect();
        let mut asking: Vec<(usize, (u64, [u8; 32]))> = Vec::new();
        let mut since = js_sys::Date::now();
        loop {
            let from = self.looking_at.get_value().min(looked.len());
            let next = (from..looked.len()).chain(0..from).find(|&i| !looked[i]);
            if !asking.is_empty()
                && (next.is_none()
                    || asking.len() >= ASK
                    || js_sys::Date::now() - since > ASK_AFTER)
            {
                let files = asking.iter().map(|a| a.1).collect();
                // (No answer: they count as new. The import compares whole files.)
                let have = match api::request(Request::HaveFiles { files }).await {
                    Ok(Response::Have(have)) => have,
                    _ => Vec::new(),
                };
                if !Self::still(self.chosen, ticket) {
                    return;
                }
                for (k, (i, _)) in asking.drain(..).enumerate() {
                    let state = &tiles[i].state;
                    if state.with_untracked(|s| *s == FileState::Waiting) {
                        state.set(if have.get(k) == Some(&true) {
                            FileState::Have
                        } else {
                            FileState::New
                        });
                    }
                }
            }
            let Some(i) = next else { return };
            looked[i] = true;
            let (file, tile) = (&files[i], &tiles[i]);
            let size = file.size() as u64;
            let head = match begin_read(file, 0, size.min(HEAD)) {
                Ok(reading) => read(reading).await,
                Err(e) => Err(e),
            };
            if !Self::still(self.chosen, ticket) {
                return;
            }
            let head = match head {
                Ok(head) => head,
                Err(e) => {
                    tile.state
                        .set(FileState::Failed(format!("can't be read: {e}")));
                    continue;
                }
            };
            if asking.is_empty() {
                since = js_sys::Date::now();
            }
            asking.push((i, (size, *blake3::hash(&head).as_bytes())));
            let picture = picture_inside(file, &head).await;
            if !Self::still(self.chosen, ticket) {
                return;
            }
            match picture {
                Some(url) => tile.picture.set(Some(url)),
                None if !tile.video => {
                    tile.decode.set(true);
                    self.decode_near();
                }
                None => {}
            }
        }
    }

    /// Decode pictures that had no small one inside, near those being looked at.
    fn decode_near(&self) {
        if self.decoding.get_value() {
            return;
        }
        self.decoding.set_value(true);
        let (up, ticket) = (*self, self.chosen.get_value());
        leptos::task::spawn_local(async move {
            let files = up.files.get_value();
            let tiles = up.tiles.get_untracked();
            while Self::still(up.chosen, ticket) {
                let next = tiles
                    .iter()
                    .skip(up.looking_at.get_value())
                    .take(DECODE_AHEAD)
                    .find(|t| t.decode.get_untracked());
                let Some(tile) = next else { break };
                tile.decode.set(false);
                let file = &files[tile.index];
                if file.size() < DECODE_MOST {
                    tile.picture.set(decoded_picture(file).await);
                }
            }
            up.decoding.try_update_value(|d| *d = false);
        });
    }

    /// Send what's new (going on where an earlier try stopped). The settings are the
    /// dialog's as they are now.
    pub fn start(&self, app: App) {
        let up = *self;
        if up.stage.with_untracked(|s| *s == Stage::Sending) {
            return;
        }
        let ticket = Self::bump(up.run);
        up.stage.set(Stage::Sending);
        // (Files that didn't get there get another chance.)
        for t in up.tiles.get_untracked() {
            if t.state
                .with_untracked(|s| matches!(s, FileState::Failed(_)))
            {
                t.state.set(FileState::New);
            }
        }
        let awake = Awake::new();
        // Closing the page would end it: the browser asks first.
        let leaving = web_sys::window().map(|w| {
            Listener::new(
                &w,
                "beforeunload",
                false,
                Box::new(|ev: web_sys::Event| ev.prevent_default()),
            )
        });
        leptos::task::spawn_local(async move {
            let _kept = (awake, leaving);
            let result = up.send_all(ticket).await;
            if !Self::still(up.run, ticket) {
                return;
            }
            match result {
                Ok(failed) if failed.is_empty() => {
                    up.clear();
                    // (Until the server says it's finished.)
                    const LAST: &str = "Adding the last photos…";
                    app.importing.set(Some((LAST.into(), 1.0)));
                    app.scan_status.set(Some(LAST.into()));
                    app.import_open.set(false);
                }
                Ok(failed) => {
                    up.sent_bytes.set(up.bytes_there());
                    up.job.set_value(None);
                    up.stage.set(Stage::Stopped(match &failed[..] {
                        [one] => format!("A file couldn't be sent. {one}"),
                        [first, ..] => {
                            format!("{} files couldn't be sent. {first}", failed.len())
                        }
                        [] => String::new(),
                    }));
                }
                Err(Fault::Dropped) => {}
                Err(Fault::Cancelled) => {
                    up.clear();
                    crate::shell::notify(app, "The upload was cancelled".into(), None);
                }
                Err(Fault::Failed(e) | Fault::File(e)) => {
                    up.sent_bytes.set(up.bytes_there());
                    up.stage.set(Stage::Stopped(e));
                }
            }
        });
    }

    /// Bytes of the files that got there whole.
    fn bytes_there(&self) -> f64 {
        self.tiles.with_untracked(|t| {
            t.iter()
                .filter(|t| t.state.with_untracked(|s| *s == FileState::Sent))
                .map(|t| t.size)
                .sum()
        })
    }

    async fn new_job(&self) -> Result<String, Fault> {
        let (files, bytes) = untrack(|| {
            let left = |s: &FileState| s.is_wanted() && *s != FileState::Sent;
            (
                self.count(left) as u32,
                self.wanted_bytes() - self.bytes_there(),
            )
        });
        let request = Request::StartUpload {
            files,
            bytes: bytes as u64,
            destination: self.destination.get_untracked(),
            convert_to_dng: self.convert.get_untracked(),
        };
        match api::request(request).await {
            Ok(Response::UploadStarted { job }) => {
                self.job.set_value(Some(job.clone()));
                Ok(job)
            }
            Ok(other) => Err(Fault::Failed(format!("unexpected response: {other:?}"))),
            Err(e) => Err(Fault::Failed(e)),
        }
    }

    /// Send every new file; the ones that couldn't be sent, and why.
    async fn send_all(&self, ticket: u32) -> Result<Vec<String>, Fault> {
        let files = self.files.get_value();
        let tiles = self.tiles.get_untracked();
        let mut failed = Vec::new();
        loop {
            if !Self::still(self.run, ticket) {
                return Err(Fault::Dropped);
            }
            let is = |t: &&Tile, want: &FileState| t.state.with_untracked(|s| s == want);
            // (One stopped partway is still Sending: that first.)
            let next = tiles
                .iter()
                .find(|t| is(t, &FileState::Sending))
                .or_else(|| tiles.iter().find(|t| is(t, &FileState::New)));
            let Some(tile) = next else {
                if tiles.iter().any(|t| is(&t, &FileState::Waiting)) {
                    // Still being looked at.
                    sleep(150).await;
                    continue;
                }
                break;
            };
            tile.state.set(FileState::Sending);
            match self.send(ticket, &files[tile.index], tile).await {
                Ok(()) => tile.state.set(FileState::Sent),
                Err(Fault::File(e)) => {
                    tile.state.set(FileState::Failed(e.clone()));
                    failed.push(format!("{}: {e}", tile.name));
                }
                Err(e) => return Err(e),
            }
            self.sent_bytes.set(self.bytes_there());
        }
        let Some(job) = self.job.get_value() else {
            return Ok(failed);
        };
        for wait in WAITS {
            let request = Request::FinishUpload { job: job.clone() };
            match api::request(request).await {
                // (The connection was dead: the phone slept. If this did arrive, the
                // upload is no longer there to finish, which is as good.)
                Err(e) if e == "disconnected" => sleep(wait).await,
                Err(e) if !e.starts_with("no such upload") => return Err(Fault::Failed(e)),
                _ => break,
            }
            if !Self::still(self.run, ticket) {
                return Err(Fault::Dropped);
            }
        }
        Ok(failed)
    }

    /// Send one file. While a part is on its way the next is read.
    async fn send(&self, ticket: u32, file: &File, tile: &Tile) -> Result<(), Fault> {
        let size = file.size() as u64;
        let unreadable = |e| Fault::File(format!("can't be read: {e}"));
        let mut restarts = 0;
        let (mut offset, mut hasher) = match self.partway.get_value() {
            Some(p) if p.index == tile.index => (p.offset, p.hasher),
            _ => (0, blake3::Hasher::new()),
        };
        self.partway.set_value(None);
        let mut reading = None;
        let there = self.bytes_there();
        'parts: loop {
            self.sent_bytes.set(there + offset as f64);
            let end = (offset + UPLOAD_CHUNK).min(size);
            let begun = match reading.take() {
                Some(r) => r,
                None => begin_read(file, offset, end).map_err(unreadable)?,
            };
            let bytes = read(begun).await.map_err(unreadable)?;
            if !Self::still(self.run, ticket) {
                return Err(Fault::Dropped);
            }
            let before = hasher.clone();
            let last = end >= size;
            if !last {
                let next_end = (end + UPLOAD_CHUNK).min(size);
                reading = Some(begin_read(file, end, next_end).map_err(unreadable)?);
            }
            // The last part brings the hash; the others are hashed on their way.
            let mut hashed = last;
            if last {
                hash(&mut hasher, &bytes).await;
            }
            let whole = last.then(|| *hasher.finalize().as_bytes());
            let mut waits = WAITS.iter();
            loop {
                let job = match self.job.get_value() {
                    Some(job) => job,
                    None if offset == 0 => self.new_job().await?,
                    // A new upload knows nothing of this file's earlier parts.
                    None => {
                        (offset, hasher, reading) = (0, blake3::Hasher::new(), None);
                        continue 'parts;
                    }
                };
                let part = UploadPart {
                    job: &job,
                    index: tile.index as u32,
                    offset,
                    name: &tile.name,
                    size,
                    modified_ms: file.last_modified() as i64,
                    hash: whole,
                };
                let answer = if hashed {
                    put(&part, &bytes).await
                } else {
                    hashed = true;
                    futures_util::join!(put(&part, &bytes), hash(&mut hasher, &bytes)).0
                };
                if !Self::still(self.run, ticket) {
                    return Err(Fault::Dropped);
                }
                let again = match answer {
                    Ok((201, _)) => return Ok(()),
                    Ok((200 | 409, held)) if held.parse() == Ok(end) => {
                        offset = end;
                        continue 'parts;
                    }
                    // It arrived damaged, or the two lost track of each other.
                    Ok((409 | 422, _)) => true,
                    // The upload is over there (idle for long, or the server restarted).
                    Ok((404, _)) => {
                        self.job.set_value(None);
                        true
                    }
                    Ok((410, _)) => return Err(Fault::Cancelled),
                    Ok((503, why)) => {
                        self.job.set_value(None);
                        return Err(Fault::Failed(why));
                    }
                    Ok((status, why)) if (400..500).contains(&status) => {
                        return Err(Fault::File(format!("{why} ({status})")));
                    }
                    // Network trouble, or the server's: wait a little.
                    failed => {
                        let why = match failed {
                            Ok((status, why)) => format!("{why} ({status})"),
                            Err(e) => e,
                        };
                        let Some(&wait) = waits.next() else {
                            self.partway.set_value(Some(Partway {
                                index: tile.index,
                                offset,
                                hasher: before,
                            }));
                            return Err(Fault::Failed(format!(
                                "Safelight can't be reached. {why}"
                            )));
                        };
                        sleep(wait).await;
                        if !Self::still(self.run, ticket) {
                            return Err(Fault::Dropped);
                        }
                        false
                    }
                };
                if again {
                    restarts += 1;
                    if restarts > RESTARTS {
                        return Err(Fault::File("it keeps arriving damaged".into()));
                    }
                    (offset, hasher, reading) = (0, blake3::Hasher::new(), None);
                    continue 'parts;
                }
            }
        }
    }
}

impl FileState {
    /// One to send (or sent).
    pub fn is_wanted(&self) -> bool {
        !matches!(self, FileState::Have | FileState::Other)
    }
}

/// Short for a byte count ("12 MB", "1.4 GB").
pub fn megabytes(bytes: f64) -> String {
    const MB: f64 = (1u64 << 20) as f64;
    match bytes / MB {
        mb if mb >= 1024.0 => format!("{:.1} GB", mb / 1024.0),
        mb => format!("{mb:.0} MB"),
    }
}

/// An upload going on (or stopped by an error) while the Import dialog is closed; a tap
/// opens it. In the touch grid, and in the desktop's status bar.
#[component]
pub fn UploadStrip(app: App) -> impl IntoView {
    let up = app.uploads;
    let stopped = move || up.stage.with(|s| matches!(s, Stage::Stopped(_)));
    view! {
        <Show when=move || up.begun() && !app.import_open.get()>
            <button class="upload-strip" class:stopped=stopped title="Show the upload"
                on:click=move |_| app.import_open.set(true)>
                <span>{move || if stopped() {
                    "Upload paused. See why".to_owned()
                } else {
                    format!("Uploading {}", up.progress())
                }}</span>
                <i style:width=move || format!("{:.1}%", up.fraction() * 100.0)></i>
            </button>
        </Show>
    }
}
