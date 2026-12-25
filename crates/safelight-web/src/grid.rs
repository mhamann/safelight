//! Virtualized thumbnail grid: only rows near the viewport exist in the DOM, so 100k
//! photos scroll as smoothly as 100.

use leptos::html::Div;
use leptos::prelude::*;
use safelight_core::{Flag, GridItem, PhotoFilter, PhotoId};
use safelight_protocol::{GRID_EDGE, preview_url};

use crate::state::{App, View};
use crate::util::{self, stars, visible_span};

/// Rows rendered above and below the viewport.
const OVERSCAN_ROWS: usize = 3;
const PADDING: f64 = 8.0;
/// Rows on touch screens are this high for their columns' width: most photos are wider
/// than high, and square cells left a third of a small screen empty.
const TOUCH_ROW: f64 = 0.76;

#[derive(Clone, PartialEq)]
struct Cell {
    index: usize,
    item: GridItem,
    cols: usize,
    size: u32,
    height: f64,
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
        if width < 600.0 || app.form.get().touch {
            // Touch screens: at least two columns, filling the width.
            let cols = ((width / size as f64).round() as usize).max(2);
            return (cols, (width / cols as f64).floor().max(60.0) as u32);
        }
        let cols = ((width / size as f64).floor() as usize).max(1);
        (cols, size)
    });
    Effect::new(move |_| app.cols.set(layout.get().0));
    let row_height = Memo::new(move |_| {
        let size = layout.get().1 as f64;
        if app.form.get().touch {
            (size * TOUCH_ROW).round()
        } else {
            size
        }
    });

    let total_height = move || {
        let rows = app.items.with(Vec::len).div_ceil(layout.get().0);
        format!("{}px", rows as f64 * row_height.get() + 2.0 * PADDING)
    };

    let visible = Memo::new(move |_| {
        let (cols, size) = layout.get();
        let cell = row_height.get();
        let top = (scroll_top.get() - PADDING).max(0.0);
        let height = viewport.get().1;
        let (first_row, last_row) = visible_span(top, height, cell, OVERSCAN_ROWS);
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
                    height: cell,
                })
                .collect::<Vec<_>>()
        })
    });

    // Photos come and go around what's being looked at (an import, a scan): the first
    // one in view stays where it is. At the top, new ones show.
    let anchor = StoredValue::new(None::<(PhotoId, f64, PhotoFilter)>);
    let note_anchor = move || {
        let (cols, top) = (layout.get_untracked().0, scroll_top.get_untracked());
        let height = row_height.get_untracked();
        let row = ((top - PADDING) / height).floor().max(0.0);
        let first = app
            .items
            .with_untracked(|v| v.get(row as usize * cols).map(|i| i.id));
        anchor.set_value(
            first
                .filter(|_| top > height / 2.0)
                .map(|id| (id, top - row * height, app.filter_untracked())),
        );
    };
    Effect::new(move |_| {
        app.items.track();
        let Some((id, below, filter)) = anchor.get_value() else {
            return;
        };
        // (Another folder or order is another place.)
        if filter != app.filter_untracked() {
            anchor.set_value(None);
            return;
        }
        let index = app
            .items
            .with_untracked(|v| v.iter().position(|i| i.id == id));
        if let (Some(index), Some(el)) = (index, scroller.get_untracked()) {
            let row = index / layout.get_untracked().0;
            let top = (row as f64 * row_height.get_untracked() + below).round() as i32;
            if (el.scroll_top() - top).abs() > 1 {
                el.set_scroll_top(top);
            }
        }
    });

    // Keep the focused photo on screen when it moves via the keyboard. (Not when others
    // came in before it: it's the same photo.)
    Effect::new(move |was: Option<Option<(PhotoId, View)>>| {
        let view = app.view.get();
        let index = app.focus.get();
        let now = index
            .and_then(|i| app.items.with_untracked(|v| v.get(i).map(|i| i.id)))
            .map(|id| (id, view));
        let Some(index) = index else { return now };
        if view != View::Grid || was == Some(now) {
            return now;
        }
        let cols = layout.get().0;
        let Some(el) = scroller.get_untracked() else {
            return now;
        };
        let row_top = (index / cols) as f64 * row_height.get() + PADDING;
        let row_bottom = row_top + row_height.get();
        let (top, height) = (el.scroll_top() as f64, el.client_height() as f64);
        if row_top < top {
            el.set_scroll_top((row_top - PADDING) as i32);
        } else if row_bottom > top + height {
            el.set_scroll_top((row_bottom - height + PADDING) as i32);
        }
        now
    });

    view! {
        <div
            class="grid-scroll"
            node_ref=scroller
            on:scroll=move |_| {
                if let Some(el) = scroller.get_untracked() {
                    scroll_top.set(el.scroll_top() as f64);
                    note_anchor();
                }
            }
        >
            <div class="grid-inner" style:height=total_height>
                <For
                    each=move || visible.get()
                    // Keyed by place and photo only: changes update a cell in place
                    // (rebuilding it blanked its picture).
                    key=|c| (c.index, c.cols, c.size, c.height as u32, c.item.id)
                    children=move |c| view! { <Thumb app=app cell=c /> }
                />
            </div>
            <Show when=move || app.items.with(Vec::is_empty) && !app.loading.get()>
                <div class="empty">"No photos match."</div>
            </Show>
        </div>
    }
}

/// The drag-and-drop type carrying photo ids (comma-separated).
pub const DRAG_TYPE: &str = "application/x-safelight-photos";

/// The photo ids a drop carries, if it's photos.
pub fn dropped_ids(ev: &web_sys::DragEvent) -> Option<Vec<safelight_core::PhotoId>> {
    let data = ev.data_transfer()?.get_data(DRAG_TYPE).ok()?;
    let ids: Vec<_> = data.split(',').filter_map(|s| s.parse().ok()).collect();
    (!ids.is_empty()).then_some(ids)
}

