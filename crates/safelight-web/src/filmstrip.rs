//! Filmstrip: the photos in the current scope (exactly what the grid shows, in the same
//! order) in a strip under Loupe and Develop. Virtualized like the grid: only cells near
//! the viewport exist, so a 100k-photo scope costs the same as 100. Thumbnails are the
//! grid's cached previews, so the strip adds no server work.

use leptos::html::Div;
use leptos::prelude::*;
use safelight_core::{Flag, PhotoId};
use safelight_protocol::{GRID_EDGE, Request, preview_url};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use crate::grid::ThumbMeta;
use crate::state::{App, Source, View};
use crate::util::{SteadyImg, base_name, keep_in_view, visible_span};

/// Width of one cell (thumbnail plus gap).
pub const CELL: f64 = 96.0;
const OVERSCAN: usize = 6;
const PADDING: f64 = 6.0;
const STORAGE_KEY: &str = "safelight.filmstrip";
/// Prefetch neighbors once the focus has rested this long (arrowing through quickly
/// shouldn't queue work for photos the user flies past).
const PREFETCH_MS: i32 = 350;

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

/// Whether the filmstrip was open last time (open by default).
pub fn remembered_open() -> bool {
    storage()
        .and_then(|s| s.get_item(STORAGE_KEY).ok()?)
        .is_none_or(|v| v != "closed")
}

pub fn remember_open(open: bool) {
    if let Some(s) = storage() {
        let _ = s.set_item(STORAGE_KEY, if open { "open" } else { "closed" });
    }
}

/// Where the photos are from: the folder, collection... picked in the library.
pub fn source_name(app: App) -> String {
    match app.source.get() {
        Source::All => "All Photographs".to_owned(),
        Source::Picks => "Picks".to_owned(),
        Source::Rejects => "Rejected".to_owned(),
        Source::Folder(path) => base_name(&path).to_owned(),
        Source::Keyword(k) => k.rsplit('/').next().unwrap_or(&k).to_owned(),
        Source::Collection(id) => app
            .sidebar
            .with(|s| {
                s.as_ref()
                    .and_then(|s| s.collections.iter().find(|c| c.id == id))
                    .map(|c| c.name.clone())
            })
            .unwrap_or_else(|| "Collection".to_owned()),
    }
}

/// What the scope is, for the strip's label.
fn scope_name(app: App) -> String {
    let source = source_name(app);
    let search = app.search.get();
    let min = app.min_rating.get();
    let mut label = source;
    if !search.trim().is_empty() {
        label.push_str(&format!(" · “{}”", search.trim()));
    }
    if min > 0 {
        label.push_str(&format!(" · ≥{}", crate::util::stars(min)));
    }
    label
}

#[derive(Clone, PartialEq)]
struct Cell {
    index: usize,
    item: safelight_core::GridItem,
}

