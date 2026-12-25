//! XMP sidecars (`IMG_0001.xmp` beside `IMG_0001.CR2`), as Lightroom, Bridge,
//! Capture One and darktable write them.
//!
//! - **Reading:** when a photo is first cataloged, its sidecar's rating, color label,
//!   keywords (hierarchical ones as paths), title, caption and Camera Raw settings
//!   are taken in.
//! - **Writing** ([`Catalog::write_sidecar`]): rating, label, keywords, title and
//!   caption go into the sidecar; anything else already in it (Lightroom's develop
//!   settings...) is kept. Safelight's own edits aren't written (they aren't Camera
//!   Raw's).

use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
pub use safelight_core::Organizing;
use safelight_core::{ColorLabel, PhotoId};

use crate::lightroom_develop::unescape;
use crate::{Catalog, CatalogError, Result, fts, now};

/// What a sidecar says about a photo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sidecar {
    pub rating: Option<u8>,
    pub label: Option<ColorLabel>,
    /// Keyword paths (`People/Ana`).
    pub keywords: Vec<String>,
    pub title: Option<String>,
    pub caption: Option<String>,
    /// Camera Raw / Lightroom develop settings, mapped (when any are set).
    pub develop: Option<safelight_pipeline::DevelopSettings>,
}

/// The sidecar beside `file`, if there is one: `name.xmp` (any case), or darktable's
/// `name.ext.xmp`.
pub fn sidecar_path(file: &Path) -> Option<PathBuf> {
    let stem = file.file_stem()?;
    let dir = file.parent()?;
    let mut candidates = vec![
        dir.join(Path::new(stem).with_extension("xmp")),
        dir.join(Path::new(stem).with_extension("XMP")),
    ];
    if let Some(name) = file.file_name() {
        let mut darktable = name.to_owned();
        darktable.push(".xmp");
        candidates.push(dir.join(darktable));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// `ns:Key="value"` in the first description's attributes.
fn attr(xml: &str, key: &str) -> Option<String> {
    let head = description_head(xml)?;
    let needle = format!(" {key}=\"");
    let start = head.find(&needle)? + needle.len();
    let end = head[start..].find('"')? + start;
    Some(unescape(&head[start..end]))
}

/// `<ns:Key>value</ns:Key>` (a simple element).
fn simple(xml: &str, key: &str) -> Option<String> {
    let open = format!("<{key}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{key}>"))? + start;
    let v = xml[start..end].trim();
    (!v.is_empty() && !v.contains('<')).then(|| unescape(v))
}

/// The `<rdf:li>` items of a bag or sequence element.
fn items(xml: &str, key: &str) -> Vec<String> {
    let Some(start) = xml.find(&format!("<{key}>")) else {
        return Vec::new();
    };
    let body = &xml[start..];
    let end = body.find(&format!("</{key}>")).unwrap_or(body.len());
    body[..end]
        .split("<rdf:li")
        .skip(1)
        .filter_map(|li| {
            let li = &li[li.find('>')? + 1..];
            let text = li[..li.find("</rdf:li>")?].trim();
            (!text.is_empty()).then(|| unescape(text))
        })
        .collect()
}

/// The default-language text of `<key><rdf:Alt><rdf:li>…`.
fn alt_text(xml: &str, key: &str) -> Option<String> {
    items(xml, key).into_iter().next()
}

/// The first `<rdf:Description ...>` start tag (its attributes).
fn description_head(xml: &str) -> Option<&str> {
    let start = xml.find("<rdf:Description")?;
    let end = xml[start..].find('>')? + start;
    Some(&xml[start..end])
}

pub fn parse(xml: &str) -> Sidecar {
    let rating = attr(xml, "xmp:Rating")
        .or_else(|| simple(xml, "xmp:Rating"))
        .and_then(|r| r.trim().parse::<i32>().ok())
        .map(|r| r.clamp(0, 5) as u8);
    let label = attr(xml, "xmp:Label")
        .or_else(|| simple(xml, "xmp:Label"))
        .and_then(|l| l.parse().ok());
    // Hierarchical keywords as paths; flat ones not already covered as themselves.
    let mut keywords: Vec<String> = items(xml, "lr:hierarchicalSubject")
        .into_iter()
        .map(|k| k.split('|').map(str::trim).collect::<Vec<_>>().join("/"))
        .collect();
    for k in items(xml, "dc:subject") {
        let covered = keywords.iter().any(|h| {
            h.rsplit('/')
                .next()
                .is_some_and(|leaf| leaf.eq_ignore_ascii_case(&k))
        });
        if !covered {
            keywords.push(k);
        }
    }
    let has_develop = attr(xml, "crs:ProcessVersion").is_some()
        || attr(xml, "crs:HasSettings").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let develop = has_develop
        .then(|| crate::lightroom_develop::parse_xmp_preset(xml))
        .flatten()
        .map(|p| p.mapped.settings)
        .filter(|s| !s.is_default());
    Sidecar {
        rating,
        label,
        keywords,
        title: alt_text(xml, "dc:title"),
        caption: alt_text(xml, "dc:description"),
        develop,
    }
}

/// Find or create a keyword path inside a transaction.
fn ensure_keyword_in(tx: &Connection, path: &str) -> Result<Option<i64>> {
    let mut parent: Option<i64> = None;
    for name in path.split('/').map(str::trim).filter(|p| !p.is_empty()) {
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
    Ok(parent)
}

/// Take a new photo's sidecar in (rating only where the file had none).
pub(crate) fn apply_sidecar(tx: &Connection, photo_id: PhotoId, s: &Sidecar) -> Result<()> {
    if let Some(r) = s.rating {
        tx.execute(
            "UPDATE photos SET rating = ?2 WHERE id = ?1 AND rating = 0",
            params![photo_id, r],
        )?;
    }
    if let Some(l) = s.label {
        tx.execute(
            "UPDATE photos SET color_label = ?2 WHERE id = ?1",
            params![photo_id, l.as_str()],
        )?;
    }
    if s.title.is_some() || s.caption.is_some() {
        tx.execute(
            "UPDATE photos SET title = ifnull(?2, title), caption = ifnull(?3, caption) WHERE id = ?1",
            params![photo_id, s.title, s.caption],
        )?;
    }
    for k in &s.keywords {
        if let Some(kid) = ensure_keyword_in(tx, k)? {
            tx.execute(
                "INSERT OR IGNORE INTO photo_keywords (photo_id, keyword_id) VALUES (?1, ?2)",
                params![photo_id, kid],
            )?;
        }
    }
    if let Some(d) = &s.develop {
        let json = serde_json::to_string(d).map_err(|e| CatalogError::Invalid(e.to_string()))?;
        let ts = now();
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO develop (photo_id, settings, updated_at) VALUES (?1, ?2, ?3)",
            params![photo_id, json, ts],
        )?;
        if inserted > 0 {
            tx.execute(
                "INSERT INTO develop_history (photo_id, settings, label, created_at) VALUES (?1, ?2, 'From XMP sidecar', ?3)",
                params![photo_id, json, ts],
            )?;
        }
    }
    fts::refresh(tx, photo_id)?;
    Ok(())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const NAMESPACES: [(&str, &str); 4] = [
    ("xmp", "http://ns.adobe.com/xap/1.0/"),
    ("dc", "http://purl.org/dc/elements/1.1/"),
    ("lr", "http://ns.adobe.com/lightroom/1.0/"),
    ("rdf", "http://www.w3.org/1999/02/22-rdf-syntax-ns#"),
];

/// Remove `<key>...</key>` (and a self-closed `<key/>`) from `xml`.
fn remove_element(xml: &mut String, key: &str) {
    while let Some(start) = xml.find(&format!("<{key}")) {
        let after = &xml[start + key.len() + 1..];
        if !after.starts_with(['>', ' ', '/']) {
            break;
        }
        let close = format!("</{key}>");
        let end = match (
            xml[start..].find("/>"),
            xml[start..].find('>'),
            xml[start..].find(&close),
        ) {
            (Some(sc), Some(gt), _) if sc + 1 == gt => start + sc + 2,
            (_, _, Some(c)) => start + c + close.len(),
            _ => break,
        };
        // Take the line's leading whitespace too.
        let line_start = xml[..start].rfind('\n').map_or(start, |n| {
            if xml[n + 1..start].trim().is_empty() {
                n
            } else {
                start
            }
        });
        xml.replace_range(line_start..end, "");
    }
}

/// Set (or with `None` remove) an attribute on the first description.
fn set_attr(xml: &mut String, key: &str, value: Option<&str>) {
    let Some(start) = xml.find("<rdf:Description") else {
        return;
    };
    let Some(head_len) = xml[start..].find('>') else {
        return;
    };
    let head = xml[start..start + head_len].to_owned();
    let needle = format!(" {key}=\"");
    let new_head = match head.find(&needle) {
        Some(i) => {
            let vstart = i + needle.len();
            let vend = head[vstart..].find('"').map_or(head.len(), |e| e + vstart);
            match value {
                Some(v) => format!("{}{}{}", &head[..vstart], esc(v), &head[vend..]),
                None => format!("{}{}", &head[..i], &head[(vend + 1).min(head.len())..]),
            }
        }
        None => match value {
            Some(v) => {
                let insert_at = head.trim_end_matches('/').len();
                format!(
                    "{}\n   {key}=\"{}\"{}",
                    &head[..insert_at],
                    esc(v),
                    &head[insert_at..]
                )
            }
            None => head.clone(),
        },
    };
    xml.replace_range(start..start + head_len, &new_head);
}

/// A sidecar with `o` in it: `existing` updated (everything else kept), or new.
pub fn render(existing: Option<&str>, o: &Organizing) -> String {
    let mut xml = existing
        .filter(|x| x.contains("<rdf:Description"))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"Safelight\">\n <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n  <rdf:Description rdf:about=\"\">\n  </rdf:Description>\n </rdf:RDF>\n</x:xmpmeta>\n".to_owned()
        });
    // A self-closed description gets a body.
    if let Some(start) = xml.find("<rdf:Description")
        && let Some(len) = xml[start..].find('>')
        && xml[start..start + len].ends_with('/')
    {
        xml.replace_range(start + len - 1..start + len + 1, ">\n  </rdf:Description>");
    }
    for (prefix, uri) in NAMESPACES {
        let decl = format!("xmlns:{prefix}=");
        if !description_head(&xml).is_some_and(|h| h.contains(&decl))
            && !xml.contains(&format!("{decl}\"{uri}\""))
        {
            set_attr(&mut xml, &format!("xmlns:{prefix}"), Some(uri));
        }
    }
    set_attr(&mut xml, "xmp:Rating", Some(&o.rating.to_string()));
    let label = o.label.map(|l| {
        let s = l.as_str();
        s[..1].to_uppercase() + &s[1..]
    });
    set_attr(&mut xml, "xmp:Label", label.as_deref());
    for key in [
        "xmp:Rating",
        "xmp:Label",
        "dc:subject",
        "lr:hierarchicalSubject",
        "dc:title",
        "dc:description",
    ] {
        remove_element(&mut xml, key);
    }
    let mut body = String::new();
    let alt = |key: &str, v: &Option<String>| {
        v.as_ref().map(|t| {
            format!(
                "   <{key}>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </{key}>\n",
                esc(t)
            )
        })
    };
    body.extend(alt("dc:title", &o.title));
    body.extend(alt("dc:description", &o.caption));
    if !o.keywords.is_empty() {
        let leaves: Vec<String> = o
            .keywords
            .iter()
            .filter_map(|k| k.rsplit('/').next().map(str::to_owned))
            .collect();
        let li = |v: &[String]| -> String {
            v.iter()
                .map(|k| format!("     <rdf:li>{}</rdf:li>\n", esc(k)))
                .collect()
        };
        body.push_str(&format!(
            "   <dc:subject>\n    <rdf:Bag>\n{}    </rdf:Bag>\n   </dc:subject>\n",
            li(&leaves)
        ));
        let hier: Vec<String> = o.keywords.iter().map(|k| k.replace('/', "|")).collect();
        body.push_str(&format!(
            "   <lr:hierarchicalSubject>\n    <rdf:Bag>\n{}    </rdf:Bag>\n   </lr:hierarchicalSubject>\n",
            li(&hier)
        ));
    }
    if let Some(start) = xml.find("<rdf:Description")
        && let Some(close) = xml[start..].find("</rdf:Description>")
    {
        let at = start + close;
        // Before the closing tag's own line.
        let line = xml[..at].rfind('\n').map_or(at, |n| n + 1);
        let at = if xml[line..at].trim().is_empty() {
            line
        } else {
            at
        };
        xml.insert_str(at, &body);
    }
    xml
}

