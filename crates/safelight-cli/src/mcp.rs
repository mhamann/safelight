//! `safelight mcp`: a Model Context Protocol server on stdin/stdout, so an AI
//! assistant (Claude Desktop, Claude Code...) can search, look at, rate, tag, collect,
//! edit and export photos in a Safelight library.
//!
//! It works on the catalog file directly (like the other commands), one request at a
//! time: newline-delimited JSON-RPC 2.0, the MCP stdio transport. Logs go to stderr.
//! Edits are recorded in each photo's history (labelled "Assistant: ...") and their
//! previews remade, so they can be undone in Safelight; a browser that has the photo
//! open shows them after reloading.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use safelight_catalog::{Catalog, ExportFormat, ExportOptions, ScanOptions};
use safelight_core::{CollectionKind, ColorLabel, Flag, PhotoFilter, PhotoId, RatingFilter};
use serde_json::{Value, json};

/// The MCP revision this server speaks (older clients' versions are echoed back).
const PROTOCOL: &str = "2025-06-18";

const INSTRUCTIONS: &str = "Safelight is a photo library and raw editor. Find photos \
with search_photos (ids are what every other tool takes), look at them with view_photo, \
and organize them with ratings (0-5), flags (pick/reject), color labels, keywords \
(paths like People/Ana) and collections. Develop edits are JSON (get_develop shows a \
photo's): set_develop merges a partial object into each photo's edit, e.g. \
{\"exposure\": 0.5, \"contrast\": 20} or {\"profile\": \"Camera\", \"look\": {\"name\": \
\"Adobe Color\"}}. Sliders run -100..100 except exposure (-5..5 EV). Every edit can be \
undone in Safelight's history.";

pub fn serve(catalog_path: &Path) -> Result<()> {
    let mut cat = Catalog::open(catalog_path)
        .with_context(|| format!("opening catalog {}", catalog_path.display()))?;
    tracing::info!("MCP server on {}", catalog_path.display());
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&mut cat, &msg),
            Err(e) => Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut out, &reply)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// One message → its reply (notifications get none).
fn handle(cat: &mut Catalog, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let id = id?; // Notifications (initialized, cancelled...) need no reply.
    let result = match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "safelight", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call(cat, name, &args) {
                Ok(content) => json!({"content": content}),
                Err(e) => json!({
                    "content": [{"type": "text", "text": format!("{e:#}")}],
                    "isError": true,
                }),
            }
        }
        _ => return Some(error(id, -32601, &format!("unknown method {method}"))),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn ids_schema() -> Value {
    json!({"type": "array", "items": {"type": "integer"}, "description": "Photo ids"})
}

