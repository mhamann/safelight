//! A photo's original, as a file on this computer: one of its files here if it has
//! one, else fetched from the paired computer it's kept on, by whatever the server
//! registered for this catalog ([`register`]). Everything that needs pixels (Develop,
//! export, detection, merges, previews after an edit) goes through [`Catalog::original`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use rusqlite::params;
use safelight_core::PhotoId;

use crate::{Catalog, CatalogError, Result, parse_agent_root};

/// Fetches originals kept on paired computers.
pub trait Originals: Send + Sync {
    /// A local file with the content of `path` on computer `agent` (whose content is
    /// `hash`, `size` bytes). Called from blocking threads; may take a while.
    fn fetch(
        &self,
        agent: i64,
        path: &str,
        hash: [u8; 32],
        size: u64,
    ) -> std::result::Result<PathBuf, String>;
}

/// By catalog file: several servers (tests) can share a process.
static REGISTRY: LazyLock<RwLock<HashMap<PathBuf, Arc<dyn Originals>>>> =
    LazyLock::new(Default::default);

/// Fetch the originals of `catalog`'s photos on paired computers with `originals`.
pub fn register(catalog: &Path, originals: Arc<dyn Originals>) {
    REGISTRY
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(catalog.to_path_buf(), originals);
}

impl Catalog {
    /// A file on this computer with photo `id`'s original content (see the module docs).
    pub fn original(&self, id: PhotoId) -> Result<PathBuf> {
        let detail = self.photo(id)?;
        let present: Vec<&str> = detail
            .files
            .iter()
            .filter(|f| !f.missing)
            .map(|f| f.path.as_str())
            .collect();
        if let Some(local) = present.iter().find(|p| !p.starts_with("agent:")) {
            return Ok(PathBuf::from(local));
        }
        let Some(remote) = present.first() else {
            return Err(CatalogError::NotFound(format!(
                "photo {id}: every copy is missing"
            )));
        };
        self.fetch_original(remote)
    }

    /// Whether photo `id` has a file on this computer (not only on paired ones).
    pub fn has_local_file(&self, id: PhotoId) -> Result<bool> {
        Ok(self
            .photo(id)?
            .files
            .iter()
            .any(|f| !f.missing && !f.path.starts_with("agent:")))
    }

    /// `agent:<id>:<path there>` fetched to a local file.
    fn fetch_original(&self, recorded: &str) -> Result<PathBuf> {
        let (hash, size): (Vec<u8>, u64) = {
            let (file_id, _) = crate::scan::file_for_path(&self.conn, Path::new(recorded))?
                .ok_or_else(|| CatalogError::NotFound(recorded.to_owned()))?;
            self.conn.query_row(
                "SELECT hash, size FROM files WHERE id = ?1",
                params![file_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        };
        let hash: [u8; 32] = hash
            .try_into()
            .map_err(|_| CatalogError::Invalid("bad hash".into()))?;
        let (agent, there) = parse_agent_root(recorded)
            .ok_or_else(|| CatalogError::Invalid(format!("{recorded} isn't on a computer")))?;
        let originals = REGISTRY
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(self.path())
            .cloned()
            .ok_or_else(|| {
                CatalogError::Invalid(format!(
                    "{there} is on another computer; open the library through the Safelight server to use it"
                ))
            })?;
        originals
            .fetch(agent, &there, hash, size)
            .map_err(CatalogError::Invalid)
    }
}
