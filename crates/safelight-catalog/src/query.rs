//! Reading the library: filtered photo lists, photo details, duplicates.

use std::path::Path;

use chrono::NaiveDateTime;
use rusqlite::types::ToSql;
use rusqlite::{OptionalExtension, Row};
use safelight_core::{
    ColorLabel, FileInfo, Flag, FolderInfo, GridItem, MediaKind, PhotoDetail, PhotoFilter, PhotoId,
    PhotoMetadata, PhotoSummary, RatingFilter, SortOrder,
};

use crate::{Catalog, CatalogError, Result, fts, join_file_path};

const SUMMARY_SELECT: &str = "
    SELECT p.id, f.name, r.path, d.rel_path, p.kind, p.capture_time, p.rating, p.flag, p.color_label,
           p.camera_model, p.width, p.height, p.orientation,
           (SELECT count(*) FROM files x WHERE x.photo_id = p.id), f.missing
    FROM photos p
    JOIN files f ON f.id = (SELECT x.id FROM files x WHERE x.photo_id = p.id ORDER BY x.missing, x.id LIMIT 1)
    JOIN folders d ON d.id = f.folder_id
    JOIN roots r ON r.id = d.root_id";

fn summary_from_row(r: &Row) -> rusqlite::Result<PhotoSummary> {
    let kind: String = r.get(4)?;
    let label: Option<String> = r.get(8)?;
    let (w, h, orientation): (Option<u32>, Option<u32>, Option<u16>) =
        (r.get(10)?, r.get(11)?, r.get(12)?);
    let dims = PhotoMetadata {
        width: w,
        height: h,
        orientation,
        ..Default::default()
    }
    .display_dimensions();
    Ok(PhotoSummary {
        id: r.get(0)?,
        file_name: r.get(1)?,
        path: join_file_path(
            &r.get::<_, String>(2)?,
            &r.get::<_, String>(3)?,
            &r.get::<_, String>(1)?,
        )
        .to_string_lossy()
        .into_owned(),
        kind: kind.parse().unwrap_or(MediaKind::Raw),
        capture_time: r.get(5)?,
        rating: r.get(6)?,
        flag: Flag::from_i8(r.get(7)?),
        color_label: label.and_then(|l| l.parse::<ColorLabel>().ok()),
        camera_model: r.get(9)?,
        width: dims.map(|d| d.0),
        height: dims.map(|d| d.1),
        file_count: r.get(13)?,
        missing: r.get(14)?,
    })
}

fn order_clause(sort: SortOrder) -> &'static str {
    match sort {
        // (Each ends with the id, so pages of a query never overlap or skip.)
        SortOrder::CaptureTime => "p.capture_time IS NULL, p.capture_time, f.name, p.id",
        SortOrder::CaptureTimeDesc => "p.capture_time IS NULL, p.capture_time DESC, f.name, p.id",
        SortOrder::FileName => "f.name, p.capture_time, p.id",
        SortOrder::Rating => "p.rating DESC, p.capture_time, p.id",
        SortOrder::ImportOrder => "p.id",
    }
}

struct Where {
    clauses: Vec<String>,
    params: Vec<Box<dyn ToSql>>,
}

impl Where {
    fn push(&mut self, clause: impl Into<String>, params: Vec<Box<dyn ToSql>>) {
        self.clauses.push(clause.into());
        self.params.extend(params);
    }

    fn sql(&self) -> String {
        if self.clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", self.clauses.join(" AND "))
        }
    }
}

impl Catalog {
    fn build_where(&self, f: &PhotoFilter) -> Result<Where> {
        self.build_where_at(f, 0)
    }