/// The tools, as MCP lists them.
fn tools() -> Value {
    let ro = json!({"readOnlyHint": true});
    json!([
        {
            "name": "search_photos",
            "description": "Find photos. All given filters must match. Returns one line per photo: id, file, capture time, rating, flag, label, camera, size.",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {
                "text": {"type": "string", "description": "Full-text search over file names, folders, keywords, camera, lens and caption"},
                "rating": {"type": "string", "description": "e.g. \"3\" (exactly), \">=4\" or \"4+\", \"<=2\""},
                "flag": {"type": "string", "enum": ["pick", "reject", "none"]},
                "color_label": {"type": "string", "enum": ["red", "yellow", "green", "blue", "purple"]},
                "camera": {"type": "string"}, "lens": {"type": "string"},
                "folder": {"type": "string", "description": "Absolute folder path (and below)"},
                "keyword": {"type": "string"},
                "collection": {"type": "string", "description": "Collection path"},
                "from": {"type": "string", "description": "Captured on or after (YYYY-MM-DD)"},
                "to": {"type": "string", "description": "Captured on or before (YYYY-MM-DD)"},
                "sort": {"type": "string", "enum": ["oldest", "newest", "name", "rating", "imported"]},
                "limit": {"type": "integer", "description": "Default 50, at most 1000"},
                "offset": {"type": "integer"}
            }}
        },
        {
            "name": "save_smart_collection",
            "description": "Save a search as a smart collection: it keeps showing whatever matches (new photos included). Takes search_photos' filters plus `collection_path` (e.g. \"Smart/Best of 2026\"); saving to an existing smart collection replaces its search.",
            "inputSchema": {"type": "object", "properties": {
                "collection_path": {"type": "string"},
                "text": {"type": "string"}, "rating": {"type": "string"},
                "flag": {"type": "string", "enum": ["pick", "reject", "none"]},
                "color_label": {"type": "string", "enum": ["red", "yellow", "green", "blue", "purple"]},
                "camera": {"type": "string"}, "lens": {"type": "string"},
                "folder": {"type": "string"}, "keyword": {"type": "string"},
                "collection": {"type": "string"},
                "from": {"type": "string"}, "to": {"type": "string"}
            }, "required": ["collection_path"]}
        },
        {
            "name": "get_photo",
            "description": "Everything about one photo: files, camera settings, rating, keywords, collections, caption, and a summary of its edit.",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}
        },
        {
            "name": "view_photo",
            "description": "See a photo as edited, as a JPEG (long edge `size` pixels, default 1024).",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {
                "id": {"type": "integer"},
                "size": {"type": "integer", "description": "Long edge, 256-2048"}
            }, "required": ["id"]}
        },
        {
            "name": "set_rating",
            "description": "Set star ratings (0 clears).",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "rating": {"type": "integer", "minimum": 0, "maximum": 5}}, "required": ["ids", "rating"]}
        },
        {
            "name": "set_flag",
            "description": "Flag photos as pick or reject (none clears).",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "flag": {"type": "string", "enum": ["pick", "reject", "none"]}}, "required": ["ids", "flag"]}
        },
        {
            "name": "set_color_label",
            "description": "Set color labels (none clears).",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "label": {"type": "string", "enum": ["red", "yellow", "green", "blue", "purple", "none"]}}, "required": ["ids", "label"]}
        },
        {
            "name": "set_caption",
            "description": "Set the title and/or caption (an empty string clears).",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "title": {"type": "string"}, "caption": {"type": "string"}}, "required": ["ids"]}
        },
        {
            "name": "tag_photos",
            "description": "Add keywords to photos (or remove them with remove: true). Keywords are paths like \"Places/Paris\"; missing ones are created.",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "keywords": {"type": "array", "items": {"type": "string"}}, "remove": {"type": "boolean"}}, "required": ["ids", "keywords"]}
        },
        {
            "name": "list_keywords",
            "description": "Every keyword with how many photos have it.",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "list_collections",
            "description": "Every collection (path, kind, photo count).",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "collect_photos",
            "description": "Add photos to a collection (created if missing; a path like \"Trips/Rome\"), or remove them with remove: true.",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "collection": {"type": "string"}, "remove": {"type": "boolean"}}, "required": ["ids", "collection"]}
        },
        {
            "name": "list_folders",
            "description": "The library's folders with photo counts.",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "library_stats",
            "description": "Totals: photos, files, picks, rated, keywords, collections, date range.",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "get_develop",
            "description": "A photo's edit as JSON (what set_develop takes).",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}
        },
        {
            "name": "set_develop",
            "description": "Edit photos: merge `changes` (a partial edit, as get_develop shows) into each photo's own edit. Use reset: true to start from the default edit instead.",
            "inputSchema": {"type": "object", "properties": {
                "ids": ids_schema(),
                "changes": {"type": "object"},
                "reset": {"type": "boolean"},
                "label": {"type": "string", "description": "What the change is, for the photo's history"}
            }, "required": ["ids", "changes"]}
        },
        {
            "name": "auto_adjust",
            "description": "Let Safelight set white balance and/or tone (exposure, highlights, shadows, whites, blacks) for each photo, as its Auto buttons do. Raw photos only.",
            "inputSchema": {"type": "object", "properties": {"ids": ids_schema(), "white_balance": {"type": "boolean"}, "tone": {"type": "boolean"}}, "required": ["ids"]}
        },
        {
            "name": "list_profiles",
            "description": "The profile looks an edit can use ({\"profile\": \"Camera\", \"look\": {\"name\": ..., \"amount\": 0-2}}).",
            "annotations": ro,
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "export_photos",
            "description": "Render photos as edited into a folder.",
            "inputSchema": {"type": "object", "properties": {
                "ids": ids_schema(),
                "folder": {"type": "string"},
                "format": {"type": "string", "enum": ["jpeg", "tiff"], "description": "tiff: 16-bit, for editing elsewhere"},
                "max_edge": {"type": "integer"},
                "quality": {"type": "integer", "description": "JPEG quality, 1-100 (default 92)"}
            }, "required": ["ids", "folder"]}
        }
    ])
}

