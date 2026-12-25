//! Safelight web app (Leptos, client-side rendered, compiled to WASM by trunk).

mod adjust_panels;
mod api;
mod auth;
mod crop_view;
mod cull;
mod detect;
mod develop_panels;
mod develop_view;
mod filmstrip;
mod gpu;
mod grid;
mod histogram_view;
mod import_dialog;
mod loupe;
mod masks_view;
mod panels;
mod spots_view;
mod state;
mod touch_slider;
mod upload;
mod util;
mod zoom_view;

use leptos::html::Input;
use leptos::prelude::*;
use safelight_core::{ColorLabel, Flag, SortOrder};
use web_sys::KeyboardEvent;

use crate::api::Status;
use crate::auth::{AuthScreen, Phase};
use crate::grid::Grid;
use crate::loupe::Loupe;
use crate::panels::{Inspector, Sidebar};
use crate::state::{App, View};

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(Root);
}

#[component]
fn Root() -> impl IntoView {
    let phase = RwSignal::new(Phase::Checking);
    check_server(phase);
    move || match phase.get() {
        Phase::SignedIn(username) => view! { <Library username=username phase=phase /> }.into_any(),
        Phase::Checking => view! { <div class="auth-screen"></div> }.into_any(),
        _ => view! { <AuthScreen phase=phase /> }.into_any(),
    }
}

/// Save the current view as a smart collection, named by the user.
fn save_smart_collection(app: App) {
    let filter = app.filter_untracked();
    let suggestion = match (filter.text.as_deref(), &filter.keyword, &filter.folder) {
        (Some(t), _, _) => format!("Smart/{t}"),
        (_, Some(k), _) => format!("Smart/{k}"),
        (_, _, Some(f)) => format!("Smart/{}", util::base_name(f)),
        _ => "Smart/New".to_owned(),
    };
    let Some(path) = web_sys::window()
        .and_then(|w| {
            w.prompt_with_message_and_default(
                "Save as a smart collection (use / for groups):",
                &suggestion,
            )
            .ok()
        })
        .flatten()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    leptos::task::spawn_local(async move {
        if let Ok(safelight_protocol::Response::Changed { count }) =
            api::request(safelight_protocol::Request::SaveSmartCollection { path, filter }).await
        {
            app.search.set(String::new());
            app.min_rating.set(0);
            app.source.set(state::Source::Collection(count as i64));
        }
    });
}

/// Ask the server who we are; while it can't be reached (the installed app opened
/// offline, the server restarting), say so and keep trying.
fn check_server(phase: RwSignal<Phase>) {
    leptos::task::spawn_local(async move {
        match auth::status().await {
            Ok(s) => phase.set(auth::phase_for(&s)),
            Err(e) => {
                leptos::logging::warn!("server status: {e}");
                phase.set(Phase::Offline(String::new()));
                util::set_timeout(3000, move || check_server(phase));
            }
        }
    });
}

