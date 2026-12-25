//! Develop side panels: history and snapshots, presets, and the setting-group picker
//! used to save presets and sync settings to other photos.

use leptos::prelude::*;
use safelight_core::PhotoId;
use safelight_protocol::{
    DevelopSettings, HistoryItem, PresetInfo, Request, Response, SettingGroups, SnapshotInfo,
};

use crate::api;
use crate::state::App;

/// "3:42 PM" today, "Dec 21" otherwise, in the browser's time zone.
fn short_time(rfc3339: &str) -> String {
    let d = js_sys::Date::new(&rfc3339.into());
    if d.get_time().is_nan() {
        return String::new();
    }
    let today = js_sys::Date::new_0();
    if d.get_full_year() == today.get_full_year()
        && d.get_month() == today.get_month()
        && d.get_date() == today.get_date()
    {
        let (h, m) = (d.get_hours(), d.get_minutes());
        let h12 = if h % 12 == 0 { 12 } else { h % 12 };
        format!("{h12}:{m:02} {}", if h < 12 { "AM" } else { "PM" })
    } else {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        format!("{} {}", MONTHS[d.get_month() as usize % 12], d.get_date())
    }
}

fn prompt(message: &str, default: &str) -> Option<String> {
    web_sys::window()?
        .prompt_with_message_and_default(message, default)
        .ok()
        .flatten()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn confirm(message: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.confirm_with_message(message).ok())
        .unwrap_or(false)
}

/// History and snapshots of one photo's edit.
#[derive(Clone, Default, PartialEq)]
pub struct PhotoHistory {
    pub id: PhotoId,
    pub entries: Vec<HistoryItem>,
    pub snapshots: Vec<SnapshotInfo>,
}

/// Fetch a photo's history into `out` (ignored if the photo changed meanwhile).
pub fn load_history(
    id: PhotoId,
    out: RwSignal<Option<PhotoHistory>>,
    current: Memo<Option<PhotoId>>,
) {
    leptos::task::spawn_local(async move {
        if let Ok(response) = api::request(Request::GetHistory { id }).await {
            store_history(response, out, current);
        }
    });
}

fn store_history(
    response: Response,
    out: RwSignal<Option<PhotoHistory>>,
    current: Memo<Option<PhotoId>>,
) {
    if let Response::History {
        id,
        entries,
        snapshots,
    } = response
        && current.try_get_untracked().flatten() == Some(id)
    {
        out.try_set(Some(PhotoHistory {
            id,
            entries,
            snapshots,
        }));
    }
}

#[component]
pub fn HistoryPanel(
    photo: Memo<Option<PhotoId>>,
    history: RwSignal<Option<PhotoHistory>>,
    settings: RwSignal<DevelopSettings>,
    /// Apply a past state: (settings, history label).
    restore: Callback<(DevelopSettings, String)>,
    /// Touch screens show this panel alone: everything in it is open.
    touch: Memo<bool>,
) -> impl IntoView {
    let add_snapshot = move |_| {
        let Some(id) = photo.get_untracked() else {
            return;
        };
        let n = history.with_untracked(|h| h.as_ref().map_or(0, |h| h.snapshots.len())) + 1;
        let Some(name) = prompt("Snapshot name", &format!("Snapshot {n}")) else {
            return;
        };
        let settings = settings.get_untracked();
        leptos::task::spawn_local(async move {
            if let Ok(r) = api::request(Request::SaveSnapshot { id, name, settings }).await {
                store_history(r, history, photo);
            }
        });
    };
    let delete_snapshot = move |snapshot: i64, name: String| {
        if !confirm(&format!("Delete snapshot “{name}”?")) {
            return;
        }
        leptos::task::spawn_local(async move {
            if let Ok(r) = api::request(Request::DeleteSnapshot { snapshot }).await {
                store_history(r, history, photo);
            }
        });
    };
    // The newest history step matching the current settings is "where we are".
    let current_step = move || {
        let now = settings.get();
        history.with(|h| {
            h.as_ref()
                .and_then(|h| h.entries.iter().find(|e| e.settings == now).map(|e| e.id))
        })
    };
    view! {
        <details class="dev-section" open>
            <summary>
                "Snapshots"
                <button class="mini" title="Save the current settings as a snapshot"
                    on:click=move |ev| { ev.prevent_default(); add_snapshot(ev) }>"+"</button>
            </summary>
            <ul class="dev-list">
                {move || history.with(|h| {
                    let snaps = h.as_ref().map(|h| h.snapshots.clone()).unwrap_or_default();
                    if snaps.is_empty() {
                        return view! { <li class="dev-empty">"None yet"</li> }.into_any();
                    }
                    snaps.into_iter().map(|s| {
                        let (name, name2, settings_s) = (s.name.clone(), s.name.clone(), s.settings.clone());
                        view! {
                            <li>
                                <button class="dev-item" title="Apply this snapshot"
                                    on:click=move |_| restore.run((settings_s.clone(), format!("Snapshot: {name}")))>
                                    <span>{s.name.clone()}</span>
                                    <span class="when">{short_time(&s.created_at)}</span>
                                </button>
                                <button class="dev-x" title="Delete snapshot"
                                    on:click=move |_| delete_snapshot(s.id, name2.clone())>"×"</button>
                            </li>
                        }
                    }).collect_view().into_any()
                })}
            </ul>
        </details>
        <details class="dev-section" open=move || touch.get()>
            <summary>"History"</summary>
            <ul class="dev-list history">
                {move || {
                    let current = current_step();
                    history.with(|h| {
                        let entries = h.as_ref().map(|h| h.entries.clone()).unwrap_or_default();
                        if entries.is_empty() {
                            return view! { <li class="dev-empty">"No edits yet"</li> }.into_any();
                        }
                        entries.into_iter().map(|e| {
                            let label = e.label.clone().unwrap_or_else(|| "Edit".into());
                            let (l2, s2) = (label.clone(), e.settings.clone());
                            view! {
                                <li class:current=current == Some(e.id)>
                                    <button class="dev-item" title="Go back to this step"
                                        on:click=move |_| restore.run((s2.clone(), format!("History: {l2}")))>
                                        <span>{label}</span>
                                        <span class="when">{short_time(&e.created_at)}</span>
                                    </button>
                                </li>
                            }
                        }).collect_view().into_any()
                    })
                }}
            </ul>
        </details>
    }
}

