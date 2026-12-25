//! Listing folders to pick an import source from: on the server for signed-in users,
//! and on a paired computer (`safelight agent`), where only removable volumes and the
//! folders its owner shared may be listed.

use std::path::{Path, PathBuf};

use safelight_core::{DirEntry, DirListing, MediaKind};

const MAX_ENTRIES: usize = 2000;
/// macOS system volumes that show up under /Volumes but never hold photos.
#[cfg(not(windows))]
const SYSTEM_VOLUMES: &[&str] = &[
    "Recovery",
    "Preboot",
    "VM",
    "Update",
    "xarts",
    "iSCPreboot",
    "Hardware",
];

/// What may be listed, and the starting points.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// Library roots (marked as such, and starting points).
    pub libraries: Vec<PathBuf>,
    /// Folders shared by the owner (starting points).
    pub shared: Vec<PathBuf>,
    /// Offer the home folder as a starting point.
    pub home: bool,
    /// Only list inside volumes, libraries and shared folders (an agent). Otherwise
    /// anything readable may be listed (the server, to its own signed-in users).
    pub restricted: bool,
}

/// `path` canonicalized, without Windows' `\\?\` prefix for ordinary drive paths (so
/// paths compare and display the way people type them).
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    let p = path.canonicalize()?;
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\")
            && !rest.starts_with("UNC\\")
        {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(p)
}

fn is_card(path: &Path) -> bool {
    path.join("DCIM").is_dir()
}

/// Mounted removable/external volumes, where camera cards show up.
pub fn volumes() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        // Every drive but the system one (C:, which isn't "removable").
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:", letter as char);
            if drive.eq_ignore_ascii_case(&system) {
                continue;
            }
            let root = PathBuf::from(format!("{drive}\\"));
            if std::fs::metadata(&root).is_ok() {
                out.push(root);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let mut add_children = |dir: &Path, depth: usize| {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let path = e.path();
                // Skip symlinks: on macOS the boot volume appears in /Volumes as a link to "/".
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                let name = e.file_name().to_string_lossy().into_owned();
                if !is_dir || name.starts_with('.') || SYSTEM_VOLUMES.contains(&name.as_str()) {
                    continue;
                }
                if depth == 0 {
                    out.push(path);
                } else if let Ok(inner) = std::fs::read_dir(&path) {
                    // /media/<user>/<volume>, /run/media/<user>/<volume>
                    out.extend(inner.flatten().map(|i| i.path()).filter(|p| p.is_dir()));
                }
            }
        };
        add_children(Path::new("/Volumes"), 0);
        add_children(Path::new("/mnt"), 0);
        add_children(Path::new("/media"), 1);
        add_children(Path::new("/run/media"), 1);
    }
    out
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn entry(path: &Path, libraries: &[PathBuf], name: Option<String>) -> DirEntry {
    DirEntry {
        name: name.unwrap_or_else(|| display_name(path)),
        path: path.display().to_string(),
        is_card: is_card(path),
        is_library: libraries.iter().any(|r| r == path),
    }
}

impl Places {
    /// The folders everything listed must be inside (when restricted).
    fn allowed(&self) -> Vec<PathBuf> {
        volumes()
            .into_iter()
            .chain(self.libraries.iter().cloned())
            .chain(self.shared.iter().cloned())
            .filter_map(|p| canonical(&p).ok())
            .collect()
    }

    /// Whether `path` (canonical) may be listed or read.
    pub fn permits(&self, path: &Path) -> bool {
        !self.restricted || self.allowed().iter().any(|a| path.starts_with(a))
    }
}

