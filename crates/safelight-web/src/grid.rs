//! Virtualized thumbnail grid: only rows near the viewport exist in the DOM, so 100k
//! photos scroll as smoothly as 100.

use leptos::html::Div;
use leptos::prelude::*;
use safelight_core::{Flag, GridItem};
use safelight_protocol::{GRID_EDGE, preview_url};

use crate::state::{App, View};
use crate::util::stars;

/// Rows rendered above and below the viewport.
const OVERSCAN_ROWS: usize = 3;
const PADDING: f64 = 8.0;

#[derive(Clone, PartialEq)]
struct Cell {
    index: usize,
    item: GridItem,
    cols: usize,
    size: u32,
}

#[component]
pub fn Grid(app: App) -> impl IntoView {
    let scroller = NodeRef::<Div>::new();
    let scroll_top = RwSignal::new(0.0_f64);
    let viewport = RwSignal::new((1200.0_f64, 800.0_f64));

    let measure = move || {
        if let Some(el) = scroller.get_untracked() {
            viewport.set((el.client_width() as f64, el.client_height() as f64));
        }
    };
    Effect::new(move |_| {
        if scroller.get().is_some() {
            measure();
        }
    });
    let resize = window_event_listener(leptos::ev::resize, move |_| measure());
    on_cleanup(move || resize.remove());

    // (columns, cell size)
    let layout = Memo::new(move |_| {
        let size = app.thumb.get();
        let width = viewport.get().0 - 2.0 * PADDING;
        let cols = ((width / size as f64).floor() as usize).max(1);
        (cols, size)
    });
    Effect::new(move |_| app.cols.set(layout.get().0));

    let total_height = move || {
        let (cols, size) = layout.get();
        let rows = app.items.with(Vec::len).div_ceil(cols);
        format!("{}px", rows as f64 * size as f64 + 2.0 * PADDING)
    };

    let visible = Memo::new(move |_| {
        let (cols, size) = layout.get();
        let cell = size as f64;
        let top = (scroll_top.get() - PADDING).max(0.0);
        let height = viewport.get().1;
        let first_row = ((top / cell).floor() as usize).saturating_sub(OVERSCAN_ROWS);
        let last_row = ((top + height) / cell).ceil() as usize + OVERSCAN_ROWS;
        app.items.with(|items| {
            let start = (first_row * cols).min(items.len());
            let end = (last_row * cols).min(items.len());
            items[start..end]
                .iter()
                .enumerate()
                .map(|(i, item)| Cell {
                    index: start + i,
                    item: item.clone(),
                    cols,
                    size,
                })
                .collect::<Vec<_>>()
        })
    });

    // Keep the focused photo on screen when it moves via the keyboard.
    Effect::new(move |_| {
        let Some(index) = app.focus.get() else { return };
        if app.view.get() != View::Grid {
            return;
        }
        let (cols, size) = layout.get();
        let Some(el) = scroller.get_untracked() else {
            return;
        };
        let row_top = (index / cols) as f64 * size as f64 + PADDING;
        let row_bottom = row_top + size as f64;
        let (top, height) = (el.scroll_top() as f64, el.client_height() as f64);
        if row_top < top {
            el.set_scroll_top((row_top - PADDING) as i32);
        } else if row_bottom > top + height {
            el.set_scroll_top((row_bottom - height + PADDING) as i32);
        }
    });

    view! {
        <div
            class="grid-scroll"
            node_ref=scroller
            on:scroll=move |_| {
                if let Some(el) = scroller.get_untracked() {
                    scroll_top.set(el.scroll_top() as f64);
                }
            }
        >
            <div class="grid-inner" style:height=total_height>
                <For
                    each=move || visible.get()
                    key=|c| (c.index, c.cols, c.size, c.item.id, c.item.rating, c.item.flag, c.item.color_label, c.item.preview_rev, c.item.edited)
                    children=move |c| view! { <Thumb app=app cell=c /> }
                />
            </div>
            <Show when=move || app.items.with(Vec::is_empty) && !app.loading.get()>
                <div class="empty">"No photos match."</div>
            </Show>
        </div>
    }
}

#[component]
fn Thumb(app: App, cell: Cell) -> impl IntoView {
    let Cell {
        index,
        item,
        cols,
        size,
    } = cell;
    let id = item.id;
    let left = PADDING + (index % cols) as f64 * size as f64;
    let top = PADDING + (index / cols) as f64 * size as f64;
    let src = preview_url(id, GRID_EDGE, item.preview_rev);

    let on_click = move |ev: web_sys::MouseEvent| {
        if ev.meta_key() || ev.ctrl_key() {
            app.selection.update(|s| {
                if !s.remove(&id) {
                    s.insert(id);
                }
            });
            app.focus.set(Some(index));
        } else if ev.shift_key() {
            let anchor = app.focus.get_untracked().unwrap_or(index);
            let (a, b) = (anchor.min(index), anchor.max(index));
            let ids = app
                .items
                .with_untracked(|v| v[a..=b].iter().map(|i| i.id).collect());
            app.selection.set(ids);
        } else {
            app.selection.update(|s| s.clear());
            app.focus.set(Some(index));
        }
    };

    let flag = match item.flag {
        Flag::Pick => Some(view! { <span class="badge pick" title="Pick">"⚑"</span> }.into_any()),
        Flag::Reject => {
            Some(view! { <span class="badge reject" title="Rejected">"✕"</span> }.into_any())
        }
        Flag::None => None,
    };
    let label = item
        .color_label
        .map(|l| view! { <span class=format!("label-dot {}", l.as_str())></span> });
    let rating =
        (item.rating > 0).then(|| view! { <span class="stars">{stars(item.rating)}</span> });
    let edited = item
        .edited
        .then(|| view! { <span class="badge edited" title="Edited">"◐"</span> });

    view! {
        <div
            class="thumb"
            class:focused=move || app.focus.get() == Some(index)
            class:selected=move || app.selection.with(|s| s.contains(&id))
            class:rejected=item.flag == Flag::Reject
            style:left=format!("{left}px")
            style:top=format!("{top}px")
            style:width=format!("{size}px")
            style:height=format!("{size}px")
            on:click=on_click
            on:dblclick=move |_| {
                app.focus.set(Some(index));
                app.view.set(View::Loupe);
            }
        >
            <img src=src decoding="async" draggable="false" alt="" />
            <div class="thumb-meta">{flag} {rating} {edited} {label}</div>
        </div>
    }
}