/// Whether a drag carries photos (its data isn't readable until the drop).
pub fn dragging_photos(ev: &web_sys::DragEvent) -> bool {
    ev.data_transfer()
        .is_some_and(|dt| dt.types().includes(&DRAG_TYPE.into(), 0))
}

/// How long a press selects instead of opening (ms).
const LONG_PRESS_MS: i32 = 450;

#[component]
fn Thumb(app: App, cell: Cell) -> impl IntoView {
    let Cell {
        index,
        item,
        cols,
        size,
        height,
    } = cell;
    let id = item.id;
    let left = PADDING + (index % cols) as f64 * size as f64;
    let top = PADDING + (index / cols) as f64 * height;
    // This photo as it is now (rating, flag, preview...).
    let live = Memo::new(move |_| {
        app.items
            .with(|v| v.get(index).filter(|i| i.id == id).cloned())
            .unwrap_or_else(|| item.clone())
    });
    let src = Signal::derive(move || preview_url(id, GRID_EDGE, live.with(|i| i.preview_rev)));
    let rejected = move || live.with(|i| i.flag == Flag::Reject);
    // A touch in progress (its ticket; 0: none), where it started, whether the last
    // pointer was a finger or pen, and whether it became a long press.
    let pressing = StoredValue::new(0u32);
    let start = StoredValue::new((0i32, 0i32));
    let touch = StoredValue::new(false);
    let long_pressed = StoredValue::new(false);
    // The press began here. (A finger lifting from a view that has just gone clicks
    // whatever is under it now.)
    let pressed_here = StoredValue::new(false);

    view! {
        <div
            class="thumb"
            class:focused=move || app.focus.get() == Some(index)
            class:selected=move || app.selection.with(|s| s.contains(&id))
            class:rejected=rejected
            style:left=format!("{left}px")
            style:top=format!("{top}px")
            style:width=format!("{size}px")
            style:height=format!("{height}px")
            // Touch: a tap opens the photo, a long press selects it (a mouse clicks to
            // select and double-clicks to open).
            on:pointerdown=move |ev: web_sys::PointerEvent| {
                let by_touch = ev.pointer_type() != "mouse";
                touch.set_value(by_touch);
                long_pressed.set_value(false);
                pressed_here.set_value(true);
                if !by_touch {
                    return;
                }
                start.set_value((ev.client_x(), ev.client_y()));
                let ticket = pressing.get_value().wrapping_add(1).max(1);
                pressing.set_value(ticket);
                util::set_timeout(LONG_PRESS_MS, move || {
                    // (The cell may be gone by now: scrolled away.)
                    if pressing.try_get_value() == Some(ticket) {
                        pressing.set_value(0);
                        long_pressed.set_value(true);
                        app.selecting.set(true);
                        app.toggle_select(index);
                        util::buzz();
                    }
                });
            }
            on:pointermove=move |ev: web_sys::PointerEvent| {
                let (x, y) = start.get_value();
                let moved = (ev.client_x() - x).abs().max((ev.client_y() - y).abs());
                if pressing.get_value() != 0 && moved > 10 {
                    pressing.set_value(0);
                }
            }
            on:pointerup=move |_| pressing.set_value(0)
            on:pointercancel=move |_| pressing.set_value(0)
            on:contextmenu=move |ev| {
                if touch.get_value() {
                    ev.prevent_default();
                }
            }
            // Drag onto a collection or keyword in the sidebar: this photo, or the
            // selection if it's part of it.
            // (Not by touch: a long press there picks the photo.)
            draggable=move || (!app.form.get().touch).to_string()
            on:dragstart=move |ev: web_sys::DragEvent| {
                let ids: Vec<safelight_core::PhotoId> = app.selection.with_untracked(|s| {
                    if s.contains(&id) { s.iter().copied().collect() } else { vec![id] }
                });
                if let Some(dt) = ev.data_transfer() {
                    let list = ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
                    let _ = dt.set_data(DRAG_TYPE, &list);
                    dt.set_effect_allowed("copy");
                }
            }
            on:click=move |ev| {
                if !pressed_here.get_value() {
                    return;
                }
                pressed_here.set_value(false);
                // (An iPad's trackpad clicks as a finger taps.)
                if !touch.get_value() && !app.form.get_untracked().touch {
                    app.click_photo(index, &ev);
                } else if !long_pressed.get_value() {
                    if app.selecting.get_untracked() {
                        app.toggle_select(index);
                    } else {
                        app.open_photo(index);
                    }
                }
                long_pressed.set_value(false);
            }
            on:dblclick=move |_| {
                if !touch.get_value() && !app.form.get_untracked().touch {
                    app.open_photo(index);
                }
            }
        >
            <crate::util::SteadyImg src=src />
            {move || view! { <ThumbMeta item=live.get() /> }}
            <Show when=move || app.selecting.get()>
                <span class="tick" class:on=move || app.selection.with(|s| s.contains(&id))>
                    <crate::icons::IconView icon=crate::icons::Icon::Check />
                </span>
            </Show>
        </div>
    }
}

/// A video's length: `0:42`, `12:05`, `1:02:03`.
pub fn duration_label(seconds: f32) -> String {
    let s = seconds.round().max(0.0) as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The badges over a thumbnail: flag, rating, edited, video length, color label.
#[component]
pub fn ThumbMeta(item: GridItem) -> impl IntoView {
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
    let video = item.duration.map(|d| {
        view! { <span class="badge video" title="Video">{format!("▶ {}", duration_label(d))}</span> }
    });

    view! { <div class="thumb-meta">{flag} {rating} {edited} {video} {label}</div> }
}
