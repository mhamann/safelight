//! Single-photo view. Shows the (already cached) grid thumbnail instantly, scaled up,
//! with the large preview fading in on top, and prefetches the neighbors so arrowing
//! through a shoot never waits on the network.

use leptos::prelude::*;
use safelight_protocol::{GRID_EDGE, LOUPE_EDGE, preview_url};

use crate::state::{App, View};

#[component]
pub fn Loupe(app: App) -> impl IntoView {
    let item = Memo::new(move |_| {
        app.focus
            .get()
            .and_then(|i| app.items.with(|v| v.get(i).cloned()))
    });

    // Prefetch the next and previous large previews.
    Effect::new(move |_| {
        let Some(index) = app.focus.get() else { return };
        app.items.with_untracked(|items| {
            for neighbor in [index + 1, index.wrapping_sub(1), index + 2] {
                if let Some(it) = items.get(neighbor)
                    && let Ok(img) = web_sys::HtmlImageElement::new()
                {
                    img.set_src(&preview_url(it.id, LOUPE_EDGE, it.preview_rev));
                }
            }
        });
    });

    view! {
        <div class="loupe" on:dblclick=move |_| app.view.set(View::Grid)>
            {move || {
                item.get()
                    .map(|it| {
                        let small = preview_url(it.id, GRID_EDGE, it.preview_rev);
                        let large = preview_url(it.id, LOUPE_EDGE, it.preview_rev);
                        let loaded = RwSignal::new(false);
                        if it.duration.is_some() {
                            // Videos play here (streamed, seekable); the poster shows first.
                            return view! {
                                <div class="loupe-frame video" on:dblclick=|ev| ev.stop_propagation()>
                                    <video
                                        src=format!("/video/{}", it.id)
                                        poster=large
                                        controls
                                        playsinline
                                        preload="metadata"
                                    ></video>
                                </div>
                            }.into_any();
                        }
                        view! {
                            <div class="loupe-frame" style:background-image=format!("url(\"{small}\")")>
                                <img
                                    src=large
                                    class:loaded=move || loaded.get()
                                    on:load=move |_| loaded.set(true)
                                    draggable="false"
                                    alt=""
                                />
                            </div>
                        }.into_any()
                    })
            }}
        </div>
    }
}
