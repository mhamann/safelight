//! Culling views, as in Lightroom:
//!
//! - **Compare (C):** the focused photo beside a candidate. The arrow keys step the
//!   candidate (through the selection, if two or more are selected; otherwise
//!   through the shoot); clicking a side makes it the one flags and ratings go to.
//! - **Survey (N):** the selected photos tiled to fill the screen. Click one to make
//!   it active; ✕ drops it from the selection (and the survey).
//!
//! In both, flags and ratings apply to the active photo only, not the selection.

use leptos::prelude::*;
use safelight_core::{Flag, GridItem, PhotoId};
use safelight_protocol::{GRID_EDGE, LOUPE_EDGE, preview_url};

use crate::grid::ThumbMeta;
use crate::state::App;

/// Indices of the selected photos, in grid order.
pub fn selected_indices(app: &App) -> Vec<usize> {
    let sel = app.selection.get();
    app.items.with(|items| {
        items
            .iter()
            .enumerate()
            .filter(|(_, i)| sel.contains(&i.id))
            .map(|(n, _)| n)
            .collect()
    })
}

/// The next photo after `from` (or before, for a negative `step`) among the
/// selection when it has two or more, else among all photos.
pub fn step(app: &App, from: usize, step: isize) -> Option<usize> {
    let sel = untrack(|| selected_indices(app));
    let n = app.items.with_untracked(Vec::len);
    if sel.len() >= 2 {
        let at = sel.iter().position(|&i| i == from).unwrap_or(0) as isize;
        let k = (at + step).rem_euclid(sel.len() as isize) as usize;
        Some(sel[k])
    } else if n > 0 {
        Some(((from as isize + step).rem_euclid(n as isize)) as usize)
    } else {
        None
    }
}

fn frame(item: GridItem, active: bool, on_click: impl Fn() + 'static) -> impl IntoView {
    let small = preview_url(item.id, GRID_EDGE, item.preview_rev);
    let large = preview_url(item.id, LOUPE_EDGE, item.preview_rev);
    let loaded = RwSignal::new(false);
    let rejected = item.flag == Flag::Reject;
    view! {
        <div class="cull-cell" class:active=active class:rejected=rejected
            on:click=move |_| on_click()>
            <div class="loupe-frame" style:background-image=format!("url(\"{small}\")")>
                <img src=large class:loaded=move || loaded.get()
                    on:load=move |_| loaded.set(true) draggable="false" alt="" />
            </div>
            <ThumbMeta item=item />
        </div>
    }
}

#[component]
pub fn Compare(app: App) -> impl IntoView {
    // Start with the next photo as the candidate.
    Effect::new(move |_| {
        let focus = app.focus.get();
        let candidate = app.compare_with.get_untracked();
        if let Some(f) = focus
            && (candidate.is_none() || candidate == Some(f))
        {
            app.compare_with.set(step(&app, f, 1).filter(|c| *c != f));
        }
    });
    view! {
        <div class="cull compare">
            {move || {
                let items = app.items.get();
                let (Some(left), right) = (app.focus.get(), app.compare_with.get()) else {
                    return view! { <div class="empty">"Nothing to compare."</div> }.into_any();
                };
                let side = |index: Option<usize>, active: bool| {
                    index.and_then(|i| items.get(i).cloned()).map(|item| {
                        frame(item, active, move || {
                            // Clicking the candidate makes it the active photo, and the
                            // other the candidate.
                            if !active && let Some(i) = index {
                                app.compare_with.set(app.focus.get_untracked());
                                app.focus.set(Some(i));
                            }
                        })
                    })
                };
                view! {
                    {side(Some(left), true)}
                    {side(right, false).map(|v| v.into_any()).unwrap_or_else(|| {
                        view! { <div class="empty">"No other photo."</div> }.into_any()
                    })}
                }
                .into_any()
            }}
        </div>
    }
}

/// Columns that show `n` photos (3:2) largest in a space `aspect` times as wide as high.
fn columns_for(n: usize, aspect: f64) -> usize {
    let size = |cols: usize| {
        let (w, h) = (aspect / cols as f64, 1.0 / n.div_ceil(cols) as f64);
        (w / 1.5).min(h)
    };
    (1..=n.max(1))
        .max_by(|a, b| size(*a).total_cmp(&size(*b)))
        .unwrap_or(1)
}

#[component]
pub fn Survey(app: App) -> impl IntoView {
    view! {
        <div class="cull survey" style=move || {
            // Columns so tiles stay near 3:2 in the space there is.
            let n = selected_indices(&app).len().max(1);
            let form = app.form.get();
            let cols = if form.touch {
                columns_for(n, if form.side { 1.9 } else { 0.62 })
            } else {
                (n as f64 * 1.4).sqrt().ceil().max(1.0) as usize
            };
            format!("grid-template-columns: repeat({cols}, minmax(0, 1fr));")
        }>
            {move || {
                let shown = selected_indices(&app);
                if shown.len() < 2 {
                    return view! {
                        <div class="empty">"Select two or more photos (⌘/Ctrl-click or ⇧-click) to survey them."</div>
                    }.into_any();
                }
                let focus = app.focus.get();
                let items = app.items.get();
                shown
                    .into_iter()
                    .filter_map(|i| items.get(i).cloned().map(|item| (i, item)))
                    .map(|(i, item)| {
                        let id: PhotoId = item.id;
                        view! {
                            <div class="survey-tile">
                                {frame(item, focus == Some(i), move || app.focus.set(Some(i)))}
                                <button class="survey-drop" title="Take out of the survey (deselect)"
                                    on:click=move |ev| {
                                        ev.stop_propagation();
                                        app.selection.update(|s| { s.remove(&id); });
                                    }>"✕"</button>
                            </div>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surveys_fill_the_screen_whichever_way_it_is_held() {
        // An upright phone stacks a few and pairs up more.
        assert_eq!(columns_for(3, 0.62), 1);
        assert_eq!(columns_for(6, 0.62), 2);
        // On its side they go across.
        assert_eq!(columns_for(3, 1.9), 2);
        assert_eq!(columns_for(6, 1.9), 3);
        assert_eq!(columns_for(1, 0.62), 1);
    }
}