/// List `path` (or, with `None`, the starting points: cards first, then other volumes,
/// libraries, shared folders and home).
pub fn browse(path: Option<&str>, places: &Places) -> Result<DirListing, String> {
    let libraries = &places.libraries;
    let Some(path) = path else {
        let mut vols: Vec<DirEntry> = volumes()
            .iter()
            .map(|v| entry(v, libraries, None))
            .collect();
        vols.sort_by_key(|e| (!e.is_card, e.name.to_lowercase()));
        let mut entries = vols;
        entries.extend(
            libraries
                .iter()
                .map(|r| entry(r, libraries, Some(format!("{} (library)", r.display())))),
        );
        entries.extend(
            places
                .shared
                .iter()
                .map(|r| entry(r, libraries, Some(display_name(r)))),
        );
        if places.home
            && let Some(home) = home()
        {
            entries.push(entry(&home, libraries, Some("Home".into())));
        }
        return Ok(DirListing {
            path: None,
            parent: None,
            entries,
            photo_count: 0,
        });
    };
    let dir = canonical(Path::new(path)).map_err(|e| format!("{path}: {e}"))?;
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    if !places.permits(&dir) {
        return Err(format!("{} isn't shared", dir.display()));
    }
    let mut entries = Vec::new();
    let mut photo_count = 0;
    for e in std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            if entries.len() < MAX_ENTRIES {
                entries.push(entry(&e.path(), libraries, Some(name)));
            }
        } else if Path::new(&name)
            .extension()
            .and_then(|x| x.to_str())
            .and_then(MediaKind::from_extension)
            .is_some()
        {
            photo_count += 1;
        }
    }
    entries.sort_by_key(|e| e.name.to_lowercase());
    // Going up past a shared folder leads back to the starting points.
    let parent = dir.parent().filter(|p| places.permits(p));
    Ok(DirListing {
        parent: parent.map(|p| p.display().to_string()),
        path: Some(dir.display().to_string()),
        entries,
        photo_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_folders_counts_photos_and_flags_cards() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("EOS_DIGITAL");
        std::fs::create_dir_all(card.join("DCIM/100CANON")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".hidden")).unwrap();
        std::fs::write(tmp.path().join("a.CR3"), b"x").unwrap();
        std::fs::write(tmp.path().join("notes.txt"), b"x").unwrap();
        let root = canonical(tmp.path()).unwrap();
        let places = Places {
            libraries: vec![root.clone()],
            home: true,
            ..Default::default()
        };
        let listing = browse(Some(root.to_str().unwrap()), &places).unwrap();
        assert_eq!(listing.photo_count, 1);
        assert_eq!(listing.entries.len(), 1, "hidden folders are skipped");
        assert!(listing.entries[0].is_card);
        assert!(browse(Some("/definitely/not/here"), &places).is_err());
        let start = browse(None, &places).unwrap();
        assert!(
            start
                .entries
                .iter()
                .any(|e| e.is_library && e.path == root.display().to_string())
        );
    }

    #[test]
    fn restricted_lists_only_inside_shared_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("Pictures");
        std::fs::create_dir_all(shared.join("2026")).unwrap();
        std::fs::create_dir_all(tmp.path().join("Private")).unwrap();
        let shared = canonical(&shared).unwrap();
        let places = Places {
            shared: vec![shared.clone()],
            restricted: true,
            ..Default::default()
        };
        let start = browse(None, &places).unwrap();
        assert!(
            start
                .entries
                .iter()
                .any(|e| e.path == shared.display().to_string())
        );
        assert!(!start.entries.iter().any(|e| e.name == "Home"));

        let inside = browse(Some(shared.join("2026").to_str().unwrap()), &places).unwrap();
        assert_eq!(inside.parent.as_deref(), Some(shared.to_str().unwrap()));
        // At the shared folder, "up" goes back to the starting points.
        assert_eq!(
            browse(Some(shared.to_str().unwrap()), &places)
                .unwrap()
                .parent,
            None
        );

        let private = tmp.path().join("Private");
        assert!(browse(Some(private.to_str().unwrap()), &places).is_err());
        // Nor through `..`.
        let sneaky = shared.join("..").join("Private");
        assert!(browse(Some(sneaky.to_str().unwrap()), &places).is_err());
    }
}
