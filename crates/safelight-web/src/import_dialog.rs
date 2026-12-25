//! Import dialog: pick a card or folder on the server (or on a paired computer), choose
//! the library, preview the plan (dry run), then import in the background.

use leptos::prelude::*;
use safelight_protocol::{DirListing, ImportPlan, Request, Response};

use crate::api;
use crate::state::App;

#[component]
pub fn ImportDialog(app: App) -> impl IntoView {
    let listing = RwSignal::new(None::<DirListing>);
    let plan = RwSignal::new(None::<ImportPlan>);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let convert = RwSignal::new(true);
    let destination = RwSignal::new(String::new());
    // Where to import from: this server (`None`) or a paired computer.
    let agent = RwSignal::new(None::<i64>);
    app.load_agents();

    let browse = move |path: Option<String>| {
        plan.set(None);
        error.set(None);
        let agent = agent.get_untracked();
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
    let run = move |dry_run: bool| {
        let Some(source) = source() else { return };
        let request = Request::Import {
            source,
            destination: destination.get_untracked(),
            convert_to_dng: convert.get_untracked(),
            dry_run,
            agent: agent.get_untracked(),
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
                {move || app.agents.with(|a| a.as_ref().is_some_and(|a| !a.is_empty())).then(|| view! {
                    <div class="import-source">
                        <label for="import-source">"From"</label>
                        <select id="import-source" on:change=move |ev| {
                            agent.set(event_target_value(&ev).parse::<i64>().ok());
                            listing.set(None);
                            browse(None);
                        }>
                            <option value="" selected=move || agent.get().is_none()>"This server"</option>
                            {move || app.agents.get().unwrap_or_default().into_iter().map(|a| {
                                let id = a.id;
                                let label = if a.online { a.name.clone() } else { format!("{} (offline)", a.name) };
                                view! {
                                    <option value=id.to_string() disabled=!a.online selected=move || agent.get() == Some(id)>{label}</option>
                                }
                            }).collect_view()}
                        </select>
                    </div>
                })}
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
                            {move || if agent.get().is_some() { "Cards & shared folders" } else { "Cards & libraries" }}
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
                        <ul class="sample">
                            {p.sample.iter().take(6).map(|(from, to)| view! {
                                <li><span class="from">{crate::util::base_name(from).to_owned()}</span>" → "{to.clone()}</li>
                            }).collect_view()}
                        </ul>
                        {(!p.failed.is_empty()).then(|| view! {
                            <div class="auth-error">{format!("{} file(s) can't be read", p.failed.len())}</div>
                        })}
                    </div>
                })}
                <div class="auth-error">{move || error.get()}</div>
                <footer>
                    <span class="muted-inline">
                        {move || listing.get().and_then(|l| l.path.map(|_| {
                            let here = if l.photo_count > 0 { format!("{} photos here. ", l.photo_count) } else { String::new() };
                            let from = if agent.get().is_some() { " Only photos your library doesn't have are copied over." } else { "" };
                            format!("{here}Imports this folder and everything inside it.{from}")
                        }))}
                    </span>
                    <button disabled=move || busy.get() || source().is_none() on:click=move |_| run(true)>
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
