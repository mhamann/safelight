//! Import dialog: photos on this device (uploaded), or a card or folder on the server or
//! a paired computer. What's there shows as soon as it's picked, with what the library
//! has already marked; Import then goes on in the background.

use leptos::html;
use leptos::prelude::*;
use safelight_core::MediaKind;
use safelight_protocol::{DirListing, FolderLook, Request, Response, SeenFile, source_picture_url};
use wasm_bindgen::JsCast;

use crate::api;
use crate::state::App;
use crate::upload::{FileState, Stage, Tile, Uploads, megabytes};

/// Where photos come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum From {
    Server,
    /// A paired computer.
    Agent(i64),
    /// Files chosen in this browser, uploaded.
    Device,
}

/// What a raw/photo/video picker should offer (originals, not just "images").
const ACCEPT: &str =
    "image/*,video/*,.heic,.heif,.dng,.cr2,.cr3,.nef,.nrw,.arw,.raf,.orf,.rw2,.pef,.srw,.3fr,.iiq";

/// Tiles added at a time, as they're scrolled to.
const MORE: usize = 200;

fn photos(n: usize) -> String {
    match n {
        1 => "1 photo".into(),
        n => format!("{n} photos"),
    }
}

#[component]
pub fn ImportDialog(app: App) -> impl IntoView {
    let listing = RwSignal::new(None::<DirListing>);
    // What's in the folder listed (and those inside it), once looked at.
    let look = RwSignal::new(None::<FolderLook>);
    let looking = RwSignal::new(false);
    // The card being browsed, if it's one.
    let card = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let starting = RwSignal::new(false);
    let up = app.uploads;
    let Uploads {
        destination,
        convert,
        ..
    } = up;
    // On a phone or tablet, what's on it is what there is to import, mostly.
    let device_first = app.form.get_untracked().touch || untrack(|| up.begun());
    let from = RwSignal::new(if device_first {
        From::Device
    } else {
        From::Server
    });
    let on_device = move || from.get() == From::Device;
    let agent = move || match from.get() {
        From::Agent(id) => Some(id),
        _ => None,
    };
    app.load_agents();
    // Answers for a folder that was left meanwhile are dropped.
    let visit = StoredValue::new(0u32);

    let look_into = move |path: String| {
        let ticket = visit.get_value();
        let agent = untrack(agent);
        looking.set(true);
        leptos::task::spawn_local(async move {
            let answer = api::request(Request::LookInto { path, agent }).await;
            if visit.try_get_value() != Some(ticket) {
                return;
            }
            looking.set(false);
            match answer {
                Ok(Response::Look(l)) => look.set(Some(l)),
                Ok(other) => error.set(Some(format!("unexpected response: {other:?}"))),
                Err(e) => error.set(Some(e)),
            }
        });
    };
    let browse = move |path: Option<String>| {
        visit.update_value(|v| *v = v.wrapping_add(1));
        let ticket = visit.get_value();
        look.set(None);
        looking.set(false);
        error.set(None);
        if untrack(on_device) {
            return;
        }
        let agent = untrack(agent);
        leptos::task::spawn_local(async move {
            let answer = api::request(Request::Browse { path, agent }).await;
            if visit.try_get_value() != Some(ticket) {
                return;
            }
            match answer {
                Ok(Response::Directory(d)) => {
                    // Photos right here, or a card: show them. (Elsewhere the folders
                    // inside could be anything, a whole disk even: only when asked.)
                    let on_card = |p: &String| {
                        card.with_untracked(|c| c.as_ref().is_some_and(|c| p.starts_with(c)))
                    };
                    let show = d.path.clone().filter(|p| d.photo_count > 0 || on_card(p));
                    listing.set(Some(d));
                    if let Some(path) = show {
                        look_into(path);
                    }
                }
                Ok(other) => error.set(Some(format!("unexpected response: {other:?}"))),
                Err(e) => error.set(Some(e)),
            }
        });
    };
    browse(None);

    // Default destination: the first library root.
    Effect::new(move |_| {
        if destination.get_untracked().is_empty()
            && let Some(root) = app
                .sidebar
                .with(|s| s.as_ref().and_then(|s| s.roots.first().cloned()))
        {
            destination.set(root);
        }
    });

    let source = move || listing.with(|l| l.as_ref().and_then(|l| l.path.clone()));

    // Closing lets an upload that's begun go on, and drops photos only picked.
    let close = move || {
        if up.undecided() {
            up.clear();
        }
        app.import_open.set(false);
    };

    let import = move || {
        if untrack(on_device) {
            up.start(app);
            app.import_open.set(false);
            return;
        }
        let Some(source) = untrack(source) else {
            return;
        };
        let request = Request::Import {
            source,
            destination: destination.get_untracked(),
            convert_to_dng: convert.get_untracked(),
            agent: untrack(agent),
        };
        starting.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            let answer = api::request(request).await;
            let _ = starting.try_set(false);
            match answer {
                Ok(_) => {
                    app.scan_status.set(Some("Import started…".into()));
                    app.import_open.set(false);
                }
                Err(e) => {
                    let _ = error.try_set(Some(e));
                }
            }
        });
    };

    // How many Import would bring in, so far as is known.
    let to_import = move || {
        if on_device() {
            up.count(|s| {
                matches!(
                    s,
                    FileState::New | FileState::Waiting | FileState::Failed(_)
                )
            })
        } else {
            look.with(|l| {
                l.as_ref()
                    .map_or(0, |l| l.files.iter().filter(|f| f.new).count())
            })
        }
    };
    let picked = move || !up.tiles.with(Vec::is_empty);
    let stopped = move || {
        up.stage.with(|s| match s {
            Stage::Stopped(e) => Some(e.clone()),
            _ => None,
        })
    };
    let sending = move || up.stage.with(|s| *s == Stage::Sending);

    let choose = move |label: &'static str| {
        view! {
            <label class="choose" class:off=move || up.begun()>
                <input type="file" multiple accept=ACCEPT disabled=move || up.begun()
                    on:change=move |ev| {
                        let Some(input) = ev.target().and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok()) else { return };
                        let files: Vec<web_sys::File> = input
                            .files()
                            .map(|l| (0..l.length()).filter_map(|i| l.get(i)).collect())
                            .unwrap_or_default();
                        // (So that picking the same ones again counts as a change.)
                        input.set_value("");
                        up.choose(files);
                    } />
                <span>{label}</span>
            </label>
        }
    };
    // What the photos picked come to.
    let device_summary = move || {
        if up.begun() {
            return format!("Uploading {}", up.progress());
        }
        let have = up.count(|s| *s == FileState::Have);
        let other = up.count(|s| *s == FileState::Other);
        let waiting = up.count(|s| *s == FileState::Waiting);
        let mut text = if waiting > 0 {
            let all = up.tiles.with(Vec::len);
            format!("Looking at {} of {all}…", all - waiting)
        } else {
            format!("{} new", up.count(FileState::is_wanted))
        };
        if have > 0 {
            text.push_str(&format!(" · {have} already in your library"));
        }
        if other > 0 {
            text.push_str(&format!(" · {other} not a photo or video"));
        }
        text
    };

    view! {
        // (A tap beside the box is easily made by accident: not with photos picked.)
        <div class="modal-backdrop" on:click=move |_| if !up.undecided() { close() }>
            <div class="modal import" on:click=|ev| ev.stop_propagation()>
                <header>
                    <h2>"Import photos"</h2>
                    <button class="close" title="Close" on:click=move |_| close()>"×"</button>
                </header>
                <div class="import-source">
                    <label for="import-source">"From"</label>
                    <select id="import-source" disabled=move || starting.get() || up.begun() on:change=move |ev| {
                        let value = event_target_value(&ev);
                        if up.undecided() {
                            up.clear();
                        }
                        from.set(match value.as_str() {
                            "device" => From::Device,
                            v => v.parse::<i64>().map(From::Agent).unwrap_or(From::Server),
                        });
                        card.set(None);
                        listing.set(None);
                        browse(None);
                    }>
                        <option value="device" selected=on_device>"This device"</option>
                        <option value="" selected=move || from.get() == From::Server>"The server"</option>
                        {move || app.agents.get().unwrap_or_default().into_iter().map(|a| {
                            let id = a.id;
                            let label = if a.online { a.name.clone() } else { format!("{} (offline)", a.name) };
                            view! {
                                <option value=id.to_string() disabled=!a.online selected=move || from.get() == From::Agent(id)>{label}</option>
                            }
                        }).collect_view()}
                    </select>
                </div>
                <div class="import-body">
                    <Show when=move || on_device() && !picked()>
                        <div class="device-pick">
                            {choose("Choose photos and videos…")}
                            <p class="muted-inline">"From your camera roll, a card, or a camera plugged in. You'll see which are new before anything is uploaded."</p>
                        </div>
                    </Show>
                    <Show when=move || on_device() && picked()>
                        <div class="look-summary">
                            <span>{device_summary}</span>
                            <Show when=move || !up.begun()>{choose("Choose others…")}</Show>
                        </div>
                        <DeviceTiles up=up />
                    </Show>
                    <Show when=move || !on_device()>
                        <div class="browser">
                            <div class="crumbs">
                                <button
                                    disabled=move || listing.with(|l| l.as_ref().is_none_or(|l| l.path.is_none()))
                                    title="The folder this is in"
                                    on:click=move |_| {
                                        let parent = listing.with_untracked(|l| l.as_ref().and_then(|l| l.parent.clone()));
                                        browse(parent)
                                    }
                                >"↑"</button>
                                <button on:click=move |_| { card.set(None); browse(None) }>
                                    {move || if agent().is_some() { "Cards & shared folders" } else { "Cards & libraries" }}
                                </button>
                                <span class="path">{move || source().unwrap_or_default()}</span>
                            </div>
                            <ul class="dir-list" class:short=move || source().is_some()>
                                {move || listing.get().map(|l| {
                                    if l.entries.is_empty() {
                                        return view! { <li class="muted">"No folders inside"</li> }.into_any();
                                    }
                                    l.entries.into_iter().map(|e| {
                                        let (path, is_card) = (e.path.clone(), e.is_card);
                                        view! {
                                            <li class="dir" on:click=move |_| {
                                                if is_card {
                                                    card.set(Some(path.clone()));
                                                }
                                                browse(Some(path.clone()))
                                            }>
                                                <span class="icon">{if e.is_card { "📷" } else if e.is_library { "🗂" } else { "📁" }}</span>
                                                <span class="name">{e.name.clone()}</span>
                                                {e.is_card.then(|| view! { <span class="tag">"card"</span> })}
                                            </li>
                                        }
                                    }).collect_view().into_any()
                                })}
                            </ul>
                        </div>
                        <Show when=move || source().is_some()>
                            <div class="look-summary">
                                {move || if looking.get() {
                                    view! { <span>"Looking at the photos here…"</span> }.into_any()
                                } else if let Some(l) = look.get() {
                                    view! { <span>{folder_summary(&l)}</span> }.into_any()
                                } else if error.with(Option::is_none) {
                                    view! {
                                        <span>"No photos right here."</span>
                                        <button on:click=move |_| if let Some(p) = source() { look_into(p) }>"Look in the folders inside"</button>
                                    }.into_any()
                                } else {
                                    ().into_any()
                                }}
                            </div>
                            {move || look.get().map(|l| view! {
                                <FolderTiles look=l folder=untrack(source).unwrap_or_default() agent=untrack(agent) />
                            })}
                        </Show>
                    </Show>
                </div>
                <div class="import-options">
                    <label>
                        "Into "
                        <select disabled=move || up.begun() on:change=move |ev| destination.set(event_target_value(&ev))>
                            {move || app.sidebar.get().map(|s| s.roots.into_iter().map(|r| {
                                let selected = r == destination.get_untracked();
                                view! { <option value=r.clone() selected=selected>{r.clone()}</option> }
                            }).collect_view())}
                        </select>
                        " / YYYY / YYYY-MM-DD"
                    </label>
                    <label class="check">
                        <input type="checkbox" prop:checked=move || convert.get() disabled=move || up.begun()
                            on:change=move |ev| convert.set(event_target_checked(&ev)) />
                        " Convert raw files (CR3, NEF, ARW…) to DNG"
                    </label>
                </div>
                <Show when=move || on_device() && stopped().is_some()>
                    <div class="auth-error">{move || format!("{}. What arrived is in the library.", stopped().unwrap_or_default().trim_end_matches('.'))}</div>
                </Show>
                <div class="auth-error">{move || error.get()}</div>
                <footer>
                    <span class="muted-inline">
                        {move || (on_device() && up.begun()).then_some(
                            "Photos show up in the library as they arrive. You can close this and do other things, but keep Safelight open and on screen.",
                        )}
                    </span>
                    <Show when=move || agent().is_some() && source().is_some()>
                        <button
                            title="Catalog these photos where they are on that computer: previews and metadata come over, the files stay. It's rescanned whenever the computer connects."
                            disabled=move || starting.get()
                            on:click=move |_| {
                                let (Some(id), Some(path)) = (agent(), source()) else { return };
                                starting.set(true);
                                error.set(None);
                                leptos::task::spawn_local(async move {
                                    match api::request(Request::AddAgentFolder { agent: id, path }).await {
                                        Ok(_) => {
                                            app.scan_status.set(Some("Adding the folder…".into()));
                                            app.import_open.set(false);
                                        }
                                        Err(e) => { let _ = error.try_set(Some(e)); }
                                    }
                                    let _ = starting.try_set(false);
                                });
                            }
                        >"Add without copying"</button>
                    </Show>
                    <Show when=move || on_device() && up.begun()>
                        <button on:click=move |_| { up.stop(app); app.import_open.set(false); }>"Stop"</button>
                    </Show>
                    <Show when=move || on_device() && sending() fallback=move || view! {
                        <button class="primary"
                            disabled=move || starting.get() || (to_import() == 0 && !(on_device() && up.begun()))
                            on:click=move |_| import()
                        >
                            {move || match to_import() {
                                _ if on_device() && up.begun() => "Continue".to_owned(),
                                0 if on_device() && picked() || look.with(Option::is_some) => "Nothing new to import".to_owned(),
                                0 => "Import".to_owned(),
                                n => format!("Import {}", photos(n)),
                            }}
                        </button>
                    }>
                        <button class="primary" on:click=move |_| close()>"Continue in the background"</button>
                    </Show>
                </footer>
            </div>
        </div>
    }
}

