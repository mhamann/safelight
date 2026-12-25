//! Sidebar (navigation) and inspector (metadata + quick edits).

use std::collections::HashSet;

use leptos::prelude::*;
use safelight_core::{ColorLabel, Flag, FolderInfo, format_exposure_time};
use safelight_protocol::Request;

use crate::api;
use crate::state::{App, Source};
use crate::util::{base_name, format_bytes, format_time};

#[component]
pub fn Sidebar(app: App, children: Children) -> impl IntoView {
    let folder_toggles = RwSignal::new(HashSet::<String>::new());
    // Folders kept on other computers are labeled with the computer's name.
    Effect::new(move |_| {
        let remote = app.sidebar.with(|s| {
            s.as_ref().is_some_and(|s| {
                s.folders.iter().any(|f| f.root_path.starts_with("agent:"))
                    || s.excluded.iter().any(|p| p.starts_with("agent:"))
            })
        });
        if remote && app.agents.with_untracked(Option::is_none) {
            app.load_agents();
        }
    });
    let item = move |label: &'static str, source: Source, count: Option<u64>| {
        let s2 = source.clone();
        view! {
            <li
                class="nav-item"
                class:active=move || app.source.get() == s2
                on:click=move |_| app.source.set(source.clone())
            >
                <span class="nav-label">{label}</span>
                <span class="count">{count.map(|c| c.to_string())}</span>
            </li>
        }
    };

    view! {
        <aside class="sidebar">
            <div class="brand">"Safelight"</div>
            {move || {
                let sb = app.sidebar.get();
                let (total, picks, rejects) = sb
                    .as_ref()
                    .map(|s| (Some(s.total), Some(s.picks), Some(s.rejects)))
                    .unwrap_or_default();
                view! {
                    <section>
                        <h3>"Library"</h3>
                        <ul>
                            {item("All Photographs", Source::All, total)}
                            {item("Picks", Source::Picks, picks)}
                            {item("Rejected", Source::Rejects, rejects)}
                        </ul>
                    </section>
                    <section>
                        <h3>"Folders"</h3>
                        <ul>{sb.as_ref().map(|s| folder_items(app, &s.folders, folder_toggles, &app.agents.get().unwrap_or_default()))}</ul>
                    </section>
                    <section>
                        <h3>"Collections"</h3>
                        <ul>
                            {sb.as_ref().map(|s| {
                                s.collections.iter().map(|c| {
                                    let depth = c.path.matches('/').count();
                                    let is_group = c.kind == safelight_core::CollectionKind::Group;
                                    let is_smart = c.kind == safelight_core::CollectionKind::Smart;
                                    let source = Source::Collection(c.id);
                                    let s2 = source.clone();
                                    let (id, name) = (c.id, c.path.clone());
                                    let over = RwSignal::new(false);
                                    let drop_path = c.path.clone();
                                    let accepts = c.kind == safelight_core::CollectionKind::Manual;
                                    view! {
                                        <li
                                            class="nav-item"
                                            class:group=is_group
                                            class:drop-over=move || over.get()
                                            on:dragover=move |ev: web_sys::DragEvent| {
                                                if accepts && crate::grid::dragging_photos(&ev) {
                                                    ev.prevent_default();
                                                    over.set(true);
                                                }
                                            }
                                            on:dragleave=move |_| over.set(false)
                                            on:drop=move |ev: web_sys::DragEvent| {
                                                over.set(false);
                                                if let Some(ids) = crate::grid::dropped_ids(&ev) {
                                                    ev.prevent_default();
                                                    api::fire(Request::AddToCollection { ids, collection: drop_path.clone() });
                                                }
                                            }
                                            class:active=move || app.source.get() == s2
                                            style:padding-left=format!("{}px", 12 + depth * 14)
                                            on:click=move |_| app.source.set(source.clone())
                                        >
                                            <span class="nav-label">
                                                {is_smart.then(|| view! { <span class="smart-mark" title="Smart collection: shows whatever matches its search">"⚙ "</span> })}
                                                {c.name.clone()}
                                            </span>
                                            <span class="count">{(!is_group).then(|| c.photo_count.to_string())}</span>
                                            <button class="nav-action" title="Delete this collection (photos stay in the library)"
                                                on:click=move |ev| {
                                                    ev.stop_propagation();
                                                    if confirm(&format!("Delete the collection “{name}”? The photos stay in the library.")) {
                                                        if app.source.get_untracked() == Source::Collection(id) {
                                                            app.source.set(Source::All);
                                                        }
                                                        api::fire(Request::DeleteCollection { collection: id });
                                                    }
                                                }>"✕"</button>
                                        </li>
                                    }
                                }).collect_view()
                            })}
                        </ul>
                    </section>
                    {sb.as_ref().filter(|s| !s.excluded.is_empty()).map(|s| {
                        let rows = s.excluded.iter().map(|p| {
                            let path = p.clone();
                            view! {
                                <li class="nav-item excluded" title=p.clone()>
                                    <span class="nav-label">{root_label(p, &app.agents.get().unwrap_or_default())}</span>
                                    <button class="nav-action shown" title="Bring this folder back into the library (rescans)"
                                        on:click=move |_| api::fire(Request::IncludeFolder { path: path.clone() })>"Include"</button>
                                </li>
                            }
                        }).collect_view();
                        view! {
                            <section>
                                <h3>"Excluded"</h3>
                                <ul>{rows}</ul>
                            </section>
                        }
                    })}
                    <section>
                        <h3>"Keywords"</h3>
                        <ul>
                            {sb.as_ref().map(|s| {
                                s.keywords.iter().map(|k| {
                                    let depth = k.path.matches('/').count();
                                    let source = Source::Keyword(k.path.clone());
                                    let s2 = source.clone();
                                    let over = RwSignal::new(false);
                                    let keyword = k.path.clone();
                                    view! {
                                        <li
                                            class="nav-item"
                                            class:active=move || app.source.get() == s2
                                            class:drop-over=move || over.get()
                                            on:dragover=move |ev: web_sys::DragEvent| {
                                                if crate::grid::dragging_photos(&ev) {
                                                    ev.prevent_default();
                                                    over.set(true);
                                                }
                                            }
                                            on:dragleave=move |_| over.set(false)
                                            on:drop=move |ev: web_sys::DragEvent| {
                                                over.set(false);
                                                if let Some(ids) = crate::grid::dropped_ids(&ev) {
                                                    ev.prevent_default();
                                                    api::fire(Request::Tag { ids, keyword: keyword.clone() });
                                                }
                                            }
                                            style:padding-left=format!("{}px", 12 + depth * 14)
                                            on:click=move |_| app.source.set(source.clone())
                                        >
                                            <span class="nav-label">{k.name.clone()}</span>
                                            <span class="count">{k.photo_count}</span>
                                        </li>
                                    }
                                }).collect_view()
                            })}
                        </ul>
                    </section>
                }
            }}
            <div class="sidebar-footer">
                <div class="footer-buttons">
                    <button on:click=move |_| app.import_open.set(true)>"Import…"</button>
                    <button on:click=move |_| api::fire(Request::Rescan)>"Rescan"</button>
                </div>
                <div class="scan-status">{move || app.scan_status.get()}</div>
                {children()}
            </div>
        </aside>
    }
}

