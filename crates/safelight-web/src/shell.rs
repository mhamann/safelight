//! The touch layouts' bars around the photos: the grid's (library, search, filter,
//! select), the selection's, the photo view's, and the one to cull with. Desktop has the
//! toolbar, the Inspector and the keyboard instead; the filter controls are shared.

use leptos::prelude::*;
use safelight_core::{Flag, PhotoId, SortOrder};

use crate::api;
use crate::icons::{Icon, IconView};
use crate::state::{App, Drawer, View};
use crate::util;

/// How long a notice stays (ms).
const NOTICE_MS: i32 = 4000;
/// Search applies after a pause in typing this long (ms).
const SEARCH_MS: i32 = 120;

/// What a notice's Undo gives back: a photo's rating and flag.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CullUndo {
    pub id: PhotoId,
    pub rating: u8,
    pub flag: Flag,
}

/// A short message at the thumb, gone after a few seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub text: String,
    pub undo: Option<CullUndo>,
    ticket: u32,
}

pub fn notify(app: App, text: String, undo: Option<CullUndo>) {
    let ticket = app
        .notice
        .with_untracked(|n| n.as_ref().map_or(0, |n| n.ticket))
        .wrapping_add(1);
    app.notice.set(Some(Notice { text, undo, ticket }));
    util::set_timeout(NOTICE_MS, move || {
        if app
            .notice
            .try_with_untracked(|n| n.as_ref().map(|n| n.ticket))
            == Some(Some(ticket))
        {
            app.notice.set(None);
        }
    });
}

#[component]
pub fn NoticeView(app: App) -> impl IntoView {
    let undo = move |u: CullUndo| {
        // Back to that photo, as it was.
        let index = app
            .items
            .with_untracked(|v| v.iter().position(|i| i.id == u.id));
        if let Some(index) = index {
            app.focus.set(Some(index));
            app.set_cull(u.id, u.rating, u.flag);
        }
        app.notice.set(None);
    };
    view! {
        <div class="notice-place" role="status">
            {move || app.notice.get().map(|n| view! {
                <div class="notice">
                    <span>{n.text}</span>
                    {n.undo.map(|u| view! {
                        <button on:click=move |_| undo(u)>"Undo"</button>
                    })}
                </div>
            })}
        </div>
    }
}

/// `29 / 30`: a tap shows the filmstrip.
#[component]
pub fn PhotoCount(app: App) -> impl IntoView {
    view! {
        <button class="bar-btn photo-count" aria-label="Show the filmstrip"
            class:on=move || app.strip_open.get()
            on:click=move |_| app.strip_open.update(|o| *o = !*o)>
            {move || {
                let n = app.items.with(Vec::len);
                app.focus.get().map(|i| format!("{} / {n}", i + 1))
            }}
            <i class="offline-dot" class:shown=move || app.connection.get() != api::Status::Connected
                title="Not connected"></i>
        </button>
    }
}

#[component]
pub fn SearchBox(
    app: App,
    #[prop(optional)] node_ref: NodeRef<leptos::html::Input>,
    #[prop(into)] placeholder: String,
) -> impl IntoView {
    let text = RwSignal::new(app.search.get_untracked());
    // Cleared from elsewhere (a saved view): follow.
    Effect::new(move |_| {
        let now = app.search.get();
        if now.is_empty() && !text.with_untracked(String::is_empty) {
            text.set(now);
        }
    });
    let ticket = StoredValue::new(0u32);
    let on_input = move |ev| {
        let typed = event_target_value(&ev);
        text.set(typed.clone());
        let t = ticket.get_value().wrapping_add(1);
        ticket.set_value(t);
        util::set_timeout(SEARCH_MS, move || {
            if ticket.try_get_value() == Some(t) {
                app.search.set(typed);
            }
        });
    };
    view! {
        <input class="search" type="search" placeholder=placeholder node_ref=node_ref
            enterkeyhint="search" autocapitalize="off"
            prop:value=move || text.get() on:input=on_input />
    }
}

#[component]
pub fn RatingFilter(app: App) -> impl IntoView {
    view! {
        <div class="rating-filter" title="Minimum rating">
            {(1..=5u8).map(|n| view! {
                <button
                    class:on=move || { app.min_rating.get() >= n }
                    aria-label=format!("At least {n} stars")
                    on:click=move |_| app.min_rating.update(|r| *r = if *r == n { 0 } else { n })
                >"★"</button>
            }).collect_view()}
        </div>
    }
}

#[component]
pub fn SortSelect(app: App) -> impl IntoView {
    let options = [
        (SortOrder::CaptureTimeDesc, "time-desc", "Newest first"),
        (SortOrder::CaptureTime, "time", "Oldest first"),
        (SortOrder::FileName, "name", "File name"),
        (SortOrder::Rating, "rating", "Rating"),
        (SortOrder::ImportOrder, "imported", "Import order"),
    ];
    view! {
        <select aria-label="Sort by" on:change=move |ev| {
            let chosen = event_target_value(&ev);
            if let Some((order, ..)) = options.iter().find(|(_, v, _)| *v == chosen) {
                app.sort.set(*order);
            }
        }>
            {options.into_iter().map(|(order, value, label)| view! {
                <option value=value selected=move || app.sort.get() == order>{label}</option>
            }).collect_view()}
        </select>
    }
}