/// Checkboxes for the setting groups, plus an optional name; for presets and sync.
#[component]
pub fn GroupForm(
    #[prop(into)] submit_label: String,
    initial: SettingGroups,
    with_name: bool,
    on_submit: Callback<(String, SettingGroups)>,
    on_cancel: Callback<()>,
) -> impl IntoView {
    let groups = RwSignal::new(initial);
    let name = RwSignal::new(String::new());
    let check = move |label: &'static str,
                      get: fn(&SettingGroups) -> bool,
                      set: fn(&mut SettingGroups, bool)| {
        view! {
            <label class="group-check">
                <input type="checkbox" prop:checked=move || groups.with(get)
                    on:change=move |ev| groups.update(|g| set(g, event_target_checked(&ev))) />
                {label}
            </label>
        }
    };
    let can_submit = move || {
        !groups.with(SettingGroups::is_empty) && (!with_name || !name.with(|n| n.trim().is_empty()))
    };
    view! {
        <form class="group-form" on:submit=move |ev| {
            ev.prevent_default();
            if can_submit() {
                on_submit.run((name.get_untracked().trim().to_owned(), groups.get_untracked()));
            }
        }>
            {with_name.then(|| view! {
                <input type="text" class="group-name" placeholder="Preset name" autofocus
                    prop:value=move || name.get()
                    on:input=move |ev| name.set(event_target_value(&ev)) />
            })}
            {check("White balance", |g| g.white_balance, |g, v| g.white_balance = v)}
            {check("Exposure", |g| g.exposure, |g, v| g.exposure = v)}
            {check("Tone (contrast, highlights, shadows, whites, blacks)", |g| g.tone, |g, v| g.tone = v)}
            {check("Presence (vibrance, saturation)", |g| g.presence, |g, v| g.presence = v)}
            {check("Highlight recovery mode", |g| g.highlight_mode, |g, v| g.highlight_mode = v)}
            {check("Sharpening & noise reduction", |g| g.detail, |g, v| g.detail = v)}
            {check("Point curves", |g| g.curve, |g, v| g.curve = v)}
            {check("Color mixer", |g| g.color_mixer, |g, v| g.color_mixer = v)}
            {check("Color grading", |g| g.color_grading, |g, v| g.color_grading = v)}
            {check("Lens corrections", |g| g.lens, |g, v| g.lens = v)}
            {check("Crop & straighten", |g| g.crop, |g, v| g.crop = v)}
            {check("Masks", |g| g.masks, |g, v| g.masks = v)}
            {check("Spot removal", |g| g.spots, |g, v| g.spots = v)}
            <div class="group-buttons">
                <button type="button" on:click=move |_| on_cancel.run(())>"Cancel"</button>
                <button type="submit" class="primary" disabled=move || !can_submit()>{submit_label}</button>
            </div>
        </form>
    }
}