    /// `depth`: how many smart collections deep (a smart collection may refer to
    /// another; a cycle stops matching rather than looping).
    fn build_where_at(&self, f: &PhotoFilter, depth: usize) -> Result<Where> {
        let mut w = Where {
            clauses: Vec::new(),
            params: Vec::new(),
        };
        if let Some(ids) = &f.ids {
            // Integers only, so inlining is safe (and avoids SQLite's parameter limit).
            let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            w.push(format!("p.id IN ({list})"), vec![]);
        }
        if let Some(t) = f.captured_from {
            w.push("p.capture_time >= ?", vec![Box::new(t)]);
        }
        if let Some(t) = f.captured_to {
            w.push("p.capture_time <= ?", vec![Box::new(t)]);
        }
        match f.rating {
            Some(RatingFilter::AtLeast(n)) => w.push("p.rating >= ?", vec![Box::new(n)]),
            Some(RatingFilter::Exactly(n)) => w.push("p.rating = ?", vec![Box::new(n)]),
            Some(RatingFilter::AtMost(n)) => w.push("p.rating <= ?", vec![Box::new(n)]),
            None => {}
        }
        if let Some(flag) = f.flag {
            w.push("p.flag = ?", vec![Box::new(flag.as_i8())]);
        }
        if let Some(label) = f.color_label {
            w.push("p.color_label = ?", vec![Box::new(label.as_str())]);
        }
        if let Some(camera) = f.camera.as_deref().filter(|s| !s.is_empty()) {
            w.push(
                "(instr(lower(ifnull(p.camera_make, '') || ' ' || ifnull(p.camera_model, '')), lower(?)) > 0)",
                vec![Box::new(camera.to_owned())],
            );
        }
        if let Some(lens) = f.lens.as_deref().filter(|s| !s.is_empty()) {
            w.push(
                "instr(lower(ifnull(p.lens, '')), lower(?)) > 0",
                vec![Box::new(lens.to_owned())],
            );
        }
        if let Some(kind) = f.kind {
            w.push("p.kind = ?", vec![Box::new(kind.as_str())]);
        }
        if let Some(folder) = f.folder.as_deref() {
            let folder = Path::new(folder);
            match self.root_for_path(folder)? {
                Some(root) => {
                    let canonical = folder
                        .canonicalize()
                        .unwrap_or_else(|_| folder.to_path_buf());
                    let rel = canonical
                        .strip_prefix(&root.path)
                        .unwrap_or(Path::new(""))
                        .to_string_lossy()
                        .into_owned();
                    // substr() rather than LIKE: folder names often contain `_`, a LIKE wildcard.
                    let clause = if rel.is_empty() {
                        "EXISTS (SELECT 1 FROM files x JOIN folders xd ON xd.id = x.folder_id
                                 WHERE x.photo_id = p.id AND xd.root_id = ?)"
                    } else {
                        "EXISTS (SELECT 1 FROM files x JOIN folders xd ON xd.id = x.folder_id
                                 WHERE x.photo_id = p.id AND xd.root_id = ?
                                   AND (xd.rel_path = ? OR substr(xd.rel_path, 1, length(?) + 1) = ? || '/'))"
                    };
                    let mut params: Vec<Box<dyn ToSql>> = vec![Box::new(root.id)];
                    if !rel.is_empty() {
                        params.extend((0..3).map(|_| Box::new(rel.clone()) as Box<dyn ToSql>));
                    }
                    w.push(clause, params);
                }
                None => w.push("0", vec![]),
            }
        }
        if let Some(kw) = f.keyword.as_deref().filter(|s| !s.is_empty()) {
            // Matches the keyword (by name or full path) or any keyword beneath it.
            let ids = self.keyword_ids_matching(kw)?;
            if ids.is_empty() {
                w.push("0", vec![]);
            } else {
                let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
                w.push(
                    format!(
                        "EXISTS (SELECT 1 FROM photo_keywords pk WHERE pk.photo_id = p.id AND pk.keyword_id IN (
                            WITH RECURSIVE k(id) AS (SELECT id FROM keywords WHERE id IN ({list})
                                UNION SELECT c.id FROM keywords c JOIN k ON c.parent_id = k.id)
                            SELECT id FROM k))"
                    ),
                    vec![],
                );
            }
        }
        if let Some(c) = f.collection
            && let Some(smart) = self.smart_filter(c)?
        {
            // A smart collection: its saved search, ANDed in.
            if depth < 4 {
                let inner = self.build_where_at(&smart, depth + 1)?;
                for clause in inner.clauses {
                    w.clauses.push(clause);
                }
                w.params.extend(inner.params);
            } else {
                w.push("0", vec![]);
            }
        } else if let Some(c) = f.collection {
            w.push(
                "EXISTS (SELECT 1 FROM collection_photos cp WHERE cp.photo_id = p.id AND cp.collection_id IN (
                    WITH RECURSIVE c(id) AS (SELECT ? UNION SELECT x.id FROM collections x JOIN c ON x.parent_id = c.id)
                    SELECT id FROM c))",
                vec![Box::new(c)],
            );
        }
        if let Some(expr) = f.text.as_deref().and_then(fts::match_expression) {
            w.push(
                "p.id IN (SELECT rowid FROM photos_fts WHERE photos_fts MATCH ?)",
                vec![Box::new(expr)],
            );
        }
        if !f.include_missing {
            w.push("NOT f.missing", vec![]);
        }
        Ok(w)
    }

    /// Photos matching `filter`.
    pub fn query(&self, filter: &PhotoFilter) -> Result<Vec<PhotoSummary>> {
        let w = self.build_where(filter)?;
        let order = order_clause(filter.sort);
        let sql = format!(
            "{SUMMARY_SELECT}{} ORDER BY {order} LIMIT {} OFFSET {}",
            w.sql(),
            filter.limit.map(i64::from).unwrap_or(-1),
            filter.offset.unwrap_or(0)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params: Vec<&dyn ToSql> = w.params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params.as_slice(), summary_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Lean version of [`Catalog::query`] for grids: no paths, no per-row subqueries
    /// beyond the primary-file join.
    pub fn grid(&self, filter: &PhotoFilter) -> Result<Vec<GridItem>> {
        let w = self.build_where(filter)?;
        let sql = format!(
            "SELECT p.id, p.width, p.height, p.orientation, p.rating, p.flag, p.color_label,
                    p.capture_time, p.preview_rev,
                    EXISTS (SELECT 1 FROM develop dv WHERE dv.photo_id = p.id), p.duration
             FROM photos p
             JOIN files f ON f.id = (SELECT x.id FROM files x WHERE x.photo_id = p.id ORDER BY x.missing, x.id LIMIT 1)
             {} ORDER BY {} LIMIT {} OFFSET {}",
            w.sql(),
            order_clause(filter.sort),
            filter.limit.map(i64::from).unwrap_or(-1),
            filter.offset.unwrap_or(0)
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let params: Vec<&dyn ToSql> = w.params.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params.as_slice(), |r| {
            let dims = PhotoMetadata {
                width: r.get(1)?,
                height: r.get(2)?,
                orientation: r.get(3)?,
                ..Default::default()
            }
            .display_dimensions()
            .unwrap_or((0, 0));
            let label: Option<String> = r.get(6)?;
            Ok(GridItem {
                id: r.get(0)?,
                width: dims.0,
                height: dims.1,
                rating: r.get(4)?,
                flag: Flag::from_i8(r.get(5)?),
                color_label: label.and_then(|l| l.parse().ok()),
                capture_time: r.get(7)?,
                preview_rev: r.get(8)?,
                edited: r.get(9)?,
                duration: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every folder that holds (or held) photos, with direct photo counts.
    pub fn folders(&self) -> Result<Vec<FolderInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.id, d.root_id, r.path, d.rel_path,
                    (SELECT count(DISTINCT f.photo_id) FROM files f WHERE f.folder_id = d.id AND NOT f.missing)
             FROM folders d JOIN roots r ON r.id = d.root_id
             ORDER BY r.path, d.rel_path",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(FolderInfo {
                id: r.get(0)?,
                root_id: r.get(1)?,
                root_path: r.get(2)?,
                rel_path: r.get(3)?,
                photo_count: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn count(&self, filter: &PhotoFilter) -> Result<u64> {
        let w = self.build_where(filter)?;
        let sql = format!(
            "SELECT count(*) FROM photos p
             JOIN files f ON f.id = (SELECT x.id FROM files x WHERE x.photo_id = p.id ORDER BY x.missing, x.id LIMIT 1){}",
            w.sql()
        );
        let params: Vec<&dyn ToSql> = w.params.iter().map(|p| p.as_ref()).collect();
        Ok(self.conn.query_row(&sql, params.as_slice(), |r| r.get(0))?)
    }

    pub fn photo(&self, id: PhotoId) -> Result<PhotoDetail> {
        let summary = self
            .conn
            .query_row(
                &format!("{SUMMARY_SELECT} WHERE p.id = ?1"),
                [id],
                summary_from_row,
            )
            .optional()?
            .ok_or_else(|| CatalogError::NotFound(format!("photo {id}")))?;

        let (metadata, title, caption, imported_at) = self.conn.query_row(
            "SELECT width, height, orientation, capture_time, capture_offset, camera_make, camera_model,
                    camera_serial, lens, focal_length, aperture, exposure_time, iso, exposure_bias, gps_lat,
                    gps_lon, artist, copyright, rating, title, caption, imported_at, duration
             FROM photos WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    PhotoMetadata {
                        width: r.get(0)?,
                        height: r.get(1)?,
                        orientation: r.get(2)?,
                        capture_time: r.get::<_, Option<NaiveDateTime>>(3)?,
                        capture_offset: r.get(4)?,
                        camera_make: r.get(5)?,
                        camera_model: r.get(6)?,
                        camera_serial: r.get(7)?,
                        lens: r.get(8)?,
                        focal_length_mm: r.get(9)?,
                        aperture: r.get(10)?,
                        exposure_time: r.get(11)?,
                        iso: r.get(12)?,
                        exposure_bias: r.get(13)?,
                        gps_lat: r.get(14)?,
                        gps_lon: r.get(15)?,
                        artist: r.get(16)?,
                        copyright: r.get(17)?,
                        rating: r.get(18)?,
                        duration: r.get(22)?,
                    },
                    r.get(19)?,
                    r.get(20)?,
                    r.get(21)?,
                ))
            },
        )?;

        let files = self
            .conn
            .prepare(
                "SELECT r.path, d.rel_path, f.name, f.size, f.missing FROM files f
                 JOIN folders d ON d.id = f.folder_id JOIN roots r ON r.id = d.root_id
                 WHERE f.photo_id = ?1 ORDER BY f.missing, f.id",
            )?
            .query_map([id], |r| {
                Ok(FileInfo {
                    path: join_file_path(
                        &r.get::<_, String>(0)?,
                        &r.get::<_, String>(1)?,
                        &r.get::<_, String>(2)?,
                    )
                    .to_string_lossy()
                    .into_owned(),
                    size: r.get(3)?,
                    missing: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;

        let keyword_ids: Vec<i64> = self
            .conn
            .prepare("SELECT keyword_id FROM photo_keywords WHERE photo_id = ?1")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut keywords = keyword_ids
            .into_iter()
            .map(|k| self.keyword_path(k))
            .collect::<Result<Vec<_>>>()?;
        keywords.sort();

        let collection_ids: Vec<i64> = self
            .conn
            .prepare("SELECT collection_id FROM collection_photos WHERE photo_id = ?1")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut collections = collection_ids
            .into_iter()
            .map(|c| self.collection_path(c))
            .collect::<Result<Vec<_>>>()?;
        collections.sort();

        Ok(PhotoDetail {
            summary,
            metadata,
            title,
            caption,
            files,
            keywords,
            collections,
            imported_at,
        })
    }

    /// Photo id for an absolute file path, if cataloged.
    pub fn photo_id_for_path(&self, path: &Path) -> Result<Option<PhotoId>> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        crate::scan::photo_for_path(&self.conn, &path)
    }

    /// Photos that exist as more than one file, with every path.
    pub fn duplicates(&self) -> Result<Vec<(PhotoId, Vec<FileInfo>)>> {
        let ids: Vec<i64> = self
            .conn
            .prepare("SELECT photo_id FROM files GROUP BY photo_id HAVING count(*) > 1 ORDER BY photo_id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        ids.into_iter()
            .map(|id| Ok((id, self.photo(id)?.files)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use safelight_core::PhotoFilter;

    use crate::test_util::write_jpeg;
    use crate::{Catalog, ScanOptions};

    #[test]
    fn filters_and_search() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        write_jpeg(&lib.join("2025-12-25/IMG_0001.jpg"), 1);
        write_jpeg(&lib.join("2025-12-25/IMG_0002.jpg"), 2);
        write_jpeg(&lib.join("2026-01-01/IMG_0003.jpg"), 3);
        fs::create_dir_all(lib.join("empty")).unwrap();
        let mut cat = Catalog::open(tmp.path().join("cat.sqlite")).unwrap();
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();

        let all = cat.query(&PhotoFilter::default()).unwrap();
        assert_eq!(all.len(), 3);
        let ids: Vec<i64> = all.iter().map(|p| p.id).collect();

        cat.set_rating(&ids[..2], 3).unwrap();
        cat.set_flag(&ids[..1], safelight_core::Flag::Pick).unwrap();
        let kw = cat.ensure_keyword("Holidays/Christmas").unwrap();
        cat.tag(&ids[..2], kw).unwrap();

        let q = |f: PhotoFilter| cat.query(&f).unwrap().len();
        assert_eq!(
            q(PhotoFilter {
                rating: Some(">=3".parse().unwrap()),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            q(PhotoFilter {
                flag: Some(safelight_core::Flag::Pick),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            q(PhotoFilter {
                keyword: Some("holidays".into()),
                ..Default::default()
            }),
            2,
            "parent keyword"
        );
        assert_eq!(
            q(PhotoFilter {
                keyword: Some("Christmas".into()),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            q(PhotoFilter {
                keyword: Some("nope".into()),
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            q(PhotoFilter {
                text: Some("christmas".into()),
                ..Default::default()
            }),
            2
        );
        assert_eq!(
            q(PhotoFilter {
                text: Some("IMG_0003".into()),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            q(PhotoFilter {
                text: Some("2025-12".into()),
                ..Default::default()
            }),
            2,
            "folder name"
        );
        let folder = lib.join("2026-01-01").to_string_lossy().into_owned();
        assert_eq!(
            q(PhotoFilter {
                folder: Some(folder),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            q(PhotoFilter {
                folder: Some(lib.to_string_lossy().into()),
                ..Default::default()
            }),
            3
        );
        assert_eq!(
            cat.count(&PhotoFilter {
                rating: Some("3".parse().unwrap()),
                ..Default::default()
            })
            .unwrap(),
            2
        );

        let detail = cat.photo(ids[0]).unwrap();
        assert_eq!(detail.keywords, vec!["Holidays/Christmas".to_string()]);
        assert_eq!(detail.summary.rating, 3);
        assert_eq!(
            (detail.summary.width, detail.summary.height),
            (Some(96), Some(64))
        );
    }
}

#[cfg(test)]
mod paging_tests {
    use crate::test_util::write_jpeg;
    use crate::{Catalog, ScanOptions};
    use safelight_core::{PhotoFilter, SortOrder};

    /// Pages of a query, put together, are the whole query: no overlap, no gaps, even
    /// with ties in the sort (all these photos lack a capture time).
    #[test]
    fn pages_cover_the_query_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        for i in 0..7u8 {
            write_jpeg(&lib.join(format!("same-{i}.jpg")), i + 1);
        }
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        for sort in [
            SortOrder::CaptureTime,
            SortOrder::CaptureTimeDesc,
            SortOrder::FileName,
            SortOrder::Rating,
            SortOrder::ImportOrder,
        ] {
            let all: Vec<_> = cat
                .grid(&PhotoFilter {
                    sort,
                    ..Default::default()
                })
                .unwrap()
                .into_iter()
                .map(|i| i.id)
                .collect();
            let mut paged = Vec::new();
            for offset in (0..7).step_by(3) {
                paged.extend(
                    cat.grid(&PhotoFilter {
                        sort,
                        limit: Some(3),
                        offset: Some(offset),
                        ..Default::default()
                    })
                    .unwrap()
                    .into_iter()
                    .map(|i| i.id),
                );
            }
            assert_eq!(paged, all, "{sort:?}");
        }
    }
}
