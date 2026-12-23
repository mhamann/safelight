//! Detections (subject, sky) for rendering detected masks on the GPU: fetched from the
//! server once per photo, target and lens correction, then attached to the settings
//! at draw time. (Server renders attach their own.)

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_pipeline::DevelopSettings;
use safelight_pipeline::masks::{Alpha, Target};

#[derive(Debug, Clone)]
pub enum Status {
    Loading,
    Ready(Arc<Alpha>),
    Failed(String),
}

type Key = (PhotoId, Target, bool);

thread_local! {
    static STORE: RefCell<HashMap<Key, Status>> = RefCell::new(HashMap::new());
    /// Bumped whenever a detection arrives (or fails): redraw.
    static CHANGED: ArcRwSignal<u64> = ArcRwSignal::new(0);
}

/// Track this to redraw when detections arrive.
pub fn changed() -> ArcRwSignal<u64> {
    CHANGED.with(Clone::clone)
}

/// Where a detection is served (`png`: as an image, for showing it).
pub fn url(id: PhotoId, target: Target, lens: bool, png: bool) -> String {
    let mut q = Vec::new();
    if lens {
        q.push("lens=1");
    }
    if png {
        // Versioned: the image is cached, and its format has changed before.
        q.push("png=1&v=2");
    }
    let q = if q.is_empty() {
        String::new()
    } else {
        format!("?{}", q.join("&"))
    };
    format!("/detect/{id}/{}{q}", target.name())
}

/// A detection's state, starting its download if it hasn't been asked for.
pub fn status(id: PhotoId, target: Target, lens: bool) -> Status {
    let key = (id, target, lens);
    if let Some(s) = STORE.with(|s| s.borrow().get(&key).cloned()) {
        return s;
    }
    STORE.with(|s| s.borrow_mut().insert(key, Status::Loading));
    leptos::task::spawn_local(async move {
        let result = match crate::gpu::fetch_detection(&url(id, target, lens, false)).await {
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
    if !settings.detections_needed().is_empty() {
        out.attach_detections(|target| match status(id, target, lens) {
            Status::Ready(a) => Some(a),
            _ => None,
        });
    }
    out
}