/// Write `o` into the sidecar beside `file` (created if there's none), keeping what
/// else is in it.
pub fn write_beside(file: &Path, o: &Organizing) -> std::io::Result<PathBuf> {
    let path = sidecar_path(file).unwrap_or_else(|| file.with_extension("xmp"));
    let existing = match std::fs::read_to_string(&path) {
        Ok(x) => Some(x),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // Unreadable isn't the same as absent: don't replace what's there.
        Err(e) => return Err(e),
    };
    let xml = render(existing.as_deref(), o);
    if existing.as_deref() != Some(xml.as_str()) {
        let tmp = path.with_extension("xmp.safelight-tmp");
        std::fs::write(&tmp, &xml)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

/// A sidecar waiting to be written on a paired computer.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitingSidecar {
    pub photo: PhotoId,
    pub generation: i64,
    /// The photo's file, as that computer spells it.
    pub path: String,
    pub content: Organizing,
}

impl Catalog {
    /// Note that these photos' sidecars are to be written on the paired computers they
    /// are kept on. Photos with no file on one are skipped. Returns how many were noted.
    pub fn queue_sidecars(&mut self, ids: &[PhotoId]) -> Result<u64> {
        let mut noted = 0;
        for &id in ids {
            let kept = self
                .photo(id)?
                .files
                .iter()
                .any(|f| !f.missing && crate::parse_agent_root(&f.path).is_some());
            if kept {
                self.conn.execute(
                    "INSERT INTO pending_sidecars (photo_id) VALUES (?1)
                     ON CONFLICT (photo_id) DO UPDATE SET generation = generation + 1",
                    [id],
                )?;
                noted += 1;
            }
        }
        Ok(noted)
    }

    /// `(how many wait, a number that changes when more do)`.
    pub fn sidecars_mark(&self) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT count(*), coalesce(sum(generation), 0) FROM pending_sidecars",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Up to `limit` sidecars waiting to be written on computer `agent`, of photos with
    /// ids above `after`, by id.
    pub fn sidecars_waiting(
        &self,
        agent: i64,
        after: PhotoId,
        limit: usize,
    ) -> Result<Vec<WaitingSidecar>> {
        let mut stmt = self.conn.prepare(
            "SELECT photo_id, generation FROM pending_sidecars WHERE photo_id > ?1 ORDER BY photo_id",
        )?;
        let mut rows = stmt.query([after])?;
        let mut out = Vec::new();
        while out.len() < limit
            && let Some(row) = rows.next()?
        {
            let (photo, generation) = (row.get(0)?, row.get(1)?);
            let path = self
                .photo(photo)?
                .files
                .iter()
                .filter(|f| !f.missing)
                .filter_map(|f| crate::parse_agent_root(&f.path))
                .find(|(a, _)| *a == agent)
                .map(|(_, p)| p);
            if let Some(path) = path {
                out.push(WaitingSidecar {
                    photo,
                    generation,
                    path,
                    content: self.organizing(photo)?,
                });
            }
        }
        Ok(out)
    }

    /// A waiting sidecar was written (stays waiting if the photo changed since).
    pub fn sidecar_written(&mut self, photo: PhotoId, generation: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM pending_sidecars WHERE photo_id = ?1 AND generation = ?2",
            params![photo, generation],
        )?;
        Ok(())
    }

    /// What Safelight would write into a photo's sidecar.
    pub fn organizing(&self, id: PhotoId) -> Result<Organizing> {
        let d = self.photo(id)?;
        Ok(Organizing {
            rating: d.summary.rating,
            label: d.summary.color_label,
            keywords: d.keywords,
            title: d.title,
            caption: d.caption,
        })
    }

    /// Write a photo's rating, label, keywords, title and caption into the XMP
    /// sidecar beside its (first present) file, keeping what else is in it. (For files
    /// kept on other computers, see [`Self::queue_sidecars`].)
    pub fn write_sidecar(&self, id: PhotoId) -> Result<PathBuf> {
        let d = self.photo(id)?;
        let file = d
            .files
            .iter()
            .find(|f| !f.missing && !f.path.starts_with("agent:"))
            .ok_or_else(|| {
                CatalogError::NotFound(format!("photo {id}: no copy on this computer"))
            })?;
        Ok(write_beside(Path::new(&file.path), &self.organizing(id)?)?)
    }

    /// The sidecar a cataloged photo had when it came in, read again (for tests and
    /// tools).
    pub fn read_sidecar(&self, id: PhotoId) -> Result<Option<Sidecar>> {
        let d = self.photo(id)?;
        Ok(d.files
            .iter()
            .find_map(|f| sidecar_path(Path::new(&f.path)))
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|x| parse(&x)))
    }
}