/// One row of the folder tree.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderNode {
    pub path: String,
    pub name: String,
    pub depth: usize,
    /// Photos in this folder and everything below it.
    pub count: u64,
    pub has_children: bool,
}

/// Turn the catalog's flat folder list into a pre-ordered tree, synthesizing parent
/// folders that hold no photos themselves (e.g. `2026/` above `2026/2026-04-25/`).
pub fn folder_tree(folders: &[FolderInfo]) -> Vec<FolderNode> {
    use std::collections::BTreeMap;
    let mut roots: BTreeMap<&str, BTreeMap<Vec<&str>, u64>> = BTreeMap::new();
    for f in folders {
        let tree = roots.entry(f.root_path.as_str()).or_default();
        let parts: Vec<&str> = f.rel_path.split('/').filter(|p| !p.is_empty()).collect();
        // Credit this folder and every ancestor (including the root, `[]`).
        for depth in 0..=parts.len() {
            *tree.entry(parts[..depth].to_vec()).or_default() += f.photo_count;
        }
    }
    let mut out = Vec::new();
    for (root, tree) in roots {
        // Vec<&str> keys sort component-wise, which is exactly pre-order.
        let keys: Vec<&Vec<&str>> = tree.keys().collect();
        for (i, parts) in keys.iter().enumerate() {
            let has_children = keys
                .get(i + 1)
                .is_some_and(|next| next.len() > parts.len() && next.starts_with(parts));
            let path = if parts.is_empty() {
                root.to_owned()
            } else {
                format!("{root}/{}", parts.join("/"))
            };
            out.push(FolderNode {
                name: parts
                    .last()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| base_name(root).to_owned()),
                depth: parts.len(),
                count: tree[*parts],
                has_children,
                path,
            });
        }
    }
    out
}