fn text(s: impl Into<String>) -> Result<Value> {
    Ok(json!([{"type": "text", "text": s.into()}]))
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn ids(args: &Value) -> Result<Vec<PhotoId>> {
    let ids: Vec<PhotoId> = args
        .get("ids")
        .and_then(Value::as_array)
        .context("`ids` (an array of photo ids) is required")?
        .iter()
        .map(|v| v.as_i64().context("photo ids are integers"))
        .collect::<Result<_>>()?;
    if ids.is_empty() {
        bail!("no photo ids given");
    }
    Ok(ids)
}

fn one_id(args: &Value) -> Result<PhotoId> {
    args.get("id")
        .and_then(Value::as_i64)
        .context("`id` (a photo id) is required")
}

fn date(s: &str, end: bool) -> Result<chrono::NaiveDateTime> {
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .with_context(|| format!("{s}: dates are YYYY-MM-DD"))?;
    Ok(if end {
        d.and_hms_opt(23, 59, 59).expect("valid time")
    } else {
        d.and_hms_opt(0, 0, 0).expect("valid time")
    })
}

fn call(cat: &mut Catalog, name: &str, args: &Value) -> Result<Value> {
    match name {
        "search_photos" => search(cat, args),
        "save_smart_collection" => {
            let path = arg_str(args, "collection_path").context("`collection_path` is required")?;
            let f = filter_from(cat, args)?;
            let id = cat.save_smart_collection(path, &f)?;
            let n = cat.count(&PhotoFilter {
                collection: Some(id),
                ..Default::default()
            })?;
            text(format!(
                "saved smart collection {path}: {n} photos match now"
            ))
        }
        "get_photo" => {
            let id = one_id(args)?;
            let d = cat.photo(id)?;
            let s = cat.develop_settings(id)?;
            let mut v = serde_json::to_value(&d)?;
            v["edited"] = json!(!s.is_default());
            v["edit_summary"] = json!(edit_summary(&s));
            text(serde_json::to_string_pretty(&v)?)
        }
        "view_photo" => {
            let id = one_id(args)?;
            let size = args
                .get("size")
                .and_then(Value::as_u64)
                .unwrap_or(1024)
                .clamp(256, 2048) as u32;
            let jpeg = match cat.best_preview(id, size) {
                // Previews are JPEGs of the edited photo; shrink one that's bigger.
                Some(p) => {
                    let img = image::open(&p)?;
                    let img = if img.width().max(img.height()) > size {
                        img.resize(size, size, image::imageops::FilterType::Triangle)
                    } else {
                        img
                    };
                    let mut out = Vec::new();
                    img.to_rgb8().write_to(
                        &mut std::io::Cursor::new(&mut out),
                        image::ImageFormat::Jpeg,
                    )?;
                    out
                }
                None => {
                    cat.export_photo(
                        id,
                        &ExportOptions {
                            max_edge: Some(size),
                            jpeg_quality: 85,
                            ..Default::default()
                        },
                    )?
                    .bytes
                }
            };
            Ok(json!([{"type": "image", "data": base64(&jpeg), "mimeType": "image/jpeg"}]))
        }
        "set_rating" => {
            let r = args
                .get("rating")
                .and_then(Value::as_u64)
                .filter(|r| *r <= 5)
                .context("`rating` 0-5 is required")?;
            let n = cat.set_rating(&ids(args)?, r as u8)?;
            text(format!("rated {n} photos {r}★"))
        }
        "set_flag" => {
            let flag: Flag = arg_str(args, "flag")
                .context("`flag` is required")?
                .parse()
                .map_err(|e| anyhow!("{e}"))?;
            let n = cat.set_flag(&ids(args)?, flag)?;
            text(format!("flagged {n} photos"))
        }
        "set_color_label" => {
            let label = match arg_str(args, "label").context("`label` is required")? {
                "none" => None,
                l => Some(l.parse::<ColorLabel>().map_err(|e| anyhow!("{e}"))?),
            };
            let n = cat.set_color_label(&ids(args)?, label)?;
            text(format!("labelled {n} photos"))
        }
        "set_caption" => {
            let ids = ids(args)?;
            let blank = |s: &str| (!s.is_empty()).then(|| s.to_owned());
            let mut n = 0;
            if let Some(t) = args.get("title").and_then(Value::as_str) {
                n = cat.set_title(&ids, blank(t).as_deref())?;
            }
            if let Some(c) = args.get("caption").and_then(Value::as_str) {
                n = n.max(cat.set_caption(&ids, blank(c).as_deref())?);
            }
            text(format!("updated {n} photos"))
        }
        "tag_photos" => {
            let ids = ids(args)?;
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            let keywords = args
                .get("keywords")
                .and_then(Value::as_array)
                .context("`keywords` is required")?;
            let mut done = Vec::new();
            for k in keywords.iter().filter_map(Value::as_str) {
                let k = k.trim().trim_matches('/');
                if k.is_empty() {
                    continue;
                }
                let kid = cat.ensure_keyword(k)?;
                let n = if remove {
                    cat.untag(&ids, kid)?
                } else {
                    cat.tag(&ids, kid)?
                };
                done.push(format!("{k}: {n}"));
            }
            text(format!(
                "{} ({})",
                if remove { "untagged" } else { "tagged" },
                done.join(", ")
            ))
        }
        "list_keywords" => {
            let lines: Vec<String> = cat
                .keywords()?
                .into_iter()
                .map(|k| format!("{} ({})", k.path, k.photo_count))
                .collect();
            text(if lines.is_empty() {
                "no keywords".to_owned()
            } else {
                lines.join("\n")
            })
        }
        "list_collections" => {
            let lines: Vec<String> = cat
                .collections()?
                .into_iter()
                .map(|c| format!("{} [{:?}] ({})", c.path, c.kind, c.photo_count))
                .collect();
            text(if lines.is_empty() {
                "no collections".to_owned()
            } else {
                lines.join("\n")
            })
        }
        "collect_photos" => {
            let ids = ids(args)?;
            let path = arg_str(args, "collection").context("`collection` is required")?;
            let remove = args.get("remove").and_then(Value::as_bool).unwrap_or(false);
            if remove {
                let c = cat
                    .find_collection(path)?
                    .with_context(|| format!("no collection {path}"))?;
                let n = cat.remove_from_collection(c, &ids)?;
                text(format!("removed {n} photos from {path}"))
            } else {
                let c = cat.ensure_collection(path, CollectionKind::Manual)?;
                let n = cat.add_to_collection(c, &ids)?;
                text(format!("added {n} photos to {path}"))
            }
        }
        "list_folders" => {
            let lines: Vec<String> = cat
                .folders()?
                .into_iter()
                .filter(|f| f.photo_count > 0)
                .map(|f| format!("{} ({})", f.abs_path(), f.photo_count))
                .collect();
            text(lines.join("\n"))
        }
        "library_stats" => text(format!("{:#?}", cat.stats()?)),
        "get_develop" => {
            let s = cat.develop_settings(one_id(args)?)?;
            text(serde_json::to_string_pretty(&s)?)
        }
        "set_develop" => set_develop(cat, args),
        "auto_adjust" => auto_adjust(cat, args),
        "list_profiles" => {
            let mut lines = vec![
                "Safelight (profile: \"Safelight\")".to_owned(),
                "Camera profile, e.g. Adobe Standard (profile: \"Camera\", no look)".to_owned(),
            ];
            lines.extend(
                safelight_catalog::looks::names()
                    .into_iter()
                    .map(|(g, n)| format!("{g}: {n}")),
            );
            text(lines.join("\n"))
        }
        "export_photos" => export(cat, args),
        _ => bail!("unknown tool {name}"),
    }
}

/// The filter `search_photos`' arguments describe.
fn filter_from(cat: &Catalog, args: &Value) -> Result<PhotoFilter> {
    let mut f = PhotoFilter {
        text: arg_str(args, "text").map(str::to_owned),
        camera: arg_str(args, "camera").map(str::to_owned),
        lens: arg_str(args, "lens").map(str::to_owned),
        folder: arg_str(args, "folder").map(str::to_owned),
        keyword: arg_str(args, "keyword").map(str::to_owned),
        limit: Some(
            args.get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 1000) as u32,
        ),
        offset: args.get("offset").and_then(Value::as_u64).map(|o| o as u32),
        ..Default::default()
    };
    if let Some(r) = arg_str(args, "rating") {
        f.rating = Some(r.parse::<RatingFilter>().map_err(|e| anyhow!("{e}"))?);
    }
    if let Some(fl) = arg_str(args, "flag") {
        f.flag = Some(fl.parse::<Flag>().map_err(|e| anyhow!("{e}"))?);
    }
    if let Some(l) = arg_str(args, "color_label") {
        f.color_label = Some(l.parse::<ColorLabel>().map_err(|e| anyhow!("{e}"))?);
    }
    if let Some(c) = arg_str(args, "collection") {
        f.collection = Some(
            cat.find_collection(c)?
                .with_context(|| format!("no collection {c}"))?,
        );
    }
    if let Some(d) = arg_str(args, "from") {
        f.captured_from = Some(date(d, false)?);
    }
    if let Some(d) = arg_str(args, "to") {
        f.captured_to = Some(date(d, true)?);
    }
    f.sort = match arg_str(args, "sort") {
        Some("newest") => safelight_core::SortOrder::CaptureTimeDesc,
        Some("name") => safelight_core::SortOrder::FileName,
        Some("rating") => safelight_core::SortOrder::Rating,
        Some("imported") => safelight_core::SortOrder::ImportOrder,
        _ => safelight_core::SortOrder::CaptureTime,
    };
    Ok(f)
}

