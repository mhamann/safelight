//! Changing the library: ratings, flags, labels, captions, keywords, collections.
//! All bulk operations run in one transaction.

use rusqlite::{OptionalExtension, params};
use safelight_core::{
    CollectionId, CollectionInfo, CollectionKind, ColorLabel, Flag, KeywordId, KeywordInfo, PhotoId,
};

use crate::{Catalog, CatalogError, Result, fts, now, photo_exists};

/// Split a keyword/collection path. Accepts `/`, `>` or `|` as separators.
fn split_path(path: &str) -> Vec<&str> {
    path.split(['/', '>', '|'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

impl Catalog {
    fn update_photos(
        &mut self,
        ids: &[PhotoId],
        sql: &str,
        value: &dyn rusqlite::ToSql,
    ) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        {
            let mut stmt = tx.prepare(sql)?;
            let ts = now();
            for id in ids {
                changed += stmt.execute(params![value, ts, id])? as u64;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn set_rating(&mut self, ids: &[PhotoId], rating: u8) -> Result<u64> {
        if rating > 5 {
            return Err(CatalogError::Invalid(format!(
                "rating must be 0-5, got {rating}"
            )));
        }
        self.update_photos(
            ids,
            "UPDATE photos SET rating = ?1, updated_at = ?2 WHERE id = ?3",
            &rating,
        )
    }

    pub fn set_flag(&mut self, ids: &[PhotoId], flag: Flag) -> Result<u64> {
        self.update_photos(
            ids,
            "UPDATE photos SET flag = ?1, updated_at = ?2 WHERE id = ?3",
            &flag.as_i8(),
        )
    }

    pub fn set_color_label(&mut self, ids: &[PhotoId], label: Option<ColorLabel>) -> Result<u64> {
        self.update_photos(
            ids,
            "UPDATE photos SET color_label = ?1, updated_at = ?2 WHERE id = ?3",
            &label.map(ColorLabel::as_str),
        )
    }

    pub fn set_caption(&mut self, ids: &[PhotoId], caption: Option<&str>) -> Result<u64> {
        let n = self.update_photos(
            ids,
            "UPDATE photos SET caption = ?1, updated_at = ?2 WHERE id = ?3",
            &caption,
        )?;
        self.refresh_fts(ids)?;
        Ok(n)
    }

    pub fn set_title(&mut self, ids: &[PhotoId], title: Option<&str>) -> Result<u64> {
        let n = self.update_photos(
            ids,
            "UPDATE photos SET title = ?1, updated_at = ?2 WHERE id = ?3",
            &title,
        )?;
        self.refresh_fts(ids)?;
        Ok(n)
    }

    fn refresh_fts(&mut self, ids: &[PhotoId]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for id in ids {
            fts::refresh(&tx, *id)?;
        }
        tx.commit()?;
        Ok(())
    }

    // --- keywords -------------------------------------------------------------------

    /// Find or create a keyword by path (`People/Charlotte`), returning the leaf's id.
    pub fn ensure_keyword(&mut self, path: &str) -> Result<KeywordId> {
        let parts = split_path(path);
        if parts.is_empty() {
            return Err(CatalogError::Invalid(format!("empty keyword: {path:?}")));
        }
        let tx = self.conn.transaction()?;
        let mut parent: Option<i64> = None;
        for name in parts {
            tx.execute(
                "INSERT OR IGNORE INTO keywords (parent_id, name) VALUES (?1, ?2)",
                params![parent, name],
            )?;
            parent = Some(tx.query_row(
                "SELECT id FROM keywords WHERE ifnull(parent_id, 0) = ifnull(?1, 0) AND name = ?2",
                params![parent, name],
                |r| r.get(0),
            )?);
        }
        tx.commit()?;
        Ok(parent.expect("non-empty path"))
    }

    /// Keyword ids whose name or full path matches `query` (case-insensitive).
    pub fn keyword_ids_matching(&self, query: &str) -> Result<Vec<KeywordId>> {
        let parts = split_path(query);
        let Some(leaf) = parts.last() else {
            return Ok(Vec::new());
        };
        let wanted = parts.join("/").to_lowercase();
        let candidates: Vec<i64> = self
            .conn
            .prepare("SELECT id FROM keywords WHERE name = ?1")?
            .query_map([leaf], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::new();
        for id in candidates {
            let path = self.keyword_path(id)?.to_lowercase();
            if parts.len() == 1 || path == wanted || path.ends_with(&format!("/{wanted}")) {
                out.push(id);
            }
        }
        Ok(out)
    }

    pub fn keyword_path(&self, id: KeywordId) -> Result<String> {
        let names: Vec<String> = self
            .conn
            .prepare_cached(
                "WITH RECURSIVE k(id, name, parent_id, depth) AS (
                     SELECT id, name, parent_id, 0 FROM keywords WHERE id = ?1
                     UNION ALL SELECT p.id, p.name, p.parent_id, k.depth + 1 FROM keywords p JOIN k ON p.id = k.parent_id)
                 SELECT name FROM k ORDER BY depth DESC",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if names.is_empty() {
            return Err(CatalogError::NotFound(format!("keyword {id}")));
        }
        Ok(names.join("/"))
    }

    pub fn keywords(&self) -> Result<Vec<KeywordInfo>> {
        let rows: Vec<(i64, Option<i64>, String, u64)> = self
            .conn
            .prepare(
                "SELECT k.id, k.parent_id, k.name, (SELECT count(*) FROM photo_keywords pk WHERE pk.keyword_id = k.id)
                 FROM keywords k",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = rows
            .into_iter()
            .map(|(id, parent_id, name, photo_count)| {
                Ok(KeywordInfo {
                    id,
                    parent_id,
                    name,
                    path: self.keyword_path(id)?,
                    photo_count,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        out.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));
        Ok(out)
    }

    pub fn tag(&mut self, ids: &[PhotoId], keyword: KeywordId) -> Result<u64> {
        self.change_tags(ids, keyword, true)
    }

    pub fn untag(&mut self, ids: &[PhotoId], keyword: KeywordId) -> Result<u64> {
        self.change_tags(ids, keyword, false)
    }

    fn change_tags(&mut self, ids: &[PhotoId], keyword: KeywordId, add: bool) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        for id in ids {
            changed += if add {
                tx.execute(
                    "INSERT OR IGNORE INTO photo_keywords (photo_id, keyword_id) VALUES (?1, ?2)",
                    [id, &keyword],
                )?
            } else {
                tx.execute(
                    "DELETE FROM photo_keywords WHERE photo_id = ?1 AND keyword_id = ?2",
                    [id, &keyword],
                )?
            } as u64;
            fts::refresh(&tx, *id)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    // --- collections ----------------------------------------------------------------

    /// Find or create a collection by path. Intermediate path components become groups.
    pub fn ensure_collection(&mut self, path: &str, kind: CollectionKind) -> Result<CollectionId> {
        let parts = split_path(path);
        let Some((leaf, parents)) = parts.split_last() else {
            return Err(CatalogError::Invalid(format!(
                "empty collection name: {path:?}"
            )));
        };
        let tx = self.conn.transaction()?;
        let mut parent: Option<i64> = None;
        for (name, kind) in parents
            .iter()
            .map(|p| (*p, CollectionKind::Group))
            .chain([(*leaf, kind)])
        {
            let existing: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, kind FROM collections WHERE ifnull(parent_id, 0) = ifnull(?1, 0) AND name = ?2",
                    params![parent, name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            parent = Some(match existing {
                Some((id, existing_kind)) => {
                    if existing_kind != kind.as_str() {
                        return Err(CatalogError::Invalid(format!(
                            "{name:?} already exists as a {existing_kind} collection, not {}",
                            kind.as_str()
                        )));
                    }
                    id
                }
                None => {
                    tx.execute(
                        "INSERT INTO collections (parent_id, name, kind, created_at) VALUES (?1, ?2, ?3, ?4)",
                        params![parent, name, kind.as_str(), now()],
                    )?;
                    tx.last_insert_rowid()
                }
            });
        }
        tx.commit()?;
        Ok(parent.expect("non-empty path"))
    }

    /// Look up a collection by full path (case-insensitive) or, if unambiguous, by name.
    pub fn find_collection(&self, path: &str) -> Result<Option<CollectionId>> {
        let wanted = split_path(path).join("/").to_lowercase();
        let all = self.collections()?;
        if let Some(c) = all.iter().find(|c| c.path.to_lowercase() == wanted) {
            return Ok(Some(c.id));
        }
        let by_name: Vec<_> = all
            .iter()
            .filter(|c| c.name.to_lowercase() == wanted)
            .collect();
        match by_name.as_slice() {
            [one] => Ok(Some(one.id)),
            [] => Ok(None),
            many => Err(CatalogError::Invalid(format!(
                "{path:?} is ambiguous: {}",
                many.iter()
                    .map(|c| c.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    pub fn collection_path(&self, id: CollectionId) -> Result<String> {
        let names: Vec<String> = self
            .conn
            .prepare_cached(
                "WITH RECURSIVE c(id, name, parent_id, depth) AS (
                     SELECT id, name, parent_id, 0 FROM collections WHERE id = ?1
                     UNION ALL SELECT p.id, p.name, p.parent_id, c.depth + 1 FROM collections p JOIN c ON p.id = c.parent_id)
                 SELECT name FROM c ORDER BY depth DESC",
            )?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if names.is_empty() {
            return Err(CatalogError::NotFound(format!("collection {id}")));
        }
        Ok(names.join("/"))
    }

    /// Save a search as a smart collection (created, or its search replaced): it
    /// always holds the photos matching `filter` (paging and sorting aside).
    pub fn save_smart_collection(
        &mut self,
        path: &str,
        filter: &safelight_core::PhotoFilter,
    ) -> Result<CollectionId> {
        let id = self.ensure_collection(path, CollectionKind::Smart)?;
        let mut f = filter.clone();
        f.limit = None;
        f.offset = None;
        if f.collection == Some(id) {
            f.collection = None;
        }
        let json = serde_json::to_string(&f).map_err(|e| CatalogError::Invalid(e.to_string()))?;
        self.conn.execute(
            "UPDATE collections SET query = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        Ok(id)
    }

    /// A smart collection's search (`None` for other collections).
    pub fn smart_filter(&self, id: CollectionId) -> Result<Option<safelight_core::PhotoFilter>> {
        let query: Option<String> = self
            .conn
            .query_row(
                "SELECT query FROM collections WHERE id = ?1 AND kind = 'smart'",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(query.and_then(|q| serde_json::from_str(&q).ok()))
    }

    pub fn collections(&self) -> Result<Vec<CollectionInfo>> {
        let rows: Vec<(i64, Option<i64>, String, String, u64)> = self
            .conn
            .prepare(
                "SELECT c.id, c.parent_id, c.name, c.kind,
                        (SELECT count(*) FROM collection_photos cp WHERE cp.collection_id = c.id)
                 FROM collections c",
            )?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = rows
            .into_iter()
            .map(|(id, parent_id, name, kind, photo_count)| {
                Ok(CollectionInfo {
                    id,
                    parent_id,
                    path: self.collection_path(id)?,
                    name,
                    kind: kind.parse().unwrap_or(CollectionKind::Manual),
                    // A smart collection holds what its search finds.
                    photo_count: match self.smart_filter(id)? {
                        Some(_) => self.count(&safelight_core::PhotoFilter {
                            collection: Some(id),
                            ..Default::default()
                        })?,
                        None => photo_count,
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        out.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));
        Ok(out)
    }

    pub fn add_to_collection(&mut self, collection: CollectionId, ids: &[PhotoId]) -> Result<u64> {
        let kind: String = self
            .conn
            .query_row(
                "SELECT kind FROM collections WHERE id = ?1",
                [collection],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| CatalogError::NotFound(format!("collection {collection}")))?;
        if kind != "manual" {
            return Err(CatalogError::Invalid(format!(
                "can't add photos to a {kind} collection"
            )));
        }
        let tx = self.conn.transaction()?;
        let mut next: i64 = tx.query_row(
            "SELECT ifnull(max(position), 0) + 1 FROM collection_photos WHERE collection_id = ?1",
            [collection],
            |r| r.get(0),
        )?;
        let mut added = 0;
        for id in ids {
            if !photo_exists(&tx, *id)? {
                return Err(CatalogError::NotFound(format!("photo {id}")));
            }
            let n = tx.execute(
                "INSERT OR IGNORE INTO collection_photos (collection_id, photo_id, position) VALUES (?1, ?2, ?3)",
                params![collection, id, next],
            )?;
            if n > 0 {
                next += 1;
                added += 1;
                fts::refresh(&tx, *id)?;
            }
        }
        tx.commit()?;
        Ok(added)
    }

    pub fn remove_from_collection(
        &mut self,
        collection: CollectionId,
        ids: &[PhotoId],
    ) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let mut removed = 0;
        for id in ids {
            removed += tx.execute(
                "DELETE FROM collection_photos WHERE collection_id = ?1 AND photo_id = ?2",
                [collection, *id],
            )? as u64;
            fts::refresh(&tx, *id)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Delete a collection (and, for groups, everything inside). Photos are untouched.
    pub fn delete_collection(&mut self, collection: CollectionId) -> Result<()> {
        let n = self
            .conn
            .execute("DELETE FROM collections WHERE id = ?1", [collection])?;
        if n == 0 {
            return Err(CatalogError::NotFound(format!("collection {collection}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use safelight_core::CollectionKind;

    use crate::Catalog;
    use crate::test_util::write_jpeg;

    #[test]
    fn keyword_and_collection_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        let a = cat.ensure_keyword("People > Charlotte").unwrap();
        let b = cat.ensure_keyword("people/charlotte").unwrap();
        assert_eq!(a, b, "keyword names are case-insensitive");
        assert_eq!(cat.keyword_path(a).unwrap(), "People/Charlotte");
        assert_eq!(cat.keyword_ids_matching("charlotte").unwrap(), vec![a]);
        assert_eq!(
            cat.keyword_ids_matching("People/Charlotte").unwrap(),
            vec![a]
        );
        assert!(
            cat.keyword_ids_matching("Places/Charlotte")
                .unwrap()
                .is_empty()
        );

        let c = cat
            .ensure_collection("Family/2025/Christmas", CollectionKind::Manual)
            .unwrap();
        assert_eq!(cat.collection_path(c).unwrap(), "Family/2025/Christmas");
        assert_eq!(cat.find_collection("christmas").unwrap(), Some(c));
        assert!(
            cat.ensure_collection("Family/2025", CollectionKind::Manual)
                .is_err(),
            "group/manual clash"
        );
        let groups = cat
            .collections()
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == CollectionKind::Group)
            .count();
        assert_eq!(groups, 2);
    }

    #[test]
    fn collection_membership() {
        let tmp = tempfile::tempdir().unwrap();
        write_jpeg(&tmp.path().join("lib/a.jpg"), 1);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&tmp.path().join("lib"), &Default::default(), &mut |_| {})
            .unwrap();
        let id = cat.query(&Default::default()).unwrap()[0].id;
        let c = cat
            .ensure_collection("Cards/Christmas 2025", CollectionKind::Manual)
            .unwrap();
        assert_eq!(cat.add_to_collection(c, &[id, id]).unwrap(), 1);
        let group = cat.find_collection("Cards").unwrap().unwrap();
        assert!(cat.add_to_collection(group, &[id]).is_err());
        let in_group = cat
            .query(&safelight_core::PhotoFilter {
                collection: Some(group),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(in_group.len(), 1, "group filter includes child collections");
        assert_eq!(
            cat.photo(id).unwrap().collections,
            vec!["Cards/Christmas 2025".to_string()]
        );
        cat.delete_collection(group).unwrap();
        assert!(cat.collections().unwrap().is_empty());
        assert_eq!(cat.stats().unwrap().photos, 1);
    }
}

#[cfg(test)]
mod smart_tests {
    use crate::test_util::write_jpeg;
    use crate::{Catalog, ScanOptions};
    use safelight_core::{CollectionKind, PhotoFilter, RatingFilter};

    #[test]
    fn smart_collections_follow_their_search() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        for i in 1..=3u8 {
            write_jpeg(&lib.join(format!("{i}.jpg")), i);
        }
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        let ids: Vec<_> = cat
            .query(&PhotoFilter::default())
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        cat.set_rating(&ids[..1], 5).unwrap();
        let best = cat
            .save_smart_collection(
                "Smart/Best",
                &PhotoFilter {
                    rating: Some(RatingFilter::AtLeast(4)),
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        let in_best = |cat: &Catalog| {
            cat.count(&PhotoFilter {
                collection: Some(best),
                ..Default::default()
            })
            .unwrap()
        };
        assert_eq!(in_best(&cat), 1);
        // It follows the library: rate another and it's in.
        cat.set_rating(&ids[1..2], 4).unwrap();
        assert_eq!(in_best(&cat), 2);
        let info = cat.collections().unwrap();
        let b = info.iter().find(|c| c.id == best).unwrap();
        assert_eq!(
            (b.kind, b.photo_count, b.path.as_str()),
            (CollectionKind::Smart, 2, "Smart/Best")
        );
        // Combined with other filters; photos can't be added to it by hand.
        assert_eq!(
            cat.count(&PhotoFilter {
                collection: Some(best),
                rating: Some(RatingFilter::Exactly(5)),
                ..Default::default()
            })
            .unwrap(),
            1
        );
        assert!(cat.add_to_collection(best, &ids[2..]).is_err());
        // A smart collection of a smart collection works; a cycle matches nothing.
        let inner = cat
            .save_smart_collection(
                "Smart/Five",
                &PhotoFilter {
                    collection: Some(best),
                    rating: Some(RatingFilter::Exactly(5)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            cat.count(&PhotoFilter {
                collection: Some(inner),
                ..Default::default()
            })
            .unwrap(),
            1
        );
        cat.save_smart_collection(
            "Smart/Best",
            &PhotoFilter {
                collection: Some(inner),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(in_best(&cat), 0);
    }
}
