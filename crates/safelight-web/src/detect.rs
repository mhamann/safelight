//! Detections (subject, sky, people parts, for everyone or one person) for rendering
//! detected masks on the GPU: fetched from the server once per photo, detection and
//! lens correction, then attached to the settings at draw time. (Server renders
//! attach their own.) Also the faces in a photo, for picking a person.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_pipeline::DevelopSettings;
use safelight_pipeline::masks::{Alpha, Detect};

#[derive(Debug, Clone)]
pub enum Status {
    Loading,
    Ready(Arc<Alpha>),
    Failed(String),
}

/// (photo, target name, person point, lens).
type Key = (PhotoId, &'static str, Option<String>, bool);

/// Faces in a photo (fractions of the displayed photo) and its aspect ratio.
#[derive(Debug, Clone)]
pub enum Faces {
    Loading,
    Ready(Vec<[f32; 4]>, f32),
    Failed(String),
}

thread_local! {
    static STORE: RefCell<HashMap<Key, Status>> = RefCell::new(HashMap::new());
    static FACES: RefCell<HashMap<(PhotoId, bool), Faces>> = RefCell::new(HashMap::new());
    /// Profile looks by name (`None` while loading or when unavailable).
    static LOOKS: RefCell<HashMap<String, Option<Arc<safelight_pipeline::look::Look>>>> =
        RefCell::new(HashMap::new());
    /// Adaptive looks' tone per photo (`None` while loading or when unavailable).
    static ADAPTIVE: RefCell<HashMap<PhotoId, Option<safelight_pipeline::look::AdaptiveTone>>> =
        RefCell::new(HashMap::new());
    /// Bumped whenever a detection arrives (or fails): redraw.
    static CHANGED: ArcRwSignal<u64> = ArcRwSignal::new(0);
}

/// Track this to redraw when detections arrive.
pub fn changed() -> ArcRwSignal<u64> {
    CHANGED.with(Clone::clone)
}

/// Where a detection is served (`png`: as an image, for showing it).
pub fn url(id: PhotoId, what: Detect, lens: bool, png: bool) -> String {
    let mut q = Vec::new();
    if lens {
        q.push("lens=1".to_owned());
    }
    if let Some(p) = what.person_key() {
        q.push(format!("person={p}"));
    }
    if png {
        // Versioned: the image is cached, and its format has changed before.
        q.push("png=1&v=2".to_owned());
    }
    let q = if q.is_empty() {
        String::new()
    } else {
        format!("?{}", q.join("&"))
    };
    format!("/detect/{id}/{}{q}", what.target.name())
}

/// A detection's state, starting its download if it hasn't been asked for.
pub fn status(id: PhotoId, what: Detect, lens: bool) -> Status {
    let key = (id, what.target.name(), what.person_key(), lens);
    if let Some(s) = STORE.with(|s| s.borrow().get(&key).cloned()) {
        return s;
    }
    STORE.with(|s| s.borrow_mut().insert(key.clone(), Status::Loading));
    leptos::task::spawn_local(async move {
        let result = match crate::gpu::fetch_detection(&url(id, what, lens, false)).await {
            Ok(bytes) => match Alpha::from_bytes(&bytes) {
                Some(a) => Status::Ready(Arc::new(a)),
                None => Status::Failed("bad detection data".into()),
            },
            Err(e) => Status::Failed(e),
        };
        STORE.with(|s| s.borrow_mut().insert(key, result));
        CHANGED.with(|c| c.update(|n| *n += 1));
    });
    Status::Loading
}

/// `settings` with its detected masks' detections attached, as far as they've
/// arrived (the rest are fetched; [`changed`] fires when they're in).
pub fn attach(id: PhotoId, lens: bool, settings: &DevelopSettings) -> DevelopSettings {
    let mut out = settings.clone();
    out.attach_look(look);
    out.attach_adaptive(|| adaptive(id));
    if !settings.detections_needed().is_empty() {
        out.attach_detections(|what| match status(id, what, lens) {
            Status::Ready(a) => Some(a),
            _ => None,
        });
    }
    out
}

/// The faces in a photo, starting to find them if not asked for yet ([`changed`]
/// fires when they're in).
pub fn faces(id: PhotoId, lens: bool) -> Faces {
    if let Some(f) = FACES.with(|f| f.borrow().get(&(id, lens)).cloned()) {
        return f;
    }
    FACES.with(|f| f.borrow_mut().insert((id, lens), Faces::Loading));
    leptos::task::spawn_local(async move {
        let result =
            match crate::api::request(safelight_protocol::Request::Faces { id, lens }).await {
                Ok(safelight_protocol::Response::Faces { faces, aspect, .. }) => {
                    Faces::Ready(faces, aspect)
                }
                Ok(_) => Faces::Failed("unexpected answer".into()),
                Err(e) => Faces::Failed(e),
            };
        FACES.with(|f| f.borrow_mut().insert((id, lens), result));
        CHANGED.with(|c| c.update(|n| *n += 1));
    });
    Faces::Loading
}

/// A profile look's data, starting its download if not asked for yet ([`changed`]
/// fires when it's in).
fn look(name: &str) -> Option<Arc<safelight_pipeline::look::Look>> {
    if let Some(l) = LOOKS.with(|l| l.borrow().get(name).cloned()) {
        return l;
    }
    LOOKS.with(|l| l.borrow_mut().insert(name.to_owned(), None));
    let name = name.to_owned();
    leptos::task::spawn_local(async move {
        let url = format!(
            "/look/{}",
            js_sys::encode_uri_component(&name)
                .as_string()
                .unwrap_or_default()
        );
        let look = match crate::gpu::fetch_detection(&url).await {
            Ok(bytes) => safelight_protocol::decode(&bytes).ok().map(Arc::new),
            Err(e) => {
                leptos::logging::warn!("look {name}: {e}");
                None
            }
        };
        LOOKS.with(|l| l.borrow_mut().insert(name, look));
        CHANGED.with(|c| c.update(|n| *n += 1));
    });
    None
}

/// A photo's adaptive tone, starting its download if not asked for yet ([`changed`]
/// fires when it's in).
fn adaptive(id: PhotoId) -> Option<safelight_pipeline::look::AdaptiveTone> {
    if let Some(t) = ADAPTIVE.with(|a| a.borrow().get(&id).copied()) {
        return t;
    }
    ADAPTIVE.with(|a| a.borrow_mut().insert(id, None));
    leptos::task::spawn_local(async move {
        let tone = match crate::gpu::fetch_detection(&format!("/adaptive/{id}")).await {
            Ok(bytes) => safelight_protocol::decode(&bytes).ok(),
            Err(e) => {
                leptos::logging::warn!("adaptive tone for {id}: {e}");
                None
            }
        };
        ADAPTIVE.with(|a| a.borrow_mut().insert(id, tone));
        CHANGED.with(|c| c.update(|n| *n += 1));
    });
    None
}