fn search(cat: &Catalog, args: &Value) -> Result<Value> {
    let f = filter_from(cat, args)?;
    let total = cat.count(&PhotoFilter {
        limit: None,
        offset: None,
        ..f.clone()
    })?;
    let photos = cat.query(&f)?;
    let mut lines = vec![format!(
        "{} of {total} matching photos (id | file | captured | rating | flag | label | camera | size)",
        photos.len()
    )];
    for p in photos {
        lines.push(format!(
            "{} | {} | {} | {}★ | {} | {} | {} | {}",
            p.id,
            p.file_name,
            p.capture_time
                .map_or("-".to_owned(), |t| t.format("%Y-%m-%d %H:%M").to_string()),
            p.rating,
            match p.flag {
                Flag::Pick => "pick",
                Flag::Reject => "reject",
                Flag::None => "-",
            },
            p.color_label.map_or("-", |l| l.as_str()),
            p.camera_model.as_deref().unwrap_or("-"),
            match (p.width, p.height) {
                (Some(w), Some(h)) => format!("{w}×{h}"),
                _ => "-".to_owned(),
            },
        ));
    }
    text(lines.join("\n"))
}

/// The non-default parts of an edit, briefly.
fn edit_summary(s: &safelight_pipeline::DevelopSettings) -> String {
    let d = safelight_pipeline::DevelopSettings::default();
    let mut parts = Vec::new();
    for (name, v, dv) in [
        ("exposure", s.exposure, d.exposure),
        ("contrast", s.contrast, d.contrast),
        ("highlights", s.highlights, d.highlights),
        ("shadows", s.shadows, d.shadows),
        ("whites", s.whites, d.whites),
        ("blacks", s.blacks, d.blacks),
        ("clarity", s.clarity, d.clarity),
        ("dehaze", s.dehaze, d.dehaze),
        ("vibrance", s.vibrance, d.vibrance),
        ("saturation", s.saturation, d.saturation),
    ] {
        if v != dv {
            parts.push(format!("{name} {v:+}"));
        }
    }
    if let Some(l) = &s.look {
        parts.push(format!("look {} {:.0}%", l.name, l.amount * 100.0));
    }
    if !s.crop.is_identity() {
        parts.push("cropped".into());
    }
    if !s.masks.is_empty() {
        parts.push(format!("{} masks", s.masks.len()));
    }
    if parts.is_empty() {
        "no edits".into()
    } else {
        parts.join(", ")
    }
}

