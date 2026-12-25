//! Import dialog: pick a card or folder on the server (or on a paired computer), or
//! photos on this device to upload; choose the library, preview the plan (dry run),
//! then import in the background.

use leptos::prelude::*;
use safelight_protocol::{DirListing, ImportPlan, Request, Response};
use wasm_bindgen::JsCast;

use crate::api;
use crate::state::App;
use crate::upload;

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

#[component]
pub fn ImportDialog(app: App) -> impl IntoView {
    let listing = RwSignal::new(None::<DirListing>);
    let plan = RwSignal::new(None::<ImportPlan>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let convert = RwSignal::new(true);
    let destination = RwSignal::new(String::new());
    let from = RwSignal::new(From::Server);
    let agent = move || match from.get() {
        From::Agent(id) => Some(id),
        _ => None,
    };
    app.load_agents();
    // Uploading from this device: the chosen files, the server's plan (job, wanted
    // indices), what's happening, and a request to stop.
    let chosen = StoredValue::new_local(Vec::<web_sys::File>::new());
    let chosen_summary = RwSignal::new(None::<(usize, u64)>);
    let job = RwSignal::new(None::<(String, Vec<u32>)>);
    let activity = RwSignal::new(None::<String>);
    let stop = RwSignal::new(false);

    let browse = move |path: Option<String>| {
        plan.set(None);
        error.set(None);
        let agent = match from.get_untracked() {
            From::Agent(id) => Some(id),
            From::Device => return,
            From::Server => None,
        };
        leptos::task::spawn_local(async move {
            match api::request(Request::Browse { path, agent }).await {
                Ok(Response::Directory(d)) => listing.set(Some(d)),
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

    // This device: hash the chosen files and ask the server which it lacks.
    let plan_upload = move || {
        let files = chosen.get_value();
        if files.is_empty() {
            return;
        }
        busy.set(true);
        error.set(None);
        plan.set(None);
        job.set(None);
        let (destination, convert_to_dng) = (destination.get_untracked(), convert.get_untracked());
        leptos::task::spawn_local(async move {
            let total: u64 = files.iter().map(|f| f.size() as u64).sum();
            let read = std::cell::Cell::new(0u64);
            let mut described = Vec::new();
            for (i, f) in files.iter().enumerate() {
                let progress = |bytes: u64| {
                    read.set(read.get() + bytes);
                    let _ = activity.try_set(Some(format!(
                        "Reading {} of {} ({} of {})",
                        i + 1,
                        files.len(),
                        upload::megabytes(read.get()),
                        upload::megabytes(total)
                    )));
                };
                match upload::describe(f, &progress).await {
                    Ok(d) => described.push(d),
                    Err(e) => {
                        let _ = error.try_set(Some(format!("{}: {e}", f.name())));
                        let _ = busy.try_set(false);
                        let _ = activity.try_set(None);
                        return;
                    }
                }
            }
            let _ = activity.try_set(None);
            let request = Request::PlanUpload {
                files: described,
                destination,
                convert_to_dng,
            };
            match api::request(request).await {
                Ok(Response::UploadPlan {
                    job: id,
                    wanted,
                    already_in_library,
                    skipped,
                }) => {
                    let _ = plan.try_set(Some(ImportPlan {
                        found: files.len() as u64,
                        to_import: wanted.len() as u64,
                        to_convert: 0,
                        already_in_library,
                        sample: Vec::new(),
                        failed: (0..skipped)
                            .map(|_| (String::new(), "not a photo or video".into()))
                            .collect(),
                    }));
                    let _ = job.try_set(Some((id, wanted)));
                }
                Ok(other) => {
                    let _ = error.try_set(Some(format!("unexpected response: {other:?}")));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e));
                }
            }
            let _ = busy.try_set(false);
        });
    };

    // This device: send the wanted files (resuming any begun), then import them.
    let send_upload = move || {
        let Some((id, wanted)) = job.get_untracked() else {
            return;
        };
        let files = chosen.get_value();
        busy.set(true);
        error.set(None);
        stop.set(false);
        leptos::task::spawn_local(async move {
            let total: u64 = wanted
                .iter()
                .map(|&i| files[i as usize].size() as u64)
                .sum();
            let sent = std::cell::Cell::new(0u64);
            for (k, &i) in wanted.iter().enumerate() {
                if stop.try_get_untracked().unwrap_or(true) {
                    let _ = api::request(Request::CancelUpload { job: id.clone() }).await;
                    let _ = activity.try_set(None);
                    let _ = busy.try_set(false);
                    let _ = job.try_set(None);
                    let _ = plan.try_set(None);
                    return;
                }
                let progress = |bytes: u64| {
                    sent.set(sent.get() + bytes);
                    let _ = activity.try_set(Some(format!(
                        "Uploading {} of {} ({} of {})",
                        k + 1,
                        wanted.len(),
                        upload::megabytes(sent.get()),
                        upload::megabytes(total)
                    )));
                };
                if let Err(e) = upload::send(&id, i, &files[i as usize], &progress).await {
                    // Import again to resume; what arrived is kept.
                    let _ = error.try_set(Some(format!("{e}. Press Import to try again.")));
                    let _ = activity.try_set(None);
                    let _ = busy.try_set(false);
                    return;
                }
            }
            let _ = activity.try_set(Some("Importing…".into()));
            match api::request(Request::FinishUpload { job: id }).await {
                Ok(Response::ImportStarted) => {
                    app.scan_status.set(Some("Import started…".into()));
                    app.import_open.set(false);
                }
                Ok(other) => {
                    let _ = error.try_set(Some(format!("unexpected response: {other:?}")));
                }
                Err(e) => {
                    let _ = error.try_set(Some(e));
                }
            }
            let _ = activity.try_set(None);
            let _ = busy.try_set(false);
        });
    };

    let run = move |dry_run: bool| {
        if from.get_untracked() == From::Device {
            if dry_run {
                plan_upload();
            } else {
                send_upload();
            }
            return;
        }
        let Some(source) = source() else { return };
        let request = Request::Import {
            source,
            destination: destination.get_untracked(),
            convert_to_dng: convert.get_untracked(),
            dry_run,
            agent: agent(),
        };
        busy.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            match api::request(request).await {
                Ok(Response::ImportPlan(p)) => plan.set(Some(p)),
                Ok(Response::ImportStarted) => {
                    app.scan_status.set(Some("Import started…".into()));
                    app.import_open.set(false);
                }
                Ok(other) => error.set(Some(format!("unexpected response: {other:?}"))),
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
        });
    };

    view! {
        <div class="modal-backdrop" on:click=move |_| app.import_open.set(false)>
            <div class="modal import" on:click=|ev| ev.stop_propagation()>
                <header>
                    <h2>"Import photos"</h2>
                    <button class="close" title="Close" on:click=move |_| app.import_open.set(false)>"×"</button>
                </header>
                <div class="import-source">
                    <label for="import-source">"From"</label>
                    <select id="import-source" disabled=move || busy.get() on:change=move |ev| {
                        let value = event_target_value(&ev);
                        from.set(match value.as_str() {
                            "device" => From::Device,
                            v => v.parse::<i64>().map(From::Agent).unwrap_or(From::Server),
                        });
                        listing.set(None);
                        plan.set(None);
                        job.set(None);
                        error.set(None);
                        browse(None);
                    }>
                        <option value="" selected=move || from.get() == From::Server>"This server"</option>
                        {move || app.agents.get().unwrap_or_default().into_iter().map(|a| {
                            let id = a.id;
                            let label = if a.online { a.name.clone() } else { format!("{} (offline)", a.name) };
                            view! {
                                <option value=id.to_string() disabled=!a.online selected=move || from.get() == From::Agent(id)>{label}</option>
                            }
                        }).collect_view()}
                        <option value="device" selected=move || from.get() == From::Device>"This device (upload)"</option>
                    </select>
                </div>
                <Show when=move || from.get() == From::Device>
                    <div class="browser device-pick">
                        <label class="choose">
                            <input type="file" multiple accept=ACCEPT disabled=move || busy.get()
                                on:change=move |ev| {
                                    let Some(input) = ev.target().and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok()) else { return };
                                    let files: Vec<web_sys::File> = input
                                        .files()
                                        .map(|l| (0..l.length()).filter_map(|i| l.get(i)).collect())
                                        .unwrap_or_default();
                                    chosen_summary.set(Some((files.len(), files.iter().map(|f| f.size() as u64).sum())));
                                    chosen.set_value(files);
                                    plan_upload();
                                } />
                            <span class="primary-ish">"Choose photos and videos…"</span>
                        </label>
                        <p class="muted-inline">
                            {move || match chosen_summary.get() {
                                Some((n, bytes)) => format!("{n} chosen ({}). Only those your library doesn't have are uploaded.", upload::megabytes(bytes)),
                                None => "From your camera roll or files. Only photos your library doesn't have are uploaded.".to_owned(),
                            }}
                        </p>
                    </div>
                </Show>
                <Show when=move || from.get() != From::Device>
                <div class="browser">
                    <div class="crumbs">
                        <button
                            disabled=move || listing.with(|l| l.as_ref().is_none_or(|l| l.path.is_none()))
                            on:click=move |_| {
                                let parent = listing.with_untracked(|l| l.as_ref().and_then(|l| l.parent.clone()));
                                browse(parent)
                            }
                        >"↑"</button>
                        <button on:click=move |_| browse(None)>
                            {move || if agent().is_some() { "Cards & shared folders" } else { "Cards & libraries" }}
                        </button>
                        <span class="path">{move || source().unwrap_or_default()}</span>
                    </div>
                    <ul class="dir-list">
                        {move || listing.get().map(|l| {
                            if l.entries.is_empty() {
                                return view! { <li class="muted">"No subfolders"</li> }.into_any();
                            }
                            l.entries.into_iter().map(|e| {
                                let path = e.path.clone();
                                view! {
                                    <li class="dir" on:click=move |_| browse(Some(path.clone()))>
                                        <span class="icon">{if e.is_card { "📷" } else if e.is_library { "🗂" } else { "📁" }}</span>
                                        <span class="name">{e.name.clone()}</span>
                                        {e.is_card.then(|| view! { <span class="tag">"card"</span> })}
                                    </li>
                                }
                            }).collect_view().into_any()
                        })}
                    </ul>
                </div>
                </Show>
                <div class="import-options">
                    <label>
                        "Into "
                        <select on:change=move |ev| destination.set(event_target_value(&ev))>
                            {move || app.sidebar.get().map(|s| s.roots.into_iter().map(|r| {
                                let selected = r == destination.get_untracked();
                                view! { <option value=r.clone() selected=selected>{r.clone()}</option> }
                            }).collect_view())}
                        </select>
                        " / YYYY / YYYY-MM-DD"
                    </label>
                    <label class="check">
                        <input type="checkbox" prop:checked=move || convert.get()
                            on:change=move |ev| convert.set(event_target_checked(&ev)) />
                        " Convert raw files (CR3, NEF, ARW…) to DNG"
                    </label>
                </div>
                {move || plan.get().map(|p| view! {
                    <div class="plan">
                        <strong>{format!("{} new photo{}", p.to_import, if p.to_import == 1 { "" } else { "s" })}</strong>
                        {(p.to_convert > 0).then(|| format!(" ({} converted to DNG)", p.to_convert))}
                        {format!(" · {} already in your library · {} files on source", p.already_in_library, p.found)}
                        {(from.get_untracked() == From::Device && !p.failed.is_empty()).then(|| format!(" · {} skipped (not photos or videos)", p.failed.len()))}
                        <ul class="sample">
                            {p.sample.iter().take(6).map(|(from, to)| view! {
                                <li><span class="from">{crate::util::base_name(from).to_owned()}</span>" → "{to.clone()}</li>
                            }).collect_view()}
                        </ul>
                        {(!p.failed.is_empty() && from.get_untracked() != From::Device).then(|| view! {
                            <div class="auth-error">{format!("{} file(s) can't be read", p.failed.len())}</div>
                        })}
                    </div>
                })}
                {move || activity.get().map(|a| view! { <div class="plan activity">{a}</div> })}
                <div class="auth-error">{move || error.get()}</div>
                <footer>
                    <span class="muted-inline">
                        {move || listing.get().and_then(|l| l.path.map(|_| {
                            let here = if l.photo_count > 0 { format!("{} photos here. ", l.photo_count) } else { String::new() };
                            let note = if agent().is_some() { " Only photos your library doesn't have are copied over." } else { "" };
                            format!("{here}Imports this folder and everything inside it.{note}")
                        }))}
                    </span>
                    <Show when=move || agent().is_some() && source().is_some()>
                        <button
                            title="Catalog these photos where they are on that computer: previews and metadata come over, the files stay. It's rescanned whenever the computer connects."
                            disabled=move || busy.get()
                            on:click=move |_| {
                                let (Some(id), Some(path)) = (agent(), source()) else { return };
                                busy.set(true);
                                error.set(None);
                                leptos::task::spawn_local(async move {
                                    match api::request(Request::AddAgentFolder { agent: id, path }).await {
                                        Ok(_) => {
                                            app.scan_status.set(Some("Adding the folder…".into()));
                                            app.import_open.set(false);
                                        }
                                        Err(e) => { let _ = error.try_set(Some(e)); }
                                    }
                                    let _ = busy.try_set(false);
                                });
                            }
                        >"Add without copying"</button>
                    </Show>
                    <Show when=move || from.get() == From::Device && busy.get() && job.with(Option::is_some)>
                        <button on:click=move |_| stop.set(true)>"Stop"</button>
                    </Show>
                    <button
                        disabled=move || busy.get() || if from.get() == From::Device { chosen_summary.get().is_none() } else { source().is_none() }
                        on:click=move |_| run(true)
                    >
                        {move || if busy.get() { "Checking…" } else { "Preview" }}
                    </button>
                    <button
                        class="primary"
                        disabled=move || busy.get() || plan.with(|p| p.as_ref().is_none_or(|p| p.to_import == 0))
                        on:click=move |_| run(false)
                    >
                        {move || plan.with(|p| match p {
                            Some(p) if p.to_import > 0 => format!("Import {} photos", p.to_import),
                            Some(_) => "Nothing new to import".to_owned(),
                            None => "Import".to_owned(),
                        })}
                    </button>
                </footer>
            </div>
        </div>
    }
}