fn folder_summary(l: &FolderLook) -> String {
    let new = l.files.iter().filter(|f| f.new).count();
    let have = l.files.len() - new;
    if l.files.is_empty() && l.failed.is_empty() {
        return "No photos here.".into();
    }
    let mut text = {
        let bytes: f64 = l
            .files
            .iter()
            .filter(|f| f.new)
            .map(|f| f.size as f64)
            .sum();
        match new {
            0 => "Nothing new".to_owned(),
            n => format!("{n} new ({})", megabytes(bytes)),
        }
    };
    if have > 0 {
        text.push_str(&format!(" · {have} already in your library"));
    }
    if !l.failed.is_empty() {
        text.push_str(&format!(" · {} can't be read", l.failed.len()));
    }
    text
}

/// A scrolling box of tiles that makes more of them (`shown`) near its end, and says
/// which is the first in view.
#[component]
fn Tiles(
    shown: RwSignal<usize>,
    first_in_view: impl Fn(usize) + 'static,
    children: Children,
) -> impl IntoView {
    let node = NodeRef::<html::Div>::new();
    view! {
        <div class="tiles" node_ref=node on:scroll=move |_| {
            let Some(el) = node.get_untracked() else { return };
            let (top, height) = (el.scroll_top(), el.client_height());
            if top + 2 * height > el.scroll_height() {
                shown.update(|n| *n += MORE);
            }
            if let Some(tile) = el.first_element_child().and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok()) {
                let (w, h) = (tile.offset_width().max(1), tile.offset_height().max(1));
                let columns = (el.client_width() / w).max(1);
                first_in_view((top / h * columns) as usize);
            }
        }>{children()}</div>
    }
}