/// Objects merge key by key; anything else replaces.
fn merge(into: &mut Value, changes: &Value) {
    match (into, changes) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (slot, v) => *slot = v.clone(),
    }
}

fn set_develop(cat: &mut Catalog, args: &Value) -> Result<Value> {
    let ids = ids(args)?;
    let changes = args
        .get("changes")
        .filter(|c| c.is_object())
        .context("`changes` (an object) is required")?;
    let reset = args.get("reset").and_then(Value::as_bool).unwrap_or(false);
    let label = format!("Assistant: {}", arg_str(args, "label").unwrap_or("develop"));
    let mut changed = Vec::new();
    for &id in &ids {
        let current = if reset {
            safelight_pipeline::DevelopSettings::default()
        } else {
            cat.develop_settings(id)?
        };
        let mut v = serde_json::to_value(&current)?;
        merge(&mut v, changes);
        let mut next: safelight_pipeline::DevelopSettings = serde_json::from_value(v)
            .context("the changes don't make a valid edit (see get_develop for the shape)")?;
        // Changing the profile picks its current version, as in Develop.
        if next.profile != current.profile && next.process == current.process {
            let (profile, look) = (next.profile, next.look.take());
            next.profile = current.profile;
            next.choose_profile(profile, look);
        }
        changed.extend(cat.set_develop(&[id], &next, Some(&label))?);
    }
    refresh_previews(cat, &changed)?;
    let summary = match ids.first() {
        Some(&id) => edit_summary(&cat.develop_settings(id)?),
        None => String::new(),
    };
    text(format!(
        "edited {} of {} photos; photo {} now: {summary}",
        changed.len(),
        ids.len(),
        ids[0]
    ))
}