#[component]
pub fn ThumbSize(app: App, min: u32, max: u32) -> impl IntoView {
    view! {
        <input class="size" type="range" min=min max=max step="10"
            title="Thumbnail size" aria-label="Thumbnail size"
            prop:value=move || app.thumb.get().to_string()
            on:input=move |ev| {
                if let Ok(v) = event_target_value(&ev).parse() {
                    app.thumb.set(v);
                }
            } />
    }
}

/// The grid's bar on touch screens.
#[component]
pub fn GridBar(app: App, save_view: Callback<()>) -> impl IntoView {
    let searching = app.searching;
    let filtering = RwSignal::new(false);
    let filtered = move || app.min_rating.get() > 0;
    let box_ref = NodeRef::<leptos::html::Input>::new();
    Effect::new(move |was: Option<bool>| {
        let now = searching.get();
        if now
            && was == Some(false)
            && let Some(el) = box_ref.get()
        {
            let _ = el.focus();
        }
        now
    });
    view! {
        <header class="touch-bar grid-bar">
            <button class="bar-btn" aria-label="Library"
                on:click=move |_| app.toggle_drawer(Drawer::Sidebar)>
                <IconView icon=Icon::Menu /></button>
            <Show when=move || searching.get() fallback=move || view! {
                <button class="bar-title" on:click=move |_| app.toggle_drawer(Drawer::Sidebar)>
                    <b>{move || crate::filmstrip::source_name(app)}</b>
                    <span>{move || match app.items.with(Vec::len) { 1 => "1 photo".to_owned(), n => format!("{n} photos") }}</span>
                </button>
                <Show when=move || api::can_edit().get()>
                    <button class="bar-btn" aria-label="Upload photos" on:click=move |_| app.import_open.set(true)>
                        <IconView icon=Icon::Upload /></button>
                </Show>
                <button class="bar-btn" aria-label="Search" on:click=move |_| searching.set(true)>
                    <IconView icon=Icon::Search /></button>
            }>
                <SearchBox app=app node_ref=box_ref placeholder="Search" />
                <button class="bar-btn text" aria-label="Stop searching" on:click=move |_| {
                    app.search.set(String::new());
                    searching.set(false);
                }>"Cancel"</button>
            </Show>
            <button class="bar-btn" aria-label="Filter and sort" class:on=move || filtering.get() || filtered()
                aria-expanded=move || filtering.get().to_string()
                on:click=move |_| filtering.update(|f| *f = !*f)>
                <IconView icon=Icon::Filter /></button>
            <button class="bar-btn text" class:on=move || app.selecting.get()
                on:click=move |_| if app.selecting.get_untracked() { app.end_selecting() } else { app.selecting.set(true) }>
                {move || if app.selecting.get() { "Done" } else { "Select" }}</button>
        </header>
        <Show when=move || filtering.get()>
            <div class="filter-panel">
                <label><span>"Rated"</span><RatingFilter app=app /></label>
                <label><span>"Sort"</span><SortSelect app=app /></label>
                <label><span>"Size"</span><ThumbSize app=app min=80 max=400 /></label>
                <button on:click=move |_| { filtering.set(false); save_view.run(()) }>"Save as a smart collection…"</button>
            </div>
        </Show>
    }
}

/// What can be done to the photos picked in the grid.
#[component]
pub fn SelectionBar(app: App) -> impl IntoView {
    let count = move || app.selection.with(|s| s.len());
    let none = move || count() == 0;
    let go = move |view: View| {
        app.focus_a_selected();
        app.view.set(view);
    };
    let rating = RwSignal::new(false);
    view! {
        <div class="selection-bar" role="toolbar" aria-label="Selected photos">
            <Show when=move || rating.get() && !none()>
                <div class="star-row">
                    {(0..=5u8).map(|n| view! {
                        <button aria-label=if n == 0 { "No rating".to_owned() } else { format!("Rate {n}") }
                            on:click=move |_| {
                                app.set_rating(n);
                                notify(app, match n { 0 => "Rating cleared".to_owned(), n => format!("Rated {}", util::stars(n)) }, None);
                                rating.set(false);
                            }>{if n == 0 { view! { <IconView icon=Icon::Close /> }.into_any() } else { view! { <span>{n}<i>"★"</i></span> }.into_any() }}</button>
                    }).collect_view()}
                </div>
            </Show>
            <div class="bar-row">
                <button class="count" on:click=move |_| if count() == app.items.with_untracked(Vec::len) { app.selection.update(|s| s.clear()) } else { app.select_all() }>
                    <b>{count}</b>
                    <small>{move || if count() > 0 && count() == app.items.with(Vec::len) { "None" } else { "All" }}</small>
                </button>
                <Show when=move || api::can_edit().get()>
                    <button disabled=none on:click=move |_| app.set_flag(Flag::Reject) aria-label="Reject">
                        <IconView icon=Icon::Close /><small>"Reject"</small></button>
                    <button disabled=none on:click=move |_| app.set_flag(Flag::Pick) aria-label="Pick">
                        <IconView icon=Icon::Pick /><small>"Pick"</small></button>
                    <button disabled=none class:on=move || rating.get() on:click=move |_| rating.update(|r| *r = !*r)>
                        <IconView icon=Icon::Star /><small>"Rate"</small></button>
                    <button disabled=none on:click=move |_| go(View::Develop)>
                        <IconView icon=Icon::Mixer /><small>"Edit"</small></button>
                </Show>
                <button disabled=none on:click=move |_| go(if app.selection.with_untracked(|s| s.len()) > 2 { View::Survey } else { View::Compare })>
                    <IconView icon=Icon::Compare /><small>"Compare"</small></button>
                <button disabled=none on:click=move |_| app.toggle_drawer(Drawer::Inspector)
                    aria-label="Labels, keywords, collections and export">
                    <IconView icon=Icon::More /><small>"More"</small></button>
            </div>
        </div>
    }
}