#[component]
pub fn PresetsPanel(
    app: App,
    settings: RwSignal<DevelopSettings>,
    /// Apply a preset to the photo being edited: (preset, label).
    apply: Callback<(PresetInfo, String)>,
) -> impl IntoView {
    // Load once per page; PresetsChanged keeps it fresh after that.
    Effect::new(move |_| {
        if app.presets.with_untracked(Option::is_none) {
            leptos::task::spawn_local(async move {
                if let Ok(Response::Presets(list)) = api::request(Request::Presets).await {
                    app.presets.set(Some(list));
                }
            });
        }
    });
    let creating = RwSignal::new(false);
    let import_status = RwSignal::new(None::<String>);
    let file_input = NodeRef::<leptos::html::Input>::new();
    // Lightroom / Camera Raw presets: read the chosen .xmp files here, map them on
    // the server.
    let import = move |_| {
        let Some(input) = file_input.get_untracked() else {
            return;
        };
        let Some(list) = input.files() else { return };
        let files: Vec<web_sys::File> = (0..list.length()).filter_map(|i| list.get(i)).collect();
        input.set_value("");
        if files.is_empty() {
            return;
        }
        import_status.set(Some("Importing…".into()));
        leptos::task::spawn_local(async move {
            let mut texts = Vec::new();
            for f in files {
                if let Ok(text) = wasm_bindgen_futures::JsFuture::from(f.text()).await
                    && let Some(text) = text.as_string()
                {
                    texts.push((f.name(), text));
                }
            }
            let msg = match api::request(Request::ImportPresets { files: texts }).await {
                Ok(Response::PresetsImported {
                    imported,
                    skipped,
                    unsupported,
                }) => {
                    let mut m = format!(
                        "Imported {} preset{}",
                        imported.len(),
                        if imported.len() == 1 { "" } else { "s" }
                    );
                    if !skipped.is_empty() {
                        m.push_str(&format!(", skipped {}", skipped.len()));
                    }
                    if !unsupported.is_empty() {
                        let names: Vec<String> = unsupported.into_iter().map(|(k, _)| k).collect();
                        m.push_str(&format!(". Not carried over: {}", names.join(", ")));
                    }
                    m
                }
                Ok(_) => "Imported".into(),
                Err(e) => format!("Import failed: {e}"),
            };
            let _ = import_status.try_set(Some(msg));
        });
    };
    let save = Callback::new(move |(name, groups): (String, SettingGroups)| {
        let settings = settings.get_untracked();
        creating.set(false);
        leptos::task::spawn_local(async move {
            if let Ok(Response::Presets(list)) = api::request(Request::SavePreset {
                name,
                settings,
                groups,
            })
            .await
            {
                app.presets.set(Some(list));
            }
        });
    });
    let delete = move |preset: i64, name: String| {
        if !confirm(&format!("Delete preset “{name}”?")) {
            return;
        }
        leptos::task::spawn_local(async move {
            if let Ok(Response::Presets(list)) =
                api::request(Request::DeletePreset { preset }).await
            {
                app.presets.set(Some(list));
            }
        });
    };
    view! {
        <details class="dev-section" open>
            <summary>
                "Presets"
                <span class="mini-group">
                    <button class="mini" title="Import Lightroom / Camera Raw presets (.xmp)"
                        on:click=move |ev| {
                            ev.prevent_default();
                            if let Some(i) = file_input.get_untracked() {
                                i.click();
                            }
                        }>"Import…"</button>
                    <button class="mini" title="Save the current settings as a preset"
                        on:click=move |ev| { ev.prevent_default(); creating.update(|c| *c = !*c) }>"+"</button>
                </span>
                <input type="file" accept=".xmp" multiple class="hidden-input" node_ref=file_input
                    on:change=import />
            </summary>
            {move || import_status.get().map(|m| view! { <div class="dev-status">{m}</div> })}
            <Show when=move || creating.get()>
                <GroupForm submit_label="Save preset" initial=SettingGroups::default() with_name=true
                    on_submit=save on_cancel=Callback::new(move |_| creating.set(false)) />
            </Show>
            <ul class="dev-list">
                {move || app.presets.with(|p| {
                    let list = p.clone().unwrap_or_default();
                    if list.is_empty() {
                        return view! { <li class="dev-empty">"None yet"</li> }.into_any();
                    }
                    list.into_iter().map(|p| {
                        let (id, name) = (p.id, p.name.clone());
                        let label = format!("Preset: {}", p.name);
                        let preset = p.clone();
                        view! {
                            <li>
                                <button class="dev-item" title="Apply to this photo"
                                    on:click=move |_| apply.run((preset.clone(), label.clone()))>
                                    <span>{p.name.clone()}</span>
                                </button>
                                <button class="dev-x" title="Delete preset"
                                    on:click=move |_| delete(id, name.clone())>"×"</button>
                            </li>
                        }
                    }).collect_view().into_any()
                })}
            </ul>
        </details>
    }
}