fn refresh_previews(cat: &mut Catalog, ids: &[PhotoId]) -> Result<()> {
    if !ids.is_empty() {
        cat.rebuild_previews(Some(ids), &ScanOptions::default(), &mut |_, _| {})?;
    }
    Ok(())
}

fn auto_adjust(cat: &mut Catalog, args: &Value) -> Result<Value> {
    let ids = ids(args)?;
    let wb = args
        .get("white_balance")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tone = args.get("tone").and_then(Value::as_bool).unwrap_or(true);
    let mut changed = Vec::new();
    let mut skipped = Vec::new();
    for &id in &ids {
        let summary = cat.photo(id)?.summary;
        if !summary.kind.is_raw() {
            skipped.push(id);
            continue;
        }
        let data = std::sync::Arc::new(std::fs::read(&summary.path)?);
        let scene =
            safelight_pipeline::raw::decode(data, safelight_pipeline::raw::Demosaicing::HalfSize)?
                .downscale(1280);
        let mut s = cat.develop_settings(id)?;
        if wb {
            s.white_balance = safelight_pipeline::auto::auto_white_balance(&scene);
        }
        if tone {
            s = safelight_pipeline::auto::auto_tone(&scene, &s);
        }
        changed.extend(cat.set_develop(&[id], &s, Some("Assistant: auto"))?);
    }
    refresh_previews(cat, &changed)?;
    let mut msg = format!("adjusted {} photos", changed.len());
    if !skipped.is_empty() {
        msg.push_str(&format!(" (skipped {skipped:?}: not raw)"));
    }
    text(msg)
}