#[component]
pub fn Filmstrip(app: App) -> impl IntoView {
    let scroller = NodeRef::<Div>::new();
    let scroll_left = RwSignal::new(0.0_f64);
    let width = RwSignal::new(1200.0_f64);

    let measure = move || {
        if let Some(el) = scroller.get_untracked() {
            width.set(el.client_width() as f64);
            scroll_left.set(el.scroll_left() as f64);
        }
    };
    // The strip's width changes with the window and with the panels beside it (the
    // inspector shows in Loupe, not Develop), so watch the element itself.
    type Observer = (web_sys::ResizeObserver, Closure<dyn FnMut()>);
    let observer = StoredValue::new_local(None::<Observer>);
    let disconnect = move || {
        if let Some((ro, _)) = observer.try_update_value(Option::take).flatten() {
            ro.disconnect();
        }
    };
    Effect::new(move |_| {
        let Some(el) = scroller.get() else { return };
        disconnect();
        measure();
        let cb = Closure::<dyn FnMut()>::new(measure);
        if let Ok(ro) = web_sys::ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            ro.observe(&el);
            observer.set_value(Some((ro, cb)));
        }
    });
    on_cleanup(disconnect);

    let visible = Memo::new(move |_| {
        let (first, last) = visible_span(scroll_left.get() - PADDING, width.get(), CELL, OVERSCAN);
        app.items.with(|items| {
            let (start, end) = (first.min(items.len()), last.min(items.len()));
            items[start..end]
                .iter()
                .enumerate()
                .map(|(i, item)| Cell {
                    index: start + i,
                    item: item.clone(),
                })
                .collect::<Vec<_>>()
        })
    });
    let total_width = move || {
        format!(
            "{}px",
            app.items.with(Vec::len) as f64 * CELL + 2.0 * PADDING
        )
    };

    // Keep the focused photo in view, re-centering only when it nears an edge.
    Effect::new(move |_| {
        let Some(index) = app.focus.get() else { return };
        app.filmstrip.track();
        let Some(el) = scroller.get() else { return };
        let target = keep_in_view(
            PADDING + index as f64 * CELL,
            CELL,
            el.scroll_left() as f64,
            el.client_width() as f64,
            2.0 * CELL,
        );
        if let Some(left) = target {
            el.set_scroll_left(left as i32);
            scroll_left.set(el.scroll_left() as f64);
        }
    });

    // Develop: once the focus rests, warm up the neighbors so stepping to them is quick
    // (the server decodes the raw for its scene cache; the browser caches the proxy).
    let prefetch_ticket = StoredValue::new(0u32);
    Effect::new(move |_| {
        let Some(index) = app.focus.get() else { return };
        if app.view.get() != View::Develop {
            return;
        }
        let ticket = prefetch_ticket.get_value().wrapping_add(1);
        prefetch_ticket.set_value(ticket);
        crate::util::set_timeout(PREFETCH_MS, move || {
            if prefetch_ticket.try_get_value() != Some(ticket)
                || app.view.try_get_untracked() != Some(View::Develop)
            {
                return;
            }
            let neighbors: Vec<PhotoId> = app.items.with_untracked(|items| {
                [index + 1, index.wrapping_sub(1)]
                    .iter()
                    .filter_map(|&i| items.get(i).map(|it| it.id))
                    .collect()
            });
            for id in neighbors {
                leptos::task::spawn_local(async move {
                    let _ = crate::api::request(Request::GetDevelop { id }).await;
                });
                if crate::develop_view::gpu_preferred() {
                    crate::gpu::prefetch_proxy(id);
                }
            }
        });
    });

    // A vertical wheel scrolls the strip sideways.
    let on_wheel = move |ev: web_sys::WheelEvent| {
        let Some(el) = scroller.get_untracked() else {
            return;
        };
        let (dx, dy) = (ev.delta_x(), ev.delta_y());
        if dy.abs() > dx.abs() {
            let scale = match ev.delta_mode() {
                1 => 16.0,       // lines
                2 => CELL * 8.0, // pages
                _ => 1.0,
            };
            el.set_scroll_left(el.scroll_left() + (dy * scale) as i32);
            ev.prevent_default();
        }
    };

    let toggle = move |_| {
        app.filmstrip.update(|o| *o = !*o);
        remember_open(app.filmstrip.get_untracked());
    };

    view! {
        <section class="filmstrip" class:closed=move || !app.filmstrip.get()>
            <header class="filmstrip-bar">
                <button class="filmstrip-toggle" title="Show / hide the filmstrip (F6)" on:click=toggle>
                    {move || if app.filmstrip.get() { "▾" } else { "▴" }}
                </button>
                <span class="filmstrip-scope">{move || scope_name(app)}</span>
                <span class="filmstrip-count">
                    {move || {
                        let n = app.items.with(Vec::len);
                        let sel = app.selection.with(|s| s.len());
                        let pos = app.focus.get().map(|i| format!("{} / {n}", i + 1))
                            .unwrap_or_else(|| format!("{n} photos"));
                        if sel > 1 { format!("{pos} · {sel} selected") } else { pos }
                    }}
                </span>
            </header>
            <Show when=move || app.filmstrip.get() || app.form.get().phone>
                <div
                    class="filmstrip-scroll"
                    node_ref=scroller
                    on:scroll=move |_| {
                        if let Some(el) = scroller.get_untracked() {
                            scroll_left.set(el.scroll_left() as f64);
                        }
                    }
                    on:wheel=on_wheel
                >
                    <div class="filmstrip-inner" style:width=total_width>
                        <For
                            each=move || visible.get()
                            // Keyed by place and photo only: a changed rating or preview
                            // updates the cell in place instead of rebuilding it (which
                            // blanked its picture: the flicker after every edit).
                            key=|c| (c.index, c.item.id)
                            children=move |c| view! { <StripCell app=app cell=c /> }
                        />
                    </div>
                </div>
            </Show>
        </section>
    }
}

#[component]
fn StripCell(app: App, cell: Cell) -> impl IntoView {
    let Cell { index, item } = cell;
    let id = item.id;
    let left = PADDING + index as f64 * CELL;
    // This photo as it is now (rating, flag, preview...).
    let live = Memo::new(move |_| {
        app.items
            .with(|v| v.get(index).filter(|i| i.id == id).cloned())
            .unwrap_or_else(|| item.clone())
    });
    let src = Signal::derive(move || preview_url(id, GRID_EDGE, live.with(|i| i.preview_rev)));
    let rejected = move || live.with(|i| i.flag == Flag::Reject);
    view! {
        <div
            class="strip-cell"
            class:focused=move || app.focus.get() == Some(index)
            class:selected=move || app.selection.with(|s| s.contains(&id))
            class:rejected=rejected
            style:left=format!("{left}px")
            style:width=format!("{CELL}px")
            on:click=move |ev| {
                if app.form.get_untracked().touch {
                    // (Just goes there: what's selected stays, to sync the edit to.)
                    app.focus.set(Some(index));
                } else {
                    app.click_photo(index, &ev)
                }
            }
        >
            <SteadyImg src=src />
            {move || view! { <ThumbMeta item=live.get() /> }}
        </div>
    }
}