/// Take in a new photo's sidecar, given its text.
pub(crate) fn take_in_text(tx: &Connection, photo_id: PhotoId, xml: &str) -> Result<()> {
    apply_sidecar(tx, photo_id, &parse(xml))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScanOptions;
    use crate::test_util::write_jpeg;

    const LIGHTROOM: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="Adobe XMP Core 7.0">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:dc="http://purl.org/dc/elements/1.1/"
    xmlns:lr="http://ns.adobe.com/lightroom/1.0/"
    xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
   xmp:Rating="4"
   xmp:Label="Green"
   crs:ProcessVersion="15.4"
   crs:Exposure2012="+0.50"
   crs:Contrast2012="+12">
   <dc:title>
    <rdf:Alt>
     <rdf:li xml:lang="x-default">Beach &amp; sky</rdf:li>
    </rdf:Alt>
   </dc:title>
   <dc:subject>
    <rdf:Bag>
     <rdf:li>Ana</rdf:li>
     <rdf:li>summer</rdf:li>
    </rdf:Bag>
   </dc:subject>
   <lr:hierarchicalSubject>
    <rdf:Bag>
     <rdf:li>People|Ana</rdf:li>
    </rdf:Bag>
   </lr:hierarchicalSubject>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#;

    #[test]
    fn reads_lightroom_sidecars() {
        let s = parse(LIGHTROOM);
        assert_eq!(s.rating, Some(4));
        assert_eq!(s.label, Some(ColorLabel::Green));
        assert_eq!(s.keywords, vec!["People/Ana", "summer"]);
        assert_eq!(s.title.as_deref(), Some("Beach & sky"));
        let d = s.develop.expect("develop settings");
        assert_eq!((d.exposure, d.contrast), (0.5, 12.0));
    }

    #[test]
    fn writing_keeps_what_else_is_there() {
        let o = Organizing {
            rating: 2,
            label: None,
            keywords: vec!["Places/Rome".into()],
            title: None,
            caption: Some("At the <forum>".into()),
        };
        let out = render(Some(LIGHTROOM), &o);
        assert!(
            out.contains("crs:Exposure2012=\"+0.50\""),
            "develop kept: {out}"
        );
        let back = parse(&out);
        assert_eq!(back.rating, Some(2));
        assert_eq!(back.label, None, "label removed");
        assert_eq!(back.keywords, vec!["Places/Rome"]);
        assert_eq!(back.title, None);
        assert_eq!(back.caption.as_deref(), Some("At the <forum>"));
        assert_eq!(back.develop.unwrap().contrast, 12.0);
        // Idempotent.
        assert_eq!(render(Some(&out), &o), out);
        // From nothing.
        let fresh = render(None, &o);
        assert_eq!(parse(&fresh).keywords, vec!["Places/Rome"]);
        assert!(fresh.contains("xmlns:dc="));
    }

    #[test]
    fn sidecars_come_in_with_new_photos_and_go_out() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("Pictures");
        write_jpeg(&lib.join("IMG_1.jpg"), 1);
        std::fs::write(lib.join("IMG_1.xmp"), LIGHTROOM).unwrap();
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&lib, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        let id = cat.query(&Default::default()).unwrap()[0].id;
        let d = cat.photo(id).unwrap();
        assert_eq!(d.summary.rating, 4);
        assert_eq!(d.summary.color_label, Some(ColorLabel::Green));
        assert_eq!(d.keywords, vec!["People/Ana", "summer"]);
        assert_eq!(d.title.as_deref(), Some("Beach & sky"));
        assert_eq!(cat.develop_settings(id).unwrap().exposure, 0.5);
        // Change it here, write it back.
        cat.set_rating(&[id], 1).unwrap();
        let path = cat.write_sidecar(id).unwrap();
        assert_eq!(path, lib.canonicalize().unwrap().join("IMG_1.xmp"));
        let back = parse(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(back.rating, Some(1));
        assert_eq!(
            back.develop.unwrap().contrast,
            12.0,
            "Lightroom's develop kept"
        );
    }

    #[test]
    fn sidecars_for_another_computer_wait_until_written() {
        let tmp = tempfile::tempdir().unwrap();
        let there = tmp.path().join("laptop");
        write_jpeg(&there.join("a.jpg"), 1);
        write_jpeg(&there.join("b.jpg"), 2);
        let local = tmp.path().join("here");
        write_jpeg(&local.join("c.jpg"), 3);
        let mut cat = Catalog::open(tmp.path().join("c.sqlite")).unwrap();
        cat.scan(&local, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        let root = cat.add_agent_root(7, "/there").unwrap();
        let files = crate::LocalFiles { root: there };
        cat.scan_with(&root, &files, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        let ids: Vec<i64> = cat
            .query(&Default::default())
            .unwrap()
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(cat.queue_sidecars(&ids).unwrap(), 2, "not the local one");
        assert!(cat.sidecars_waiting(8, 0, 10).unwrap().is_empty());
        let first = cat.sidecars_waiting(7, 0, 1).unwrap().remove(0);
        assert!(first.path.starts_with("/there/"), "{}", first.path);
        assert_eq!(cat.sidecars_waiting(7, first.photo, 10).unwrap().len(), 1);

        // Changed again while the first state was being written: it stays waiting.
        cat.set_rating(&[first.photo], 5).unwrap();
        cat.queue_sidecars(&[first.photo]).unwrap();
        cat.sidecar_written(first.photo, first.generation).unwrap();
        let again = cat.sidecars_waiting(7, 0, 1).unwrap().remove(0);
        assert_eq!((again.photo, again.content.rating), (first.photo, 5));
        cat.sidecar_written(again.photo, again.generation).unwrap();
        assert_eq!(cat.sidecars_waiting(7, 0, 10).unwrap().len(), 1);
    }
}