fn export(cat: &Catalog, args: &Value) -> Result<Value> {
    let ids = ids(args)?;
    let folder = PathBuf::from(arg_str(args, "folder").context("`folder` is required")?);
    std::fs::create_dir_all(&folder)?;
    let format = match arg_str(args, "format").unwrap_or("jpeg") {
        "tiff" => ExportFormat::Tiff16,
        _ => ExportFormat::Jpeg,
    };
    let opts = ExportOptions {
        format,
        max_edge: args
            .get("max_edge")
            .and_then(Value::as_u64)
            .map(|e| e as u32),
        jpeg_quality: args
            .get("quality")
            .and_then(Value::as_u64)
            .unwrap_or(92)
            .clamp(1, 100) as u8,
        develop: None,
    };
    let mut written = Vec::new();
    for id in ids {
        let e = cat.export_photo(id, &opts)?;
        // Don't overwrite: add a number.
        let mut path = folder.join(&e.file_name);
        let mut n = 1;
        while path.exists() {
            let stem = Path::new(&e.file_name)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            path = folder.join(format!("{stem}-{n}.{}", format.extension()));
            n += 1;
        }
        std::fs::write(&path, &e.bytes)?;
        written.push(path.display().to_string());
    }
    text(format!(
        "wrote {} files:\n{}",
        written.len(),
        written.join("\n")
    ))
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn merging_keeps_what_isnt_changed() {
        let mut v = json!({"exposure": 0.0, "look": {"name": "A", "amount": 1.0}, "masks": [1, 2]});
        merge(
            &mut v,
            &json!({"exposure": 0.5, "look": {"amount": 0.5}, "masks": []}),
        );
        assert_eq!(
            v,
            json!({"exposure": 0.5, "look": {"name": "A", "amount": 0.5}, "masks": []})
        );
    }

    /// A session over a real catalog: initialize, list tools, search, rate, edit.
    #[test]
    fn speaks_mcp_over_a_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let photos = dir.path().join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        for (name, seed) in [("a.jpg", 10u8), ("b.jpg", 200)] {
            image::RgbImage::from_fn(96, 64, |x, y| image::Rgb([seed, x as u8, y as u8]))
                .save(photos.join(name))
                .unwrap();
        }
        let mut cat = Catalog::open(dir.path().join("c.sqlite")).unwrap();
        cat.scan(&photos, &ScanOptions::default(), &mut |_| {})
            .unwrap();
        let rpc = |cat: &mut Catalog, id: i64, method: &str, params: Value| {
            handle(
                cat,
                &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
            )
            .unwrap()
        };
        let init = rpc(
            &mut cat,
            1,
            "initialize",
            json!({"protocolVersion": "2025-03-26"}),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(
            handle(
                &mut cat,
                &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
            )
            .is_none()
        );
        let list = rpc(&mut cat, 2, "tools/list", json!({}));
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"search_photos") && names.contains(&"set_develop"));
        let tool = |cat: &mut Catalog, name: &str, args: Value| {
            let r = rpc(
                cat,
                3,
                "tools/call",
                json!({"name": name, "arguments": args}),
            );
            assert!(r["result"]["isError"].is_null(), "{name}: {r}");
            r["result"]["content"][0].clone()
        };
        let found = tool(&mut cat, "search_photos", json!({"text": "a.jpg"}));
        assert!(
            found["text"].as_str().unwrap().contains("1 of 1"),
            "{found}"
        );
        let id = cat.query(&PhotoFilter::default()).unwrap()[0].id;
        tool(&mut cat, "set_rating", json!({"ids": [id], "rating": 4}));
        tool(
            &mut cat,
            "tag_photos",
            json!({"ids": [id], "keywords": ["Places/Home"]}),
        );
        tool(
            &mut cat,
            "collect_photos",
            json!({"ids": [id], "collection": "Best"}),
        );
        let saved = tool(
            &mut cat,
            "save_smart_collection",
            json!({"collection_path": "Smart/Four up", "rating": ">=4"}),
        );
        assert!(
            saved["text"].as_str().unwrap().contains("1 photos match"),
            "{saved}"
        );
        let rated = tool(
            &mut cat,
            "search_photos",
            json!({"rating": ">=4", "collection": "Best"}),
        );
        assert!(
            rated["text"].as_str().unwrap().contains("1 of 1"),
            "{rated}"
        );
        tool(
            &mut cat,
            "set_develop",
            json!({"ids": [id], "changes": {"exposure": 0.7}}),
        );
        assert_eq!(cat.develop_settings(id).unwrap().exposure, 0.7);
        assert_eq!(cat.photo(id).unwrap().keywords, vec!["Places/Home"]);
        let seen = tool(&mut cat, "view_photo", json!({"id": id, "size": 256}));
        assert_eq!(seen["type"], "image");
        // Bad input is a tool error, not a protocol one.
        let bad = rpc(
            &mut cat,
            4,
            "tools/call",
            json!({"name": "set_rating", "arguments": {"ids": [id], "rating": 9}}),
        );
        assert_eq!(bad["result"]["isError"], true);
        let unknown = rpc(&mut cat, 5, "nope", json!({}));
        assert_eq!(unknown["error"]["code"], -32601);
    }
}