/// The bar over a single photo (or a comparison): back, which one, info, edit.
#[component]
pub fn PhotoBar(app: App) -> impl IntoView {
    let loupe = move || app.view.get() == View::Loupe;
    let editable = move || {
        api::can_edit().get()
            && loupe()
            && app
                .focused_item_tracked()
                .is_some_and(|i| i.duration.is_none())
    };
    view! {
        <header class="touch-bar photo-bar">
            <button class="bar-btn" aria-label="Back to the photos"
                on:click=move |_| app.view.set(View::Grid)><IconView icon=Icon::Back /></button>
            <Show when=loupe><PhotoCount app=app /></Show>
            <span class="spacer"></span>
            <Show when=move || loupe() && api::can_edit().get()>
                <button class="bar-btn" class:on=move || app.auto_advance.get()
                    aria-label="Go to the next photo after picking or rejecting"
                    aria-pressed=move || app.auto_advance.get().to_string()
                    on:click=move |_| {
                        let on = !app.auto_advance.get_untracked();
                        app.set_auto_advance(on);
                        notify(app, if on { "Picking or rejecting now goes to the next photo" } else { "Staying on the photo after picking or rejecting" }.to_owned(), None);
                    }><IconView icon=Icon::Advance /></button>
            </Show>
            <button class="bar-btn" aria-label="Info" on:click=move |_| app.toggle_drawer(Drawer::Inspector)>
                <IconView icon=Icon::Info /></button>
            <Show when=editable>
                <button class="bar-btn text primary-text" on:click=move |_| app.view.set(View::Develop)>"Edit"</button>
            </Show>
        </header>
    }
}

/// Reject, stars, pick: for the photo shown, and only that one.
#[component]
pub fn CullBar(app: App) -> impl IntoView {
    let item = move || app.focused_item_tracked();
    let rating = move || item().map_or(0, |i| i.rating);
    let flag = move || item().map_or(Flag::None, |i| i.flag);
    let set_flag = move |wanted: Flag| {
        let Some(i) = app.focused_item() else { return };
        let on = i.flag != wanted;
        app.set_cull(i.id, i.rating, if on { wanted } else { Flag::None });
        let undo = CullUndo {
            id: i.id,
            rating: i.rating,
            flag: i.flag,
        };
        if on && app.auto_advance.get_untracked() && app.view.get_untracked() == View::Loupe {
            let what = if wanted == Flag::Pick {
                "Picked"
            } else {
                "Rejected"
            };
            let at = app.focus.get_untracked();
            app.move_focus(1);
            let end = at == app.focus.get_untracked();
            let text = if end {
                format!("{what}. That was the last one.")
            } else {
                what.to_owned()
            };
            notify(app, text, Some(undo));
        }
    };
    view! {
        <Show when=move || api::can_edit().get()>
            <div class="cull-bar" role="toolbar" aria-label="Rate this photo">
                <button class="reject" class:on=move || flag() == Flag::Reject aria-label="Reject"
                    aria-pressed=move || (flag() == Flag::Reject).to_string()
                    on:click=move |_| set_flag(Flag::Reject)><IconView icon=Icon::Close /></button>
                <div class="cull-stars">
                    {(1..=5u8).map(|n| view! {
                        <button class:on=move || { rating() >= n } aria-label=format!("{n} stars")
                            on:click=move |_| {
                                let Some(i) = app.focused_item() else { return };
                                app.set_cull(i.id, if i.rating == n { 0 } else { n }, i.flag);
                            }>"★"</button>
                    }).collect_view()}
                </div>
                <button class="pick" class:on=move || flag() == Flag::Pick aria-label="Pick"
                    aria-pressed=move || (flag() == Flag::Pick).to_string()
                    on:click=move |_| set_flag(Flag::Pick)><IconView icon=Icon::Pick /></button>
            </div>
        </Show>
    }
}
