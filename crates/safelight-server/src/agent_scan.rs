//! Folders kept in the library where they are, on a paired computer: the agent lists
//! and reads the files there (hash, metadata, previews, XMP sidecar), and the catalog's
//! usual scan reconciles them (new, changed, moved, duplicate, missing) here. Scans run
//! when such a folder is added, on Rescan, and whenever the computer connects.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use safelight_catalog::{CatalogError, FileSource, Reading, ScanOptions, ScanReport};
use safelight_core::ListedFile;
use safelight_protocol::Response;
use safelight_protocol::agent::{AgentCall, AgentReply, KeptRoot};

use crate::AppState;

/// Files read per call (the agent reads them in parallel).
const BATCH: usize = 8;
const LIST_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const READ_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Sidecars written per call.
const SIDECAR_BATCH: usize = 100;
const SIDECAR_TIMEOUT: Duration = Duration::from_secs(2 * 60);

/// A root's files, on paired computer `agent` at `root` (as it spells the path).
pub(crate) struct AgentFiles {
    pub state: Arc<AppState>,
    pub agent: i64,
    pub root: String,
    /// Folders left out, relative to `root`.
    pub excluded: Vec<String>,
    pub handle: tokio::runtime::Handle,
}

impl FileSource for AgentFiles {
    fn list(
        &self,
        _excluded: &[PathBuf],
        report: &mut ScanReport,
    ) -> safelight_catalog::Result<Vec<ListedFile>> {
        let call = AgentCall::ListRoot(KeptRoot {
            path: self.root.clone(),
            excluded: self.excluded.clone(),
        });
        let reply =
            self.handle.block_on(
                self.state
                    .call_agent_with(self.agent, call, LIST_TIMEOUT, None),
            );
        match reply {
            Ok(AgentReply::Listed { files, problems }) => {
                report.warnings.extend(
                    problems
                        .into_iter()
                        .map(|(path, why)| (PathBuf::from(path), why)),
                );
                Ok(files)
            }
            Ok(_) => Err(CatalogError::Invalid(
                "unexpected answer from that computer".into(),
            )),
            Err(e) => {
                tracing::warn!("listing {} on agent {}: {e}", self.root, self.agent);
                Err(CatalogError::RootUnavailable(PathBuf::from(&self.root)))
            }
        }
    }

    fn read(
        &self,
        files: Vec<(ListedFile, Option<[u8; 32]>)>,
        _known: &HashSet<[u8; 32]>,
        opts: &ScanOptions,
        done: &(dyn Fn(ListedFile, Reading) + Sync),
        cancel: &AtomicBool,
    ) {
        let raw_previews = match opts.raw_previews {
            safelight_catalog::RawPreviews::Embedded => "embedded",
            safelight_catalog::RawPreviews::WhenSmall => "when-small",
            safelight_catalog::RawPreviews::Always => "always",
        };
        for batch in files.chunks(BATCH) {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let call = AgentCall::ReadFiles {
                root: self.root.clone(),
                files: batch.to_vec(),
                preview_edges: opts.preview_edges.clone(),
                jpeg_quality: opts.jpeg_quality,
                raw_previews: raw_previews.into(),
            };
            let reply = self.handle.block_on(self.state.call_agent_with(
                self.agent,
                call,
                READ_TIMEOUT,
                None,
            ));
            match reply {
                Ok(AgentReply::Readings(readings)) if readings.len() == batch.len() => {
                    for ((file, _), reading) in batch.iter().zip(readings) {
                        done(file.clone(), reading);
                    }
                }
                other => {
                    let why = match other {
                        Err(e) => e,
                        Ok(_) => "unexpected answer from that computer".into(),
                    };
                    for (file, _) in batch {
                        done(file.clone(), Err(why.clone()));
                    }
                }
            }
        }
    }
}

impl AppState {
    /// `AddAgentFolder`.
    pub(crate) async fn add_agent_folder(
        self: &Arc<Self>,
        agent: i64,
        path: String,
    ) -> Result<Response, String> {
        if !self.agents.is_online(agent) {
            return Err("that computer isn't connected".into());
        }
        // Check it's there and shared before it joins the library.
        self.call_agent(
            agent,
            AgentCall::Browse {
                path: Some(path.clone()),
            },
        )
        .await?;
        let root = self
            .write(move |c| {
                let root = c.add_agent_root(agent, &path)?;
                // (Asked for by name: no longer left out, if it was.)
                c.include_folder(&root.path)?;
                Ok(root)
            })
            .await?;
        self.emit(safelight_protocol::Event::LibraryChanged);
        self.watch_agent_roots(agent).await;
        self.start_rescan_of(Some(vec![root.path]))
    }

