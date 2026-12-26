//! One-way import of library data from a Lightroom Classic catalog (`.lrcat`).
//!
//! Brings over ratings, pick/reject flags, color labels, captions, keywords, manual
//! collections and develop settings (what maps onto Safelight's; see
//! [`crate::lightroom_develop`]) for photos Safelight has already scanned. A photo
//! that already has a Safelight edit keeps it unless asked otherwise.
//!
//! The `.lrcat` is opened read-only and `immutable`, so this is safe to run while
//! Lightroom has the catalog open, and it can never modify the catalog.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::NaiveDateTime;
use rusqlite::{Connection, OpenFlags, params};
use safelight_core::{CollectionKind, ColorLabel, Flag, PhotoId};

use crate::{Catalog, CatalogError, Result, fts, join_file_path, now};

#[derive(Debug, Clone, Default)]
pub struct LightroomImportOptions {
    /// Report what would change without writing anything.
    pub dry_run: bool,
    /// Don't import develop settings.
    pub skip_develop: bool,
    /// Replace edits made in Safelight with Lightroom's.
    pub overwrite_develop: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LightroomImportReport {
    pub lightroom_photos: u64,
    pub virtual_copies_skipped: u64,
    pub matched_by_path: u64,
    pub matched_by_name_and_time: u64,
    pub unmatched: u64,
    /// A few unmatched paths, to help diagnose (e.g. photos never scanned into Safelight).
    pub unmatched_examples: Vec<String>,
    pub ratings: u64,
    pub flags: u64,
    pub color_labels: u64,
    pub captions: u64,
    pub keywords: u64,
    pub keyword_links: u64,
    pub collections: u64,
    pub collection_links: u64,
    pub smart_collections_skipped: Vec<String>,
    pub unknown_color_labels: Vec<String>,
    /// Photos whose Lightroom edit was imported.
    pub develop_edits: u64,
    /// Photos that already had a Safelight edit, left alone.
    pub develop_kept: u64,
    /// Lightroom adjustments with no Safelight equivalent: how many photos use each.
    pub develop_unsupported: std::collections::BTreeMap<String, u64>,
    /// The photos whose edit changed (their previews need rebuilding).
    #[serde(skip)]
    pub edited: Vec<PhotoId>,
}

/// `(photo, rating, flag, label, caption)`; `None` means "leave as is".
type FieldUpdate = (
    PhotoId,
    Option<u8>,
    Option<Flag>,
    Option<ColorLabel>,
    Option<String>,
);

struct LrImage {
    id: i64,
    path: String,
    file_name: String,
    capture_time: Option<String>,
    rating: u8,
    pick: i8,
    label: String,
    caption: Option<String>,
}

fn open_lrcat(path: &Path) -> Result<Connection> {
    if !path.is_file() {
        return Err(CatalogError::NotFound(path.display().to_string()));
    }
    let encoded: String = crate::path_to_str(path)?
        .chars()
        .map(|c| match c {
            '%' => "%25".to_string(),
            '?' => "%3f".to_string(),
            '#' => "%23".to_string(),
            c => c.to_string(),
        })
        .collect();
    let conn = Connection::open_with_flags(
        format!("file:{encoded}?immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // Fail early with a clear message if this isn't a Lightroom catalog.
    conn.query_row("SELECT count(*) FROM Adobe_images", [], |r| {
        r.get::<_, i64>(0)
    })
    .map_err(|_| {
        CatalogError::Invalid(format!(
            "{} doesn't look like a Lightroom Classic catalog",
            path.display()
        ))
    })?;
    Ok(conn)
}

/// Walk a parent-linked tree (keywords or collections) into `/`-joined paths.
fn tree_paths(nodes: &HashMap<i64, (Option<i64>, Option<String>)>) -> HashMap<i64, String> {
    let mut out = HashMap::new();
    for &id in nodes.keys() {
        let mut names = Vec::new();
        let mut cursor = Some(id);
        let mut guard = 0;
        while let Some(c) = cursor {
            let Some((parent, name)) = nodes.get(&c) else {
                break;
            };
            if let Some(n) = name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                names.push(n.replace('/', "-"));
            }
            cursor = *parent;
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        if !names.is_empty() {
            names.reverse();
            out.insert(id, names.join("/"));
        }
    }
    out
}

impl Catalog {
    pub fn import_lightroom(
        &mut self,
        lrcat: &Path,
        opts: &LightroomImportOptions,
    ) -> Result<LightroomImportReport> {
        let lr = open_lrcat(lrcat)?;
        let mut report = LightroomImportReport::default();

        // --- Lightroom photos -------------------------------------------------------
        let mut images = Vec::new();
        {
            let mut stmt = lr.prepare(
                "SELECT i.id_local, r.absolutePath || f.pathFromRoot || fi.baseName || ifnull('.' || fi.extension, ''),
                        fi.baseName || ifnull('.' || fi.extension, ''), i.captureTime, i.rating, i.pick,
                        ifnull(i.colorLabels, ''), i.masterImage, iptc.caption
                 FROM Adobe_images i
                 JOIN AgLibraryFile fi ON fi.id_local = i.rootFile
                 JOIN AgLibraryFolder f ON f.id_local = fi.folder
                 JOIN AgLibraryRootFolder r ON r.id_local = f.rootFolder
                 LEFT JOIN AgLibraryIPTC iptc ON iptc.image = i.id_local",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    LrImage {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        file_name: r.get(2)?,
                        capture_time: r.get(3)?,
                        rating: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0).clamp(0.0, 5.0) as u8,
                        pick: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0) as i8,
                        label: r.get(6)?,
                        caption: r
                            .get::<_, Option<String>>(8)?
                            .filter(|c| !c.trim().is_empty()),
                    },
                    r.get::<_, Option<i64>>(7)?.is_some(),
                ))
            })?;
            for row in rows {
                let (img, is_virtual_copy) = row?;
                report.lightroom_photos += 1;
                if is_virtual_copy {
                    report.virtual_copies_skipped += 1;
                } else {
                    images.push(img);
                }
            }
        }

        // --- Match to Safelight photos ----------------------------------------------
        let mut by_path: HashMap<String, PhotoId> = HashMap::new();
        let mut by_name_time: HashMap<(String, String), Option<PhotoId>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT f.photo_id, r.path, d.rel_path, f.name, p.capture_time FROM files f
                 JOIN folders d ON d.id = f.folder_id JOIN roots r ON r.id = d.root_id
                 JOIN photos p ON p.id = f.photo_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    join_file_path(
                        &r.get::<_, String>(1)?,
                        &r.get::<_, String>(2)?,
                        &r.get::<_, String>(3)?,
                    ),
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<NaiveDateTime>>(4)?,
                ))
            })?;
            for row in rows {
                let (photo_id, path, name, capture) = row?;
                by_path.insert(path.to_string_lossy().into_owned(), photo_id);
                if let Some(t) = capture {
                    let key = (
                        name.to_lowercase(),
                        t.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    );
                    by_name_time
                        .entry(key)
                        .and_modify(|e| {
                            if *e != Some(photo_id) {
                                *e = None; // ambiguous
                            }
                        })
                        .or_insert(Some(photo_id));
                }
            }
        }
        let mut matched: HashMap<i64, PhotoId> = HashMap::new();
        for img in &images {
            if let Some(&id) = by_path.get(&img.path) {
                report.matched_by_path += 1;
                matched.insert(img.id, id);
                continue;
            }
            let key = img
                .capture_time
                .as_deref()
                .filter(|t| t.len() >= 19)
                .map(|t| (img.file_name.to_lowercase(), t[..19].to_owned()));
            if let Some(Some(id)) = key.and_then(|k| by_name_time.get(&k).copied()) {
                report.matched_by_name_and_time += 1;
                matched.insert(img.id, id);
                continue;
            }
            report.unmatched += 1;
            if report.unmatched_examples.len() < 5 {
                report.unmatched_examples.push(img.path.clone());
            }
        }

        // --- Keywords ---------------------------------------------------------------
        let keyword_nodes: HashMap<i64, (Option<i64>, Option<String>)> = lr
            .prepare("SELECT id_local, parent, name FROM AgLibraryKeyword")?
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?;
        let keyword_paths = tree_paths(&keyword_nodes);
        let keyword_links: Vec<(i64, i64)> = lr
            .prepare("SELECT image, tag FROM AgLibraryKeywordImage")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;

        // --- Collections ------------------------------------------------------------
        let mut collection_nodes: HashMap<i64, (Option<i64>, Option<String>)> = HashMap::new();
        let mut manual_collections: HashSet<i64> = HashSet::new();
        {
            let mut stmt =
                lr.prepare("SELECT id_local, parent, name, creationId, ifnull(systemOnly, 0) FROM AgLibraryCollection")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, f64>(4)? != 0.0,
                ))
            })?;
            for row in rows {
                let (id, parent, name, creation, system_only) = row?;
                collection_nodes.insert(id, (parent, name.clone()));
                if system_only {
                    continue;
                }
                match creation.as_str() {
                    "com.adobe.ag.library.collection" => {
                        manual_collections.insert(id);
                    }
                    "com.adobe.ag.library.smart_collection" => report
                        .smart_collections_skipped
                        .push(name.unwrap_or_default()),
                    _ => {}
                }
            }
        }
        let collection_paths = tree_paths(&collection_nodes);
        let collection_links: Vec<(i64, i64, Option<f64>)> = lr
            .prepare(
                "SELECT collection, image, positionInCollection FROM AgLibraryCollectionImage",
            )?
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, Option<f64>>(2).ok().flatten(),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;

        // --- Develop settings ---------------------------------------------------------
        let mut develop_plan: Vec<(PhotoId, safelight_pipeline::DevelopSettings)> = Vec::new();
        if !opts.skip_develop {
            let existing: HashSet<PhotoId> = self
                .conn
                .prepare("SELECT photo_id FROM develop")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            // Masks are stored on the unrotated image: they need its orientation and
            // aspect to land in the right place.
            let mut stmt = lr.prepare(
                "SELECT s.image, s.text, i.orientation, i.fileWidth, i.fileHeight
                 FROM Adobe_imageDevelopSettings s LEFT JOIN Adobe_images i ON i.id_local = s.image
                 WHERE s.text IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                let aspect = match (r.get::<_, Option<f64>>(3)?, r.get::<_, Option<f64>>(4)?) {
                    (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some((w / h) as f32),
                    _ => None,
                };
                let frame = crate::lightroom_develop::LrFrame {
                    orientation: r
                        .get::<_, Option<String>>(2)?
                        .as_deref()
                        .and_then(crate::lightroom_develop::lr_orientation)
                        .unwrap_or(1),
                    aspect,
                };
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, frame))
            })?;
            let mut planned = HashSet::new();
            for row in rows {
                let (image, text, frame) = row?;
                let Some(&photo_id) = matched.get(&image) else {
                    continue;
                };
                let Some(mapped) = crate::lightroom_develop::map_develop_in(&text, frame) else {
                    continue;
                };
                crate::lightroom_develop::tally(
                    &mut report.develop_unsupported,
                    &mapped.unsupported,
                );
                // Every Lightroom photo names a camera profile; on its own that's not
                // an edit (untouched photos keep Safelight's default look).
                let untouched = safelight_pipeline::DevelopSettings {
                    profile: safelight_pipeline::ProfileChoice::default(),
                    ..mapped.settings.clone()
                }
                .is_default();
                if untouched || !planned.insert(photo_id) {
                    continue;
                }
                if existing.contains(&photo_id) && !opts.overwrite_develop {
                    report.develop_kept += 1;
                    continue;
                }
                develop_plan.push((photo_id, mapped.settings));
            }
            report.develop_edits = develop_plan.len() as u64;
            report.edited = develop_plan.iter().map(|(id, _)| *id).collect();
        }

        // --- Plan -------------------------------------------------------------------
        let mut field_updates: Vec<FieldUpdate> = Vec::new();
        for img in &images {
            let Some(&photo_id) = matched.get(&img.id) else {
                continue;
            };
            let rating = (img.rating > 0).then_some(img.rating);
            let flag = (img.pick != 0).then(|| Flag::from_i8(img.pick));
            let label = match img.label.trim() {
                "" => None,
                l => match l.parse::<ColorLabel>() {
                    Ok(c) => Some(c),
                    Err(_) => {
                        if !report.unknown_color_labels.iter().any(|u| u == l) {
                            report.unknown_color_labels.push(l.to_owned());
                        }
                        None
                    }
                },
            };
            report.ratings += rating.is_some() as u64;
            report.flags += flag.is_some() as u64;
            report.color_labels += label.is_some() as u64;
            report.captions += img.caption.is_some() as u64;
            if rating.is_some() || flag.is_some() || label.is_some() || img.caption.is_some() {
                field_updates.push((photo_id, rating, flag, label, img.caption.clone()));
            }
        }
        let keyword_plan: Vec<(PhotoId, String)> = keyword_links
            .iter()
            .filter_map(|(image, tag)| {
                Some((*matched.get(image)?, keyword_paths.get(tag)?.clone()))
            })
            .collect();
        let used_keywords: HashSet<&String> = keyword_plan.iter().map(|(_, k)| k).collect();
        report.keywords = used_keywords.len() as u64;
        report.keyword_links = keyword_plan.len() as u64;

        let collection_plan: Vec<(String, PhotoId, Option<f64>)> = collection_links
            .iter()
            .filter(|(c, _, _)| manual_collections.contains(c))
            .filter_map(|(c, image, pos)| {
                Some((collection_paths.get(c)?.clone(), *matched.get(image)?, *pos))
            })
            .collect();
        report.collections = manual_collections
            .iter()
            .filter(|c| collection_paths.contains_key(c))
            .count() as u64;
        report.collection_links = collection_plan.len() as u64;

        if opts.dry_run {
            return Ok(report);
        }

        // --- Apply ------------------------------------------------------------------
        let mut keyword_ids: HashMap<String, i64> = HashMap::new();
        for path in used_keywords {
            keyword_ids.insert(path.clone(), self.ensure_keyword(path)?);
        }
        let mut collection_ids: HashMap<String, i64> = HashMap::new();
        for c in &manual_collections {
            if let Some(path) = collection_paths.get(c) {
                collection_ids.insert(
                    path.clone(),
                    self.ensure_collection(path, CollectionKind::Manual)?,
                );
            }
        }

        let tx = self.conn.transaction()?;
        let mut touched: HashSet<PhotoId> = HashSet::new();
        let ts = now();
        for (photo_id, rating, flag, label, caption) in &field_updates {
            tx.execute(
                "UPDATE photos SET rating = ifnull(?2, rating), flag = ifnull(?3, flag),
                     color_label = ifnull(?4, color_label), caption = ifnull(?5, caption), updated_at = ?6
                 WHERE id = ?1",
                params![photo_id, rating, flag.map(Flag::as_i8), label.map(ColorLabel::as_str), caption, ts],
            )?;
            touched.insert(*photo_id);
        }
        for (photo_id, path) in &keyword_plan {
            tx.execute(
                "INSERT OR IGNORE INTO photo_keywords (photo_id, keyword_id) VALUES (?1, ?2)",
                params![photo_id, keyword_ids[path]],
            )?;
            touched.insert(*photo_id);
        }
        for (path, photo_id, pos) in &collection_plan {
            tx.execute(
                "INSERT OR IGNORE INTO collection_photos (collection_id, photo_id, position) VALUES (?1, ?2, ?3)",
                params![collection_ids[path], photo_id, pos.map(|p| p as i64)],
            )?;
            touched.insert(*photo_id);
        }
        for (photo_id, settings) in &develop_plan {
            let json = crate::develop::to_json(settings)?;
            tx.execute(
                "INSERT INTO develop (photo_id, settings, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (photo_id) DO UPDATE SET settings = excluded.settings, updated_at = excluded.updated_at",
                params![photo_id, json, ts],
            )?;
            tx.execute(
                "INSERT INTO develop_history (photo_id, settings, label, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![photo_id, json, "Imported from Lightroom", ts],
            )?;
        }
        for id in touched {
            fts::refresh(&tx, id)?;
        }
        tx.commit()?;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::write_jpeg;

    /// Build a tiny fake .lrcat with just the tables and columns the importer reads.
    fn fake_lrcat(path: &Path, photo_root: &Path) {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE AgLibraryRootFolder (id_local INTEGER PRIMARY KEY, absolutePath TEXT);
             CREATE TABLE AgLibraryFolder (id_local INTEGER PRIMARY KEY, rootFolder INTEGER, pathFromRoot TEXT);
             CREATE TABLE AgLibraryFile (id_local INTEGER PRIMARY KEY, folder INTEGER, baseName TEXT, extension TEXT);
             CREATE TABLE Adobe_images (id_local INTEGER PRIMARY KEY, rootFile INTEGER, captureTime TEXT,
                 rating, pick, colorLabels, masterImage INTEGER, orientation TEXT, fileWidth, fileHeight);
             CREATE TABLE AgLibraryIPTC (id_local INTEGER PRIMARY KEY, image INTEGER, caption TEXT);
             CREATE TABLE AgLibraryKeyword (id_local INTEGER PRIMARY KEY, parent INTEGER, name TEXT);
             CREATE TABLE AgLibraryKeywordImage (id_local INTEGER PRIMARY KEY, image INTEGER, tag INTEGER);
             CREATE TABLE AgLibraryCollection (id_local INTEGER PRIMARY KEY, parent INTEGER, name TEXT,
                 creationId TEXT, systemOnly);
             CREATE TABLE AgLibraryCollectionImage (id_local INTEGER PRIMARY KEY, collection INTEGER,
                 image INTEGER, positionInCollection);
             CREATE TABLE Adobe_imageDevelopSettings (id_local INTEGER PRIMARY KEY, image INTEGER, text);",
        )
        .unwrap();
        let root = format!("{}/", photo_root.canonicalize().unwrap().display());
        c.execute("INSERT INTO AgLibraryRootFolder VALUES (1, ?1)", [root])
            .unwrap();
        c.execute_batch(
            "INSERT INTO AgLibraryFolder VALUES (1, 1, '2025/');
             INSERT INTO AgLibraryFile VALUES (1, 1, 'a', 'jpg'), (2, 1, 'b', 'jpg'), (3, 1, 'gone', 'dng');
             INSERT INTO Adobe_images VALUES (10, 1, '2025-12-25T10:00:00', 4.0, 1.0, 'Red', NULL, 'AB', 96, 64),
                                             (11, 2, NULL, 0.0, -1.0, 'Fuchsia', NULL, 'AB', 96, 64),
                                             (12, 1, NULL, 5.0, 0.0, '', 10, 'AB', 96, 64),
                                             (13, 3, NULL, 2.0, 0.0, '', NULL, NULL, NULL, NULL);
             INSERT INTO AgLibraryIPTC VALUES (1, 10, 'Christmas morning');
             INSERT INTO AgLibraryKeyword VALUES (1, NULL, NULL), (2, 1, 'People'), (3, 2, 'Charlotte');
             INSERT INTO AgLibraryKeywordImage VALUES (1, 10, 3);
             INSERT INTO AgLibraryCollection VALUES (1, NULL, 'Family', 'com.adobe.ag.library.group', 0),
                 (2, 1, 'Cards', 'com.adobe.ag.library.collection', 0),
                 (3, NULL, 'Five stars', 'com.adobe.ag.library.smart_collection', 0);
             INSERT INTO AgLibraryCollectionImage VALUES (1, 2, 10, 1.0), (2, 2, 11, 2.0);
             INSERT INTO Adobe_imageDevelopSettings VALUES
                 (1, 10, 's = { WhiteBalance = \"As Shot\", Exposure2012 = 0.5, Highlights2012 = -30, Clarity2012 = 15 }'),
                 (2, 11, 's = { WhiteBalance = \"As Shot\", Exposure2012 = 0, Sharpness = 40, ColorNoiseReduction = 25 }');",
        )
        .unwrap();
    }

    #[test]
    fn imports_library_data() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        write_jpeg(&lib.join("2025/a.jpg"), 1);
        write_jpeg(&lib.join("2025/b.jpg"), 2);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &Default::default(), &mut |_| {}).unwrap();
        let lrcat = tmp.path().join("Lightroom Catalog.lrcat");
        fake_lrcat(&lrcat, &lib);

        let dry = cat
            .import_lightroom(
                &lrcat,
                &LightroomImportOptions {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            (
                dry.lightroom_photos,
                dry.virtual_copies_skipped,
                dry.matched_by_path,
                dry.unmatched
            ),
            (4, 1, 2, 1)
        );
        assert_eq!(cat.stats().unwrap().rated, 0, "dry run writes nothing");

        // b.jpg already has a Safelight edit: it's kept.
        let b = cat
            .photo_id_for_path(&lib.join("2025/b.jpg"))
            .unwrap()
            .unwrap();
        let mine = safelight_pipeline::DevelopSettings {
            exposure: -1.0,
            ..Default::default()
        };
        cat.set_develop(&[b], &mine, None).unwrap();
        let r = cat.import_lightroom(&lrcat, &Default::default()).unwrap();
        // a.jpg gets Lightroom's edit; b.jpg's Lightroom record is all defaults anyway.
        assert_eq!((r.develop_edits, r.develop_kept), (1, 0));
        assert!(
            r.develop_unsupported.is_empty(),
            "{:?}",
            r.develop_unsupported
        );
        assert_eq!(
            (r.ratings, r.flags, r.color_labels, r.captions),
            (1, 2, 1, 1)
        );
        assert_eq!((r.keyword_links, r.collection_links), (1, 2));
        assert_eq!(r.smart_collections_skipped, vec!["Five stars".to_string()]);
        assert_eq!(r.unknown_color_labels, vec!["Fuchsia".to_string()]);

        let a = cat
            .photo_id_for_path(&lib.join("2025/a.jpg"))
            .unwrap()
            .unwrap();
        let d = cat.photo(a).unwrap();
        assert_eq!((d.summary.rating, d.summary.flag), (4, Flag::Pick));
        assert_eq!(d.summary.color_label, Some(ColorLabel::Red));
        assert_eq!(d.caption.as_deref(), Some("Christmas morning"));
        assert_eq!(d.keywords, vec!["People/Charlotte".to_string()]);
        assert_eq!(d.collections, vec!["Family/Cards".to_string()]);
        let hits = cat
            .query(&safelight_core::PhotoFilter {
                text: Some("christmas".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);

        let dev = cat.develop_settings(a).unwrap();
        assert_eq!(
            (dev.exposure, dev.highlights, dev.clarity),
            (0.5, -30.0, 15.0)
        );
        assert_eq!(cat.develop_settings(b).unwrap(), mine);
        assert_eq!(r.edited, vec![a]);

        // Idempotent; a second run keeps the now-existing edit.
        let again = cat.import_lightroom(&lrcat, &Default::default()).unwrap();
        assert_eq!(cat.photo(a).unwrap().keywords.len(), 1);
        assert_eq!((again.develop_edits, again.develop_kept), (0, 1));
        let forced = cat
            .import_lightroom(
                &lrcat,
                &LightroomImportOptions {
                    overwrite_develop: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(forced.develop_edits, 1);
    }
}