#[component]
fn Library(username: String, phase: RwSignal<Phase>) -> impl IntoView {
    let app = App::new();
    let search_box = NodeRef::<Input>::new();

    // Deep links: `#/photo/59` opens that photo in the loupe, `#/develop/59` in Develop;
    // the hash follows along.
    if let Some((view, id)) = read_hash() {
        app.pending_focus.set(Some(id));
        app.view.set(view);
    }
    Effect::new(move |_| {
        let prefix = match app.view.get() {
            View::Loupe => "photo",
            View::Develop => "develop",
            View::Grid | View::Compare | View::Survey => "",
        };
        let hash = match app.focus.get() {
            Some(i) if !prefix.is_empty() => app
                .items
                .with_untracked(|v| v.get(i).map(|it| format!("#/{prefix}/{}", it.id))),
            _ => None,
        }
        .unwrap_or_else(|| "#/".to_owned());
        if let Some(history) = web_sys::window().and_then(|w| w.history().ok()) {
            let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&hash));
        }
    });

    api::start(
        move |event| app.handle_event(event),
        move |status| {
            app.connection.set(status);
            match status {
                Status::Connected => {
                    // (Re)connected: everything may have changed while we were away.
                    app.reload(app.filter_untracked());
                    app.refresh_sidebar();
                }
                // A dropped socket may mean the session ended (signed out elsewhere,
                // password changed): if so, go back to the sign-in screen.
                Status::Disconnected => leptos::task::spawn_local(async move {
                    if let Ok(s) = auth::status().await
                        && !s.authenticated
                    {
                        api::stop();
                        phase.set(auth::phase_for(&s));
                    }
                }),
                Status::Connecting => {}
            }
        },
    );
    on_cleanup(api::stop);
    let sign_out = move |_| {
        leptos::task::spawn_local(async move {
            auth::logout().await;
            api::stop();
            phase.set(Phase::Login);
        });
    };

    // Re-query whenever any filter input changes.
    Effect::new(move |prev: Option<()>| {
        let filter = app.filter();
        if prev.is_some() {
            app.reload(filter);
        }
    });

    // Load details for the focused photo (debounced so holding an arrow key stays smooth).
    let detail_timer = RwSignal::new(0u32);
    Effect::new(move |_| {
        app.focus.track();
        app.items.track();
        let ticket = detail_timer.get_untracked().wrapping_add(1);
        detail_timer.set(ticket);
        util::set_timeout(60, move || {
            if detail_timer.get_untracked() == ticket {
                app.load_detail();
            }
        });
    });

    let keys = window_event_listener(leptos::ev::keydown, move |ev: KeyboardEvent| {
        handle_key(app, &ev, search_box);
    });
    on_cleanup(move || keys.remove());
    // A phone's drawer closes once something in it is picked (a folder, a view).
    Effect::new(move |_| {
        app.source.track();
        app.view.track();
        app.drawer.set(None);
    });

    let devices_open = RwSignal::new(false);
    // Search applies after a short pause in typing.
    let search_text = RwSignal::new(String::new());
    let search_ticket = RwSignal::new(0u32);
    let on_search = move |ev| {
        let text = event_target_value(&ev);
        search_text.set(text.clone());
        let ticket = search_ticket.get_untracked().wrapping_add(1);
        search_ticket.set(ticket);
        util::set_timeout(120, move || {
            if search_ticket.get_untracked() == ticket {
                app.search.set(text);
            }
        });
    };

    view! {
        <div class="app" class:loupe-mode=move || app.view.get() == View::Loupe
            class:develop-mode=move || app.view.get() == View::Develop
            class:drawer-sidebar=move || app.drawer.get() == Some(state::Drawer::Sidebar)
            class:drawer-inspector=move || app.drawer.get() == Some(state::Drawer::Inspector)>
            <Sidebar app=app />
            // Phones: a tap outside an open drawer closes it.
            <div class="drawer-backdrop" on:click=move |_| app.drawer.set(None)></div>
            <main class="main">
                <header class="toolbar">
                    <button class="phone-only drawer-btn" title="Library"
                        on:click=move |_| app.drawer.update(|d| {
                            *d = (*d != Some(state::Drawer::Sidebar)).then_some(state::Drawer::Sidebar)
                        })>"☰"</button>
                    <div class="view-switch">
                        <button class:on=move || app.view.get() == View::Grid title="Grid (G)"
                            on:click=move |_| app.view.set(View::Grid)>"▦"</button>
                        <button class:on=move || app.view.get() == View::Loupe title="Loupe (E)"
                            on:click=move |_| app.view.set(View::Loupe)>"▢"</button>
                        <button class:on=move || app.view.get() == View::Compare title="Compare two photos (C)"
                            on:click=move |_| app.view.set(View::Compare)>"◫"</button>
                        <button class:on=move || app.view.get() == View::Survey title="Survey the selection (N)"
                            on:click=move |_| app.view.set(View::Survey)>"⊞"</button>
                        <button class:on=move || app.view.get() == View::Develop title="Develop (D)"
                            on:click=move |_| app.view.set(View::Develop)>"◐"</button>
                    </div>
                    <input
                        class="search"
                        type="search"
                        placeholder="Search  (/)"
                        node_ref=search_box
                        prop:value=move || search_text.get()
                        on:input=on_search
                    />
                    <div class="rating-filter" title="Minimum rating">
                        {(1..=5u8).map(|n| view! {
                            <button
                                class:on=move || { app.min_rating.get() >= n }
                                on:click=move |_| app.min_rating.update(|r| *r = if *r == n { 0 } else { n })
                            >"★"</button>
                        }).collect_view()}
                    </div>
                    <select
                        on:change=move |ev| {
                            app.sort.set(match event_target_value(&ev).as_str() {
                                "time" => SortOrder::CaptureTime,
                                "name" => SortOrder::FileName,
                                "rating" => SortOrder::Rating,
                                "imported" => SortOrder::ImportOrder,
                                _ => SortOrder::CaptureTimeDesc,
                            })
                        }
                    >
                        <option value="time-desc" selected>"Newest first"</option>
                        <option value="time">"Oldest first"</option>
                        <option value="name">"File name"</option>
                        <option value="rating">"Rating"</option>
                        <option value="imported">"Import order"</option>
                    </select>
                    <button class="mini-btn" title="Save this view (where you are, the search and the rating filter) as a smart collection: it keeps showing whatever matches"
                        on:click=move |_| save_smart_collection(app)>"Save view…"</button>
                    <input
                        class="size"
                        type="range"
                        min="100"
                        max="420"
                        step="10"
                        title="Thumbnail size"
                        prop:value=move || app.thumb.get().to_string()
                        on:input=move |ev| {
                            if let Ok(v) = event_target_value(&ev).parse() {
                                app.thumb.set(v);
                            }
                        }
                    />
                    <span class="spacer"></span>
                    <button class="phone-only drawer-btn" title="Info"
                        on:click=move |_| app.drawer.update(|d| {
                            *d = (*d != Some(state::Drawer::Inspector)).then_some(state::Drawer::Inspector)
                        })>"ⓘ"</button>
                    <span class="count">
                        {move || {
                            let n = app.items.with(Vec::len);
                            let sel = app.selection.with(|s| s.len());
                            if sel > 1 { format!("{sel} of {n} selected") } else { format!("{n} photos") }
                        }}
                    </span>
                </header>
                <div class="content">
                    {move || match app.view.get() {
                        View::Grid => view! { <Grid app=app /> }.into_any(),
                        View::Loupe => view! { <Loupe app=app /> }.into_any(),
                        View::Compare => view! { <cull::Compare app=app /> }.into_any(),
                        View::Survey => view! { <cull::Survey app=app /> }.into_any(),
                        View::Develop if !api::can_edit().get() => view! {
                            <div class="empty">"This account can view the library but not edit it."</div>
                        }.into_any(),
                        View::Develop if app.focused_item().is_some_and(|i| i.duration.is_some()) => view! {
                            <div class="empty">"Videos play in the loupe (E); Safelight doesn't edit them."</div>
                        }.into_any(),
                        View::Develop => view! { <develop_view::DevelopView app=app /> }.into_any(),
                    }}
                </div>
                <Show when=move || app.view.get() != View::Grid>
                    <filmstrip::Filmstrip app=app />
                </Show>
                <footer class="statusbar">
                    <span class=move || format!("conn {:?}", app.connection.get()).to_lowercase()>
                        {move || match app.connection.get() {
                            Status::Connected => "● Connected",
                            Status::Connecting => "○ Connecting…",
                            Status::Disconnected => "○ Offline, reconnecting…",
                        }}
                    </span>
                    <span>
                        {move || {
                            let n = app.items.with(Vec::len);
                            app.focus.get().map(|i| format!("{} / {n}", i + 1))
                        }}
                    </span>
                    <span class="spacer"></span>
                    <Show when=move || !api::can_edit().get()>
                        <span class="view-only" title="This account can look at the library but not change it">"View only"</span>
                    </Show>
                    <button class="signout" title="Where this account is signed in"
                        on:click=move |_| devices_open.set(true)>"Devices"</button>
                    <button class="signout" title="Sign out" on:click=sign_out>
                        {username.clone()} " · Sign out"
                    </button>
                    <span class="hint">"P pick · X reject · U unflag · 0–5 rate · 6–9 label · ⇧ to advance · G/E/D views · R crop · F6 filmstrip · \\ before/after"</span>
                </footer>
            </main>
            <Show when=move || app.view.get() != View::Develop>
                <Inspector app=app />
            </Show>
            <Show when=move || devices_open.get()>
                <panels::DevicesDialog app=app open=devices_open />
            </Show>
            <Show when=move || app.import_open.get()>
                <import_dialog::ImportDialog app=app />
            </Show>
        </div>
    }
}

