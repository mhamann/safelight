//! Folder browsing (to pick an import source; see `safelight_catalog::browse`) and
//! background imports.
//!
//! Browsing lists directory names on the server to signed-in users. Safelight treats
//! every account as trusted (it's a household app); per-user permissions come later.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response as HttpResponse};
use safelight_catalog::browse::{Places, browse};
use safelight_catalog::{Catalog, ImportOptions, ImportStep};
use safelight_protocol::{Event, FolderLook, Response, SeenFile};

use crate::auth::AuthUser;
use crate::{AppState, LibraryTurn};

/// See [`safelight_protocol::source_picture_url`].
#[derive(serde::Deserialize)]
pub(crate) struct PictureQuery {
    folder: String,
    path: String,
    agent: Option<i64>,
}

/// `GET /source-picture`: a small picture of a photo that may be imported.
pub(crate) async fn source_picture(
    user: AuthUser,
    State(state): State<Arc<AppState>>,
    Query(q): Query<PictureQuery>,
) -> HttpResponse {
    if user.viewer {
        return StatusCode::FORBIDDEN.into_response();
    }
    let picture = match q.agent {
        None => {
            let path = safelight_catalog::below(Path::new(&q.folder), &q.path);
            tokio::task::spawn_blocking(move || safelight_catalog::small_picture(&path))
                .await
                .unwrap_or_default()
        }
        Some(id) => state.picture_on(id, &q.folder, &q.path).await,
    };
    match picture {
        Some(jpeg) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, max-age=600"),
            ],
            jpeg,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

impl AppState {
    /// `LookInto`: what a folder has to import.
    pub(crate) async fn look_into(
        self: &Arc<Self>,
        path: String,
        agent: Option<i64>,
    ) -> Result<Response, String> {
        let survey = match agent {
            Some(id) => self.survey_on(id, &path).await?,
            None => tokio::task::spawn_blocking(move || {
                safelight_catalog::survey(Path::new(&path), &|_| true, &|_, _| {})
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?,
        };
        let survey = Arc::new(survey);
        let asked = survey.clone();
        let new = self.read(move |c| c.new_among(&asked.files)).await?;
        Ok(Response::Look(FolderLook {
            files: survey
                .files
                .iter()
                .zip(new)
                .map(|(f, new)| SeenFile {
                    path: f.rel_path.clone(),
                    size: f.size,
                    new,
                })
                .collect(),
            failed: survey.failed.iter().take(50).cloned().collect(),
        }))
    }

    pub(crate) async fn browse(self: &Arc<Self>, path: Option<String>) -> Result<Response, String> {
        let roots: Vec<PathBuf> = self
            .read(|c| c.roots())
            .await?
            .into_iter()
            .map(|r| r.path)
            .collect();
        let places = Places {
            libraries: roots,
            home: true,
            ..Default::default()
        };
        tokio::task::spawn_blocking(move || browse(path.as_deref(), &places))
            .await
            .map_err(|e| e.to_string())?
            .map(Response::Directory)
    }

    pub(crate) async fn import(
        self: &Arc<Self>,
        source: String,
        destination: String,
        convert_to_dng: bool,
    ) -> Result<Response, String> {
        // Only into existing libraries: the web UI must not create new roots anywhere.
        let dest = PathBuf::from(&destination);
        let inside_library = self
            .read(move |c| c.root_for_path(&dest).map(|r| r.is_some()))
            .await?;
        if !inside_library {
            return Err(format!(
                "{destination} is not inside a Safelight library folder"
            ));
        }
        let opts = ImportOptions {
            destination: PathBuf::from(destination),
            convert_to_dng,
            dry_run: false,
            scan: Default::default(),
        };
        let state = self.clone();
        self.cancel.store(false, Ordering::Relaxed);
        tokio::spawn(async move {
            let turn = match state.library_turn("Import").await {
                Ok(turn) => turn,
                Err(e) => return state.emit(import_failed(e)),
            };
            let run =
                tokio::task::spawn_blocking(move || state.import_blocking(source, opts, turn));
            if let Err(e) = run.await {
                tracing::error!("import: {e}");
            }
        });
        Ok(Response::ImportStarted)
    }

    fn import_blocking(self: Arc<Self>, source: String, opts: ImportOptions, turn: LibraryTurn) {
        let state = self;
        let mut last = Instant::now();
        let result = Catalog::open(&state.catalog_path).and_then(|mut cat| {
            cat.import_from(Path::new(&source), &opts, &mut |step| {
                let (done, total) = match step {
                    ImportStep::Arrived => return state.emit(Event::LibraryChanged),
                    ImportStep::Done { done, total } => (done, total),
                };
                if done == total || last.elapsed() > Duration::from_millis(150) {
                    last = Instant::now();
                    state.emit(Event::ImportProgress { done, total });
                }
            })
        });
        drop(turn);
        state.scene_cache.clear();
        match result {
            Ok(r) => {
                tracing::info!(
                    "imported {} from {} ({} converted, {} already in library, {} failed)",
                    r.imported,
                    source,
                    r.converted,
                    r.already_in_library,
                    r.failed.len()
                );
                state.emit(Event::ImportFinished {
                    imported: r.imported,
                    converted: r.converted,
                    already_in_library: r.already_in_library,
                    failed: r.failed.len() as u64,
                    error: None,
                });
            }
            Err(e) => state.emit(import_failed(e.to_string())),
        }
        state.emit(Event::LibraryChanged);
    }
}

/// An import that did nothing, and why.
pub(crate) fn import_failed(error: String) -> Event {
    Event::ImportFinished {
        imported: 0,
        converted: 0,
        already_in_library: 0,
        failed: 0,
        error: Some(error),
    }
}