fn confirm(message: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.confirm_with_message(message).ok())
        .unwrap_or(false)
}

/// Ask what excluding a folder would forget, confirm, and exclude it.
fn exclude_folder(app: App, path: String) {
    leptos::task::spawn_local(async move {
        let (photos, edited) =
            match api::request(Request::ExclusionImpact { path: path.clone() }).await {
                Ok(safelight_protocol::Response::ExclusionImpact { photos, edited }) => {
                    (photos, edited)
                }
                _ => return,
            };
        let shown = file_label(&path, &app.agents.get_untracked().unwrap_or_default());
        let mut message = format!(
            "Leave “{shown}” and its subfolders out of the library?\n\n{photos} photo{} only there will be removed from Safelight, and new ones won't be added. The files themselves aren't touched.",
            if photos == 1 { "" } else { "s" }
        );
        if edited > 0 {
            message.push_str(&format!(
                "\n\n{edited} of them have edits, which will be lost."
            ));
        }
        if !confirm(&message) {
            return;
        }
        if api::request(Request::ExcludeFolder { path: path.clone() })
            .await
            .is_ok()
            && matches!(app.source.get_untracked(), Source::Folder(p) if std::path::Path::new(&p).starts_with(&path))
        {
            app.source.set(Source::All);
        }
    });
}

/// A library root's label: its folder name, and for a folder kept on another computer,
/// that computer's name too (`agent:<id>:<path there>`).
pub fn root_label(root: &str, agents: &[safelight_protocol::AgentInfo]) -> String {
    let last = |p: &str| {
        p.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(p)
            .to_owned()
    };
    let Some((id, there)) = root
        .strip_prefix("agent:")
        .and_then(|r| r.split_once(':'))
        .and_then(|(id, p)| Some((id.parse::<i64>().ok()?, p)))
    else {
        return last(root);
    };
    let computer = agents
        .iter()
        .find(|a| a.id == id)
        .map_or("Another computer", |a| a.name.as_str());
    format!("{} on {computer}", last(there))
}

/// A file's path, saying which computer it's on when it isn't this server.
fn file_label(path: &str, agents: &[safelight_protocol::AgentInfo]) -> String {
    let Some((id, there)) = path
        .strip_prefix("agent:")
        .and_then(|r| r.split_once(':'))
        .and_then(|(id, p)| Some((id.parse::<i64>().ok()?, p)))
    else {
        return path.to_owned();
    };
    let computer = agents
        .iter()
        .find(|a| a.id == id)
        .map_or("another computer", |a| a.name.as_str());
    format!("{there} (on {computer})")
}

fn folder_items(
    app: App,
    folders: &[FolderInfo],
    toggled: RwSignal<HashSet<String>>,
    agents: &[safelight_protocol::AgentInfo],
) -> impl IntoView + use<> {
    // Roots and their direct children start expanded; deeper branches start collapsed.
    let toggled_now = toggled.get();
    let mut hide_deeper_than: Option<usize> = None;
    folder_tree(folders)
        .into_iter()
        .filter_map(|node| {
            if let Some(d) = hide_deeper_than {
                if node.depth > d {
                    return None;
                }
                hide_deeper_than = None;
            }
            let default_open = node.depth <= 1;
            let open = default_open != toggled_now.contains(&node.path);
            if node.has_children && !open {
                hide_deeper_than = Some(node.depth);
            }
            let source = Source::Folder(node.path.clone());
            let s2 = source.clone();
            let excluded_path = node.path.clone();
            let name = if node.depth == 0 {
                root_label(&node.path, agents)
            } else {
                node.name.clone()
            };
            let key = node.path.clone();
            let twisty = node.has_children.then(|| {
                view! {
                    <span
                        class="twisty"
                        on:click=move |ev| {
                            ev.stop_propagation();
                            toggled.update(|t| {
                                if !t.remove(&key) {
                                    t.insert(key.clone());
                                }
                            });
                        }
                    >
                        {if open { "▾" } else { "▸" }}
                    </span>
                }
            });
            Some(view! {
                <li
                    class="nav-item"
                    class:active=move || app.source.get() == s2
                    style:padding-left=format!("{}px", 4 + node.depth * 14)
                    title=node.path.clone()
                    on:click=move |_| app.source.set(source.clone())
                >
                    <span class="twisty-slot">{twisty}</span>
                    <span class="nav-label">{name}</span>
                    <span class="count">{node.count}</span>
                    <button class="nav-action" title="Leave this folder out of the library"
                        on:click=move |ev| {
                            ev.stop_propagation();
                            exclude_folder(app, excluded_path.clone());
                        }>"⊘"</button>
                </li>
            })
        })
        .collect_view()
}