fn read_hash() -> Option<(View, safelight_core::PhotoId)> {
    let hash = web_sys::window()?.location().hash().ok()?;
    if let Some(id) = hash.strip_prefix("#/photo/") {
        return Some((View::Loupe, id.parse().ok()?));
    }
    Some((
        View::Develop,
        hash.strip_prefix("#/develop/")?.parse().ok()?,
    ))
}

fn handle_key(app: App, ev: &KeyboardEvent, search_box: NodeRef<Input>) {
    // Let text fields have their keys (except Escape, which leaves them).
    let in_text_field = ev
        .target()
        .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(t).ok())
        .is_some_and(|el| {
            // Sliders and checkboxes don't take typing; only real text fields keep keys.
            let kind = el.get_attribute("type").unwrap_or_default();
            matches!(el.tag_name().as_str(), "TEXTAREA" | "SELECT")
                || (el.tag_name() == "INPUT"
                    && !matches!(kind.as_str(), "range" | "checkbox" | "button"))
        });
    if in_text_field {
        if ev.key() == "Escape"
            && let Some(el) = search_box.get_untracked()
        {
            let _ = el.blur();
        }
        return;
    }
    if ev.meta_key() || ev.ctrl_key() || ev.alt_key() {
        let cmd = ev.meta_key() || ev.ctrl_key();
        match (cmd, ev.shift_key(), ev.code().as_str()) {
            (true, false, "KeyA") => app.select_all(),
            (true, true, "KeyC") => {
                // Copy the focused photo's saved edit.
                if let Some(item) = app.focused_item() {
                    leptos::task::spawn_local(async move {
                        if let Ok(safelight_protocol::Response::Develop(d)) =
                            api::request(safelight_protocol::Request::GetDevelop { id: item.id })
                                .await
                        {
                            app.clipboard.set(Some(d.settings));
                        }
                    });
                }
            }
            (true, true, "KeyV") => app.paste_develop(),
            (true, shift, "KeyZ") if app.view.get_untracked() == View::Develop => app
                .send_develop_command(if shift {
                    state::DevelopCommand::Redo
                } else {
                    state::DevelopCommand::Undo
                }),
            _ => return,
        }
        ev.prevent_default();
        return;
    }

    let grid = app.view.get_untracked() == View::Grid;
    let cols = app.cols.get_untracked() as isize;
    let mut edit = false;
    let view = app.view.get_untracked();
    match ev.code().as_str() {
        // Compare: the arrows step the candidate.
        "ArrowRight" | "ArrowLeft" if view == View::Compare => {
            let d = if ev.code() == "ArrowRight" { 1 } else { -1 };
            let focus = app.focus.get_untracked();
            let from = app.compare_with.get_untracked().or(focus).unwrap_or(0);
            let mut next = cull::step(&app, from, d);
            if next.is_some() && next == focus {
                next = next.and_then(|n| cull::step(&app, n, d));
            }
            app.compare_with.set(next.filter(|n| Some(*n) != focus));
        }
        // Survey: the arrows move among the surveyed photos.
        "ArrowRight" | "ArrowLeft" | "ArrowDown" | "ArrowUp" if view == View::Survey => {
            let d = if matches!(ev.code().as_str(), "ArrowRight" | "ArrowDown") {
                1
            } else {
                -1
            };
            if let Some(f) = app.focus.get_untracked()
                && let Some(next) = cull::step(&app, f, d)
            {
                app.focus.set(Some(next));
            }
        }
        "KeyC" => app.view.set(View::Compare),
        "KeyN" => app.view.set(View::Survey),
        "ArrowRight" => app.move_focus(1),
        "ArrowLeft" => app.move_focus(-1),
        "ArrowDown" => app.move_focus(if grid { cols } else { 1 }),
        "ArrowUp" => app.move_focus(if grid { -cols } else { -1 }),
        "Home" => app.focus_index(0),
        "End" => app.focus_index(app.items.with_untracked(Vec::len).saturating_sub(1)),
        "KeyG" => app.view.set(View::Grid),
        "F6" => {
            app.filmstrip.update(|o| *o = !*o);
            filmstrip::remember_open(app.filmstrip.get_untracked());
        }
        "KeyE" | "Enter" => app.view.set(View::Loupe),
        "KeyD" => app.view.set(View::Develop),
        "KeyZ" if app.view.get_untracked() == View::Develop => {
            app.send_develop_command(state::DevelopCommand::ToggleZoom)
        }
        "KeyR" if app.view.get_untracked() == View::Develop => {
            app.send_develop_command(state::DevelopCommand::ToggleCrop)
        }
        "Escape" if app.crop_mode.get_untracked() => {
            app.send_develop_command(state::DevelopCommand::ToggleCrop)
        }
        "KeyQ" if app.view.get_untracked() == View::Develop => {
            app.send_develop_command(state::DevelopCommand::ToggleSpots)
        }
        "Escape" if app.spot_mode.get_untracked() => {
            app.send_develop_command(state::DevelopCommand::ToggleSpots)
        }
        "Delete" | "Backspace" if app.spot_mode.get_untracked() => {
            app.send_develop_command(state::DevelopCommand::DeleteSpot)
        }
        "Backslash" => app.before.update(|b| *b = !*b),
        "Space" => app.view.update(|v| {
            *v = if *v == View::Grid {
                View::Loupe
            } else {
                View::Grid
            }
        }),
        "Escape" => {
            if grid {
                app.selection.update(|s| s.clear());
            } else {
                app.view.set(View::Grid);
            }
        }
        "Slash" => {
            if let Some(el) = search_box.get_untracked() {
                let _ = el.focus();
            }
        }
        "KeyP" => {
            app.set_flag(Flag::Pick);
            edit = true;
        }
        "KeyX" => {
            app.set_flag(Flag::Reject);
            edit = true;
        }
        "KeyU" => {
            app.set_flag(Flag::None);
            edit = true;
        }
        code => {
            let digit = code
                .strip_prefix("Digit")
                .or_else(|| code.strip_prefix("Numpad"))
                .and_then(|d| d.parse::<u8>().ok());
            match digit {
                Some(n @ 0..=5) => {
                    app.set_rating(n);
                    edit = true;
                }
                Some(n @ 6..=9) => {
                    app.toggle_label(ColorLabel::ALL[(n - 6) as usize]);
                    edit = true;
                }
                _ => return,
            }
        }
    }
    ev.prevent_default();
    // Lightroom's Shift+key: apply, then move to the next photo.
    if edit && ev.shift_key() && app.selection.with_untracked(|s| s.len() <= 1) {
        app.move_focus(1);
    }
}