    /// Excluded folders changed at `path`: if it's on a (connected) paired computer,
    /// have that watch accordingly.
    pub(crate) async fn exclusions_changed(self: &Arc<Self>, path: &str) {
        if let Some((agent, _)) = safelight_catalog::parse_agent_root(path)
            && self.agents.is_online(agent)
        {
            self.watch_agent_roots(agent).await;
        }
    }

    /// Tell computer `agent` which of its folders to watch.
    async fn watch_agent_roots(self: &Arc<Self>, agent: i64) -> Vec<PathBuf> {
        let kept = self
            .read(move |c| {
                c.roots()?
                    .into_iter()
                    .filter(|r| r.agent == Some(agent))
                    .map(|r| Ok((c.exclusions_in(&r.path)?, r.path)))
                    .collect::<safelight_catalog::Result<Vec<_>>>()
            })
            .await
            .unwrap_or_default();
        let roots: Vec<PathBuf> = kept.iter().map(|(_, r)| r.clone()).collect();
        let there = kept
            .into_iter()
            .filter_map(|(excluded, r)| {
                let (_, path) = safelight_catalog::parse_agent_root(&r.to_string_lossy())?;
                Some(KeptRoot { path, excluded })
            })
            .collect();
        if let Err(e) = self
            .call_agent(agent, AgentCall::Watch { roots: there })
            .await
        {
            tracing::info!("agent {agent} isn't watching its folders: {e}");
        }
        roots
    }

    /// Files changed in `root` on computer `agent`: rescan it (once whatever scan or
    /// import is running is done).
    pub(crate) async fn agent_folder_changed(self: &Arc<Self>, agent: i64, root: &str) {
        let path = PathBuf::from(safelight_catalog::agent_root(agent, root));
        for _ in 0..60 {
            match self.start_rescan_of(Some(vec![path.clone()])) {
                Ok(_) => return,
                Err(_) => tokio::time::sleep(Duration::from_secs(10)).await,
            }
        }
    }

    /// A computer connected: watch its folders in the library and catch up on them.
    pub(crate) async fn rescan_agent_roots(self: &Arc<Self>, agent: i64) {
        let roots = self.watch_agent_roots(agent).await;
        if roots.is_empty() {
            return;
        }
        // (A scan or import already running: the next Rescan or connection catches up.)
        if let Err(e) = self.start_rescan_of(Some(roots)) {
            tracing::info!("not rescanning agent {agent}'s folders now: {e}");
        }
    }

    /// Photos kept on other computers changed: write their XMP sidecars there, now for
    /// computers that are connected, else when they connect.
    pub(crate) async fn queue_sidecars(self: &Arc<Self>, ids: Vec<safelight_core::PhotoId>) {
        match self.write(move |c| c.queue_sidecars(&ids)).await {
            Ok(0) => {}
            Ok(_) => self.write_all_waiting_sidecars().await,
            Err(e) => tracing::warn!("noting XMP sidecars to write: {e}"),
        }
    }

    pub(crate) async fn write_all_waiting_sidecars(self: &Arc<Self>) {
        for agent in self.agents.all_online() {
            self.write_waiting_sidecars(agent).await;
        }
    }

    /// Have computer `agent` write the sidecars waiting for it. Ones it can't write (a
    /// drive that's unplugged...) stay waiting for the next time.
    pub(crate) async fn write_waiting_sidecars(self: &Arc<Self>, agent: i64) {
        let _turn = self.sidecars.lock().await;
        let mut after = 0;
        loop {
            let waiting = match self
                .read(move |c| c.sidecars_waiting(agent, after, SIDECAR_BATCH))
                .await
            {
                Ok(w) if w.is_empty() => return,
                Ok(w) => w,
                Err(e) => return tracing::warn!("reading waiting XMP sidecars: {e}"),
            };
            after = waiting.last().map_or(after, |w| w.photo);
            let files = waiting
                .iter()
                .map(|w| (w.path.clone(), w.content.clone()))
                .collect();
            let results = match self
                .call_agent_with(
                    agent,
                    AgentCall::WriteSidecars { files },
                    SIDECAR_TIMEOUT,
                    None,
                )
                .await
            {
                Ok(AgentReply::SidecarsWritten(r)) if r.len() == waiting.len() => r,
                Ok(_) => return tracing::warn!("agent {agent}: unexpected answer"),
                Err(e) => {
                    return tracing::warn!("agent {agent}: XMP sidecars not written yet: {e}");
                }
            };
            let mut written = Vec::new();
            for (w, r) in waiting.iter().zip(results) {
                match r {
                    Ok(()) => written.push((w.photo, w.generation)),
                    Err(e) => tracing::warn!("agent {agent}: XMP sidecar not written yet: {e}"),
                }
            }
            let noted = self
                .write(move |c| {
                    for (photo, generation) in written {
                        c.sidecar_written(photo, generation)?;
                    }
                    Ok(())
                })
                .await;
            if let Err(e) = noted {
                return tracing::warn!("noting XMP sidecars written: {e}");
            }
        }
    }
}