#[component]
pub fn Inspector(app: App) -> impl IntoView {
    let panel = NodeRef::<leptos::html::Aside>::new();
    crate::touch_slider::use_touch_sliders(panel, None);
    let keyword_input = RwSignal::new(String::new());
    // Merge to HDR: the selected raws (2–9), and how the last merge went.
    let hdr_status = RwSignal::new(None::<String>);
    let hdr_busy = RwSignal::new(false);
    let merge_hdr = move |_| {
        let ids: Vec<safelight_core::PhotoId> = app.selection.with_untracked(|s| {
            let mut v: Vec<_> = s.iter().copied().collect();
            v.sort_unstable();
            v
        });
        hdr_busy.set(true);
        hdr_status.set(Some(format!("Merging {} photos…", ids.len())));
        leptos::task::spawn_local(async move {
            let result = crate::api::request(safelight_protocol::Request::MergeHdr { ids }).await;
            let _ = hdr_busy.try_set(false);
            let _ = hdr_status.try_set(Some(match result {
                Ok(safelight_protocol::Response::HdrMerged { name, stops, .. }) => {
                    let stops: Vec<String> = stops.iter().map(|s| format!("{s:+.1}")).collect();
                    format!("Made {name} from {} EV.", stops.join(" / "))
                }
                Ok(_) => "Unexpected answer from the server.".into(),
                Err(e) => e,
            }));
        });
    };
    let hdr_count = move || app.selection.with(|s| s.len());
    // Busy here, or with work started elsewhere (another tab).
    let busy = Signal::derive(move || hdr_busy.get() || app.work.with(Option::is_some));
    // AI denoise: the selection (or the focused photo).
    let denoise_amount = RwSignal::new(50.0f32);
    let denoise = move |_| {
        let mut ids: Vec<safelight_core::PhotoId> = app
            .selection
            .with_untracked(|s| s.iter().copied().collect());
        if ids.is_empty()
            && let Some(item) = app.focused_item()
        {
            ids.push(item.id);
        }
        ids.sort_unstable();
        let amount = denoise_amount.get_untracked();
        hdr_busy.set(true);
        // The server reports progress (see `WorkStatus`).
        hdr_status.set(None);
        leptos::task::spawn_local(async move {
            let result =
                crate::api::request(safelight_protocol::Request::Denoise { ids, amount }).await;
            let _ = hdr_busy.try_set(false);
            let _ = hdr_status.try_set(Some(match result {
                Ok(safelight_protocol::Response::Denoised { names, .. }) => {
                    format!("Made {}.", names.join(", "))
                }
                Ok(_) => "Unexpected answer from the server.".into(),
                Err(e) => e,
            }));
        });
    };
    let stitch_pano = move |_| {
        let ids: Vec<safelight_core::PhotoId> = app.selection.with_untracked(|s| {
            let mut v: Vec<_> = s.iter().copied().collect();
            v.sort_unstable();
            v
        });
        hdr_busy.set(true);
        hdr_status.set(Some(format!("Stitching {} photos…", ids.len())));
        leptos::task::spawn_local(async move {
            let result = crate::api::request(safelight_protocol::Request::MergePano { ids }).await;
            let _ = hdr_busy.try_set(false);
            let _ = hdr_status.try_set(Some(match result {
                Ok(safelight_protocol::Response::Merged {
                    name,
                    width,
                    height,
                    ..
                }) => {
                    format!("Made {name} ({width} × {height}).")
                }
                Ok(_) => "Unexpected answer from the server.".into(),
                Err(e) => e,
            }));
        });
    };
    let collection_input = RwSignal::new(String::new());

    view! {
        <aside class="inspector" node_ref=panel>
            {move || {
                let Some(d) = app.detail.get() else {
                    return view! { <div class="muted">"No photo selected"</div> }.into_any();
                };
                let m = d.metadata.clone();
                let s = d.summary.clone();
                let exposure = [
                    m.focal_length_mm.map(|f| format!("{f:.0} mm")),
                    m.aperture.map(|a| format!("ƒ/{a:.1}")),
                    m.exposure_time.map(format_exposure_time),
                    m.iso.map(|i| format!("ISO {i}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("   ");
                let camera = [m.camera_make.clone(), m.camera_model.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                let dims = s.width.zip(s.height).map(|(w, h)| match m.duration {
                    Some(d) => format!("{w} × {h}  ·  {}", crate::grid::duration_label(d)),
                    None => format!("{w} × {h}  ({:.1} MP)", (w * h) as f64 / 1e6),
                });
                let rating = s.rating;
                let flag = s.flag;
                let label = s.color_label;
                view! {
                    <h2 class="file-name">{s.file_name.clone()}</h2>
                    <div class="when">{format_time(s.capture_time)}</div>

                    <div class="rating-row">
                        {(1..=5u8).map(|n| view! {
                            <button
                                class="star"
                                class:on=n <= rating
                                title=format!("{n} stars ({n})")
                                on:click=move |_| app.set_rating(if rating == n { 0 } else { n })
                            >"★"</button>
                        }).collect_view()}
                        <span class="spacer"></span>
                        <button class="flag-btn" class:on=flag == Flag::Pick title="Pick (P)"
                            on:click=move |_| app.set_flag(if flag == Flag::Pick { Flag::None } else { Flag::Pick })>"⚑"</button>
                        <button class="flag-btn reject" class:on=flag == Flag::Reject title="Reject (X)"
                            on:click=move |_| app.set_flag(if flag == Flag::Reject { Flag::None } else { Flag::Reject })>"✕"</button>
                    </div>
                    <div class="label-row">
                        {ColorLabel::ALL.into_iter().map(|l| view! {
                            <button
                                class=format!("label-btn {}", l.as_str())
                                class:on=label == Some(l)
                                title=l.as_str()
                                on:click=move |_| app.toggle_label(l)
                            ></button>
                        }).collect_view()}
                    </div>

                    <dl class="meta">
                        {(!camera.is_empty()).then(|| view! { <dt>"Camera"</dt><dd>{camera.clone()}</dd> })}
                        {m.lens.clone().map(|l| view! { <dt>"Lens"</dt><dd>{l}</dd> })}
                        {(!exposure.is_empty()).then(|| view! { <dt>"Exposure"</dt><dd>{exposure.clone()}</dd> })}
                        {m.exposure_bias.filter(|b| b.abs() > 0.01).map(|b| view! { <dt>"Comp."</dt><dd>{format!("{b:+.1} EV")}</dd> })}
                        {dims.map(|d| view! { <dt>"Size"</dt><dd>{d}</dd> })}
                        {m.gps_lat.zip(m.gps_lon).map(|(a, b)| view! { <dt>"GPS"</dt><dd>{format!("{a:.4}, {b:.4}")}</dd> })}
                        {d.caption.clone().map(|c| view! { <dt>"Caption"</dt><dd>{c}</dd> })}
                    </dl>

                    <h3>"Keywords"</h3>
                    <div class="chips">
                        {d.keywords.iter().map(|k| {
                            let k2 = k.clone();
                            view! {
                                <span class="chip">{k.clone()}
                                    <button title="Remove" on:click=move |_| app.untag(k2.clone())>"×"</button>
                                </span>
                            }
                        }).collect_view()}
                    </div>

                    <h3>"Collections"</h3>
                    <div class="chips">
                        {d.collections.iter().map(|c| view! { <span class="chip">{c.clone()}</span> }).collect_view()}
                    </div>

                    <h3>"Export"</h3>
                    <div class="export-row">
                        {if s.kind.is_video() {
                            view! {
                                <a class="export-btn" href=format!("/export/{}", s.id) download>"Original video"</a>
                            }.into_any()
                        } else {
                            view! {
                                <a class="export-btn" href=format!("/export/{}", s.id) download>"Full-size JPEG"</a>
                                <a class="export-btn" href=format!("/export/{}?size=2048", s.id) download>"2048 px"</a>
                                <a class="export-btn" href=format!("/export/{}?format=tiff", s.id) download title="16-bit TIFF">"TIFF"</a>
                            }.into_any()
                        }}
                    </div>

                    <Show when=move || s.kind.is_raw()>
                        <h3>"Enhance"</h3>
                        <div class="export-row">
                            <button class="export-btn" disabled=move || busy.get()
                                title="AI denoise into a new raw (DNG) beside this one"
                                on:click=denoise>"Denoise"</button>
                            <label class="denoise-amount" title="How much of the denoised result to use">
                                <input type="range" min="0" max="100" step="5"
                                    prop:value=move || denoise_amount.get().to_string()
                                    on:input=move |ev| {
                                        if let Ok(v) = event_target_value(&ev).parse::<f32>() { denoise_amount.set(v) }
                                    } />
                                <span>{move || format!("{:.0}", denoise_amount.get())}</span>
                            </label>
                        </div>
                    </Show>
                    <Show when=move || (2..=30).contains(&hdr_count())>
                        <h3>"Merge"</h3>
                        <div class="export-row">
                            <Show when=move || { hdr_count() <= 9 }>
                                <button class="export-btn" disabled=move || busy.get()
                                    title="Merge the selected exposures of one scene into an HDR raw (DNG) beside the middle one"
                                    on:click=merge_hdr>"HDR"</button>
                            </Show>
                            <button class="export-btn" disabled=move || busy.get()
                                title="Stitch the selected overlapping photos into a panorama raw (DNG)"
                                on:click=stitch_pano>"Panorama"</button>
                        </div>
                    </Show>
                    <WorkStatus app=app />
                    {move || hdr_status.get().map(|t| view! { <p class="dev-hint">{t}</p> })}

                    <h3>"Files"</h3>
                    <ul class="files">
                        {d.files.iter().map(|f| view! {
                            <li class:missing=f.missing title=f.path.clone()>
                                <span class="path">{file_label(&f.path, &app.agents.get_untracked().unwrap_or_default())}</span>
                                <span class="size">{format_bytes(f.size)}{f.missing.then_some(" · missing")}</span>
                            </li>
                        }).collect_view()}
                    </ul>
                }.into_any()
            }}
            <div class="quick-add">
                <input
                    placeholder="Add keyword (People/Charlotte)…"
                    prop:value=move || keyword_input.get()
                    on:input=move |ev| keyword_input.set(event_target_value(&ev))
                    on:keydown=move |ev| {
                        if ev.key() == "Enter" {
                            app.tag(keyword_input.get_untracked());
                            keyword_input.set(String::new());
                        }
                    }
                />
                <input
                    placeholder="Add to collection…"
                    prop:value=move || collection_input.get()
                    on:input=move |ev| collection_input.set(event_target_value(&ev))
                    on:keydown=move |ev| {
                        if ev.key() == "Enter" {
                            app.add_to_collection(collection_input.get_untracked());
                            collection_input.set(String::new());
                        }
                    }
                />
            </div>
        </aside>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_on_other_computers_say_which() {
        let agents = vec![safelight_protocol::AgentInfo {
            id: 3,
            name: "Studio PC".into(),
            platform: None,
            version: None,
            online: true,
            last_seen_at: None,
            shared: vec![],
        }];
        assert_eq!(root_label("/Users/me/Pictures", &agents), "Pictures");
        assert_eq!(
            root_label("agent:3:C:\\Users\\ana\\Photos", &agents),
            "Photos on Studio PC"
        );
        assert_eq!(
            root_label("agent:9:/home/x/Pics/", &agents),
            "Pics on Another computer"
        );
    }

    fn folder(rel: &str, n: u64) -> FolderInfo {
        FolderInfo {
            id: 0,
            root_id: 1,
            root_path: "/p/Pictures".into(),
            rel_path: rel.into(),
            photo_count: n,
        }
    }

    #[test]
    fn tree_synthesizes_parents_and_sums_counts() {
        let tree = folder_tree(&[
            folder("", 5),
            folder("2026/2026-04-25", 157),
            folder("2026/2026-05-03", 110),
            folder("2026-misc", 1),
            folder("LightCraft Library/thumbs/0a", 3),
        ]);
        let rows: Vec<(usize, &str, u64, bool)> = tree
            .iter()
            .map(|n| (n.depth, n.name.as_str(), n.count, n.has_children))
            .collect();
        assert_eq!(
            rows,
            [
                (0, "Pictures", 276, true),
                (1, "2026", 267, true),
                (2, "2026-04-25", 157, false),
                (2, "2026-05-03", 110, false),
                (1, "2026-misc", 1, false),
                (1, "LightCraft Library", 3, true),
                (2, "thumbs", 3, true),
                (3, "0a", 3, false),
            ]
        );
        assert_eq!(tree[2].path, "/p/Pictures/2026/2026-04-25");
    }
}

/// Long-running work on the server: what, how far, about how long is left, and a
/// way to stop it.
#[component]
pub fn WorkStatus(app: App) -> impl IntoView {
    let cancelling = RwSignal::new(false);
    Effect::new(move || {
        if app.work.with(Option::is_none) {
            cancelling.set(false);
        }
    });
    move || {
        app.work.get().map(|w| {
            let left = w.remaining_s.map(|s| match s {
                0..=4 => "almost done".to_owned(),
                5..=59 => format!("about {s} s left"),
                _ => format!("about {} min left", s.div_ceil(60)),
            });
            let percent = w.fraction.map(|f| format!("{:.0}%", f * 100.0));
            let detail = [percent, left].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            view! {
                <div class="work-status">
                    <div class="work-label">{w.label.clone()}</div>
                    <div class="work-row">
                        {match w.fraction {
                            Some(f) => view! { <progress max="1" value=f.to_string()></progress> }.into_any(),
                            None => view! { <progress></progress> }.into_any(),
                        }}
                        <Show when=move || w.cancellable>
                            <button class="export-btn" disabled=move || cancelling.get()
                                title="Stop; photos already finished are kept"
                                on:click=move |_| {
                                    cancelling.set(true);
                                    api::fire(Request::CancelWork);
                                }>"Cancel"</button>
                        </Show>
                    </div>
                    <div class="work-detail">
                        {move || if cancelling.get() { "Stopping…".to_owned() } else { detail.clone() }}
                    </div>
                </div>
            }
        })
    }
}

/// A browser and system, briefly, from a user agent.
/// Paired computers (`safelight agent`): which are connected, pairing a new one by the
/// code it shows, removing one.
#[component]
fn Computers(app: App) -> impl IntoView {
    app.load_agents();
    let code = RwSignal::new(String::new());
    let message = RwSignal::new(None::<(bool, String)>);
    let busy = RwSignal::new(false);
    let pair = move || {
        let typed = code.get_untracked();
        if typed.trim().is_empty() {
            return;
        }
        busy.set(true);
        leptos::task::spawn_local(async move {
            match api::request(Request::PairAgent { code: typed }).await {
                Ok(safelight_protocol::Response::AgentPaired { name, .. }) => {
                    let _ = code.try_set(String::new());
                    let _ = message.try_set(Some((false, format!("Paired {name}."))));
                }
                Ok(other) => {
                    let _ =
                        message.try_set(Some((true, format!("unexpected response: {other:?}"))));
                }
                Err(e) => {
                    let _ = message.try_set(Some((true, e)));
                }
            }
            let _ = busy.try_set(false);
            app.load_agents();
        });
    };
    let forget = move |id: i64, name: String| {
        let ok = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(&format!(
                    "Remove {name}? It's disconnected and has to be paired again to come back."
                ))
                .ok()
            })
            .unwrap_or(false);
        if ok {
            leptos::task::spawn_local(async move {
                let _ = api::request(Request::ForgetAgent { id }).await;
                app.load_agents();
            });
        }
    };
    let origin = web_sys::window()
        .and_then(|w| w.location().origin().ok())
        .unwrap_or_default();
    let editable = move || api::can_edit().get();
    view! {
        <section class="computers">
            <h3>"Computers"</h3>
            <ul class="device-list">
                {move || match app.agents.get() {
                    None => view! { <li class="muted">"Loading…"</li> }.into_any(),
                    Some(list) if list.is_empty() => view! {
                        <li class="muted">"None yet. Pair one to import from its cards, drives and folders."</li>
                    }.into_any(),
                    Some(list) => list.into_iter().map(|a| {
                        let state = if a.online {
                            "connected".to_owned()
                        } else {
                            a.last_seen_at.map_or("never connected".to_owned(), |t| format!("offline · seen {}", ago(t)))
                        };
                        let platform = a.platform.clone().map(|p| match p.as_str() {
                            "macos" => "Mac".to_owned(),
                            "windows" => "Windows".to_owned(),
                            "linux" => "Linux".to_owned(),
                            other => other.to_owned(),
                        });
                        let (id, name) = (a.id, a.name.clone());
                        view! {
                            <li>
                                <span class=if a.online { "dot online" } else { "dot" }></span>
                                <span class="device-name">{a.name.clone()}
                                    {platform.map(|p| view! { <span class="when">" · "{p}</span> })}
                                </span>
                                <span class="when">{state}</span>
                                <Show when=editable>
                                    {
                                        let name = name.clone();
                                        view! {
                                            <button class="export-btn" on:click=move |_| forget(id, name.clone())>"Remove"</button>
                                        }
                                    }
                                </Show>
                            </li>
                        }
                    }).collect_view().into_any(),
                }}
            </ul>
            <Show when=editable>
                <form class="pair-form" on:submit=move |ev| { ev.prevent_default(); pair(); }>
                    <input type="text" placeholder="Code, e.g. K7QM-X4PD" autocomplete="off" autocapitalize="characters"
                        spellcheck="false" prop:value=move || code.get()
                        on:input=move |ev| code.set(event_target_value(&ev)) />
                    <button type="submit" class="primary" disabled=move || busy.get() || code.with(|c| c.trim().is_empty())>
                        "Add a computer"
                    </button>
                </form>
                {move || message.get().map(|(error, text)| view! {
                    <p class=if error { "auth-error" } else { "muted pair-note" }>{text}</p>
                })}
                <p class="muted pair-note">
                    "On the other computer (Mac, Windows or Linux), run "
                    <code>{format!("safelight agent pair {origin}")}</code>
                    " and enter the code it shows. Not on your tailnet? Add "
                    <code>"--tailscale-key tskey-auth-…"</code>
                    " and it joins with a node of its own."
                </p>
            </Show>
        </section>
    }
}

fn describe_agent(agent: Option<&str>) -> String {
    let Some(a) = agent else {
        return "Unknown device".into();
    };
    if a == "Safelight desktop" {
        return a.into();
    }
    let browser = ["Edg/", "Firefox/", "Chrome/", "Safari/"]
        .iter()
        .find(|b| a.contains(**b))
        .map(|b| match *b {
            "Edg/" => "Edge",
            "Firefox/" => "Firefox",
            "Chrome/" => "Chrome",
            _ => "Safari",
        })
        .unwrap_or("Browser");
    let system = if a.contains("iPhone") {
        "iPhone"
    } else if a.contains("iPad") {
        "iPad"
    } else if a.contains("Android") {
        "Android"
    } else if a.contains("Mac OS") {
        "Mac"
    } else if a.contains("Windows") {
        "Windows"
    } else if a.contains("Linux") {
        "Linux"
    } else {
        "device"
    };
    format!("{browser} on {system}")
}

fn ago(unix: i64) -> String {
    let now = (js_sys::Date::now() / 1000.0) as i64;
    let s = (now - unix).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

/// Where this account is signed in, with sign-out buttons.
#[component]
pub fn DevicesDialog(app: App, open: RwSignal<bool>) -> impl IntoView {
    let list = RwSignal::new(None::<Vec<safelight_protocol::DeviceSession>>);
    let load = move || {
        leptos::task::spawn_local(async move {
            if let Ok(safelight_protocol::Response::Sessions(s)) =
                api::request(Request::Sessions).await
            {
                let _ = list.try_set(Some(s));
            }
        });
    };
    load();
    let sign_out = move |req: Request| {
        leptos::task::spawn_local(async move {
            let _ = api::request(req).await;
            load();
        });
    };
    view! {
        <div class="modal-backdrop" on:click=move |_| open.set(false)>
            <div class="modal devices" on:click=|ev| ev.stop_propagation()>
                <header>
                    <h2>"Signed in on"</h2>
                    <button class="close" on:click=move |_| open.set(false)>"✕"</button>
                </header>
                <ul class="device-list">
                    {move || list.get().map(|l| l.into_iter().map(|d| {
                        let key = d.key.clone();
                        view! {
                            <li>
                                <span class="device-name">{describe_agent(d.user_agent.as_deref())}</span>
                                <span class="when">{if d.current { "this device".to_owned() } else { ago(d.last_seen_at) }}</span>
                                <Show when=move || !d.current>
                                    {
                                        let key = key.clone();
                                        view! {
                                            <button class="export-btn" on:click=move |_| sign_out(Request::SignOutSession { key: key.clone() })>"Sign out"</button>
                                        }
                                    }
                                </Show>
                            </li>
                        }
                    }).collect_view())}
                </ul>
                <footer>
                    <button class="primary"
                        disabled=move || list.with(|l| l.as_ref().is_none_or(|l| l.len() < 2))
                        on:click=move |_| sign_out(Request::SignOutOthers)>"Sign out all other devices"</button>
                </footer>
                <Computers app=app />
            </div>
        </div>
    }
}