/// The files picked on this device.
#[component]
fn DeviceTiles(up: Uploads) -> impl IntoView {
    let shown = RwSignal::new(MORE);
    view! {
        <Tiles shown=shown first_in_view=move |i| up.look_from(i)>
            <For
                each=move || up.tiles.with(|t| t.iter().take(shown.get()).cloned().collect::<Vec<_>>())
                key=|t| (t.index, t.name.clone(), t.size as u64)
                children=|tile: Tile| {
                    let Tile { name, video, state, picture, .. } = tile;
                    let (s, title) = (state.clone(), name.clone());
                    let class = move || s.with(|s| match s {
                        FileState::Waiting => "tile",
                        FileState::New => "tile new",
                        FileState::Have => "tile have",
                        FileState::Other => "tile other",
                        FileState::Sending => "tile new sending",
                        FileState::Sent => "tile sent",
                        FileState::Failed(_) => "tile failed",
                    });
                    let s = state.clone();
                    let title = move || s.with(|s| match s {
                        FileState::Have => format!("{title}: already in your library"),
                        FileState::Failed(e) => format!("{title}: {e}"),
                        _ => title.clone(),
                    });
                    view! {
                        <div class=class title=title>
                            {move || picture.get().map(|src| view! { <img src=src alt="" /> })}
                            <span class="tile-name">{video.then_some("▶ ")}{name}</span>
                            <TileMark state=Signal::derive(move || state.get()) />
                        </div>
                    }
                }
            />
        </Tiles>
    }
}

#[component]
fn TileMark(state: Signal<FileState>) -> impl IntoView {
    move || {
        let mark = match state.get() {
            FileState::Have | FileState::Sent => "✓",
            FileState::Sending => "↑",
            FileState::Failed(_) => "!",
            _ => return None,
        };
        Some(view! { <i class="tile-mark">{mark}</i> })
    }
}

/// The photos in a folder on the server or a computer.
#[component]
fn FolderTiles(look: FolderLook, folder: String, agent: Option<i64>) -> impl IntoView {
    let shown = RwSignal::new(MORE);
    // What would come in first.
    let mut files = look.files;
    files.sort_by_key(|f| !f.new);
    let files = StoredValue::new(files);
    let folder = StoredValue::new(folder);
    view! {
        <Tiles shown=shown first_in_view=|_| {}>
            <For
                each=move || files.with_value(|f| f.iter().take(shown.get()).cloned().collect::<Vec<_>>())
                key=|f| f.path.clone()
                children=move |f: SeenFile| {
                    let name = crate::util::base_name(&f.path).to_owned();
                    let video = name
                        .rsplit_once('.')
                        .and_then(|(_, x)| MediaKind::from_extension(x))
                        .is_some_and(MediaKind::is_video);
                    let src = folder.with_value(|d| source_picture_url(d, &f.path, agent));
                    // (Loaded as it's scrolled to; without a picture, its name stays.)
                    let missing = RwSignal::new(false);
                    view! {
                        <div class=if f.new { "tile new" } else { "tile have" } title=f.path.clone()>
                            <Show when=move || !video && !missing.get()>
                                <img src=src.clone() alt="" loading="lazy" on:error=move |_| missing.set(true) />
                            </Show>
                            <span class="tile-name">{video.then_some("▶ ")}{name}</span>
                            {(!f.new).then(|| view! { <i class="tile-mark">"✓"</i> })}
                        </div>
                    }
                }
            />
        </Tiles>
    }
}
