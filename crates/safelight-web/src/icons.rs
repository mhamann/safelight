//! The touch layouts' icons: 24×24 line drawings that take the text's color.

use leptos::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Back,
    Undo,
    Redo,
    Before,
    More,
    Menu,
    Search,
    Upload,
    Filter,
    Info,
    Close,
    Check,
    Advance,
    Pick,
    Star,
    Histogram,
    Compare,
    Light,
    Color,
    Effects,
    Crop,
    Masks,
    Heal,
    Curve,
    Mixer,
    Grading,
    Detail,
    Presets,
    History,
}

fn drawing(icon: Icon) -> &'static str {
    match icon {
        Icon::Back => r#"<path d="M15 5l-7 7 7 7"/>"#,
        Icon::Undo => r#"<path d="M8 5L4 9l4 4"/><path d="M4 9h10a5.5 5.5 0 010 11h-4"/>"#,
        Icon::Redo => r#"<path d="M16 5l4 4-4 4"/><path d="M20 9H10a5.5 5.5 0 000 11h4"/>"#,
        Icon::Before => {
            r#"<rect x="4" y="5" width="16" height="14" rx="2"/><path d="M12 3v18"/><path d="M12 5h6a2 2 0 012 2v10a2 2 0 01-2 2h-6z" fill="currentColor" stroke="none" opacity=".45"/>"#
        }
        Icon::More => {
            r#"<g fill="currentColor" stroke="none"><circle cx="5.5" cy="12" r="1.7"/><circle cx="12" cy="12" r="1.7"/><circle cx="18.5" cy="12" r="1.7"/></g>"#
        }
        Icon::Menu => r#"<path d="M4 7h16M4 12h16M4 17h16"/>"#,
        Icon::Search => r#"<circle cx="10.5" cy="10.5" r="6"/><path d="M15 15l5 5"/>"#,
        Icon::Upload => {
            r#"<path d="M12 15V4M7.5 8.5L12 4l4.5 4.5"/><path d="M4.5 14v4.5A1.5 1.5 0 006 20h12a1.5 1.5 0 001.5-1.5V14"/>"#
        }
        Icon::Filter => r#"<path d="M4 7h16M7 12h10M10 17h4"/>"#,
        Icon::Info => {
            r#"<circle cx="12" cy="12" r="8.5"/><path d="M12 11v5"/><circle cx="12" cy="8" r=".6" fill="currentColor"/>"#
        }
        Icon::Close => r#"<path d="M6 6l12 12M18 6L6 18"/>"#,
        Icon::Check => r#"<path d="M5 12.5l4.5 4.5L19 7.5"/>"#,
        Icon::Advance => r#"<path d="M4 6l7 6-7 6zM12 6l7 6-7 6z"/><path d="M20.5 6v12"/>"#,
        Icon::Pick => r#"<path d="M6 21V4"/><path d="M6 5h11l-2.5 4L17 13H6"/>"#,
        Icon::Star => {
            r#"<path d="M12 3.8l2.5 5.2 5.7.8-4.1 4 1 5.7-5.1-2.7-5.1 2.7 1-5.7-4.1-4 5.7-.8z"/>"#
        }
        Icon::Histogram => {
            r#"<path d="M4 19V5M4 19h16"/><path d="M6 19c2-1 2.5-9 5-9s2.5 5 4.5 5 2 3 4 4"/>"#
        }
        Icon::Compare => {
            r#"<rect x="3.5" y="6" width="7.5" height="12" rx="1"/><rect x="13" y="6" width="7.5" height="12" rx="1"/>"#
        }
        Icon::Light => {
            r#"<circle cx="12" cy="12" r="4"/><path d="M12 3v2.5M12 18.5V21M3 12h2.5M18.5 12H21M5.6 5.6l1.8 1.8M16.6 16.6l1.8 1.8M18.4 5.6l-1.8 1.8M7.4 16.6l-1.8 1.8"/>"#
        }
        Icon::Color => {
            r#"<path d="M14 14.5V5.5a2 2 0 00-4 0v9a4 4 0 104 0z"/><path d="M12 9v8"/><circle cx="12" cy="17.7" r="1.3" fill="currentColor"/>"#
        }
        Icon::Effects => {
            r#"<path d="M11 4l1.7 4.8L17.5 10.5l-4.8 1.7L11 17l-1.7-4.8L4.5 10.5l4.8-1.7z"/><path d="M18 15l.8 2.2L21 18l-2.2.8L18 21l-.8-2.2L15 18l2.2-.8z"/>"#
        }
        Icon::Crop => r#"<path d="M7 3v14h14"/><path d="M3 7h14v14"/>"#,
        Icon::Masks => {
            r#"<circle cx="12" cy="12" r="8.5" stroke-dasharray="3 2.6"/><circle cx="12" cy="12" r="4" fill="currentColor" stroke="none" opacity=".6"/>"#
        }
        Icon::Heal => {
            r#"<rect x="2.5" y="8" width="19" height="8" rx="4" transform="rotate(-45 12 12)"/><path d="M12 10v4M10 12h4"/>"#
        }
        Icon::Curve => {
            r#"<rect x="4" y="4" width="16" height="16" rx="1.5"/><path d="M4 20C11 19 13 5 20 4"/>"#
        }
        Icon::Mixer => {
            r#"<path d="M6 4v16M12 4v16M18 4v16"/><g fill="var(--panel)"><circle cx="6" cy="14" r="2.2"/><circle cx="12" cy="8" r="2.2"/><circle cx="18" cy="15" r="2.2"/></g>"#
        }
        Icon::Grading => {
            r#"<circle cx="12" cy="8.5" r="4.7"/><circle cx="8.3" cy="15" r="4.7"/><circle cx="15.7" cy="15" r="4.7"/>"#
        }
        Icon::Detail => r#"<path d="M12 5l8 14H4z"/><path d="M12 11l3.4 6H8.6z"/>"#,
        Icon::Presets => {
            r#"<path d="M5 8V5.5A1.5 1.5 0 016.5 4h11A1.5 1.5 0 0119 5.5V8"/><rect x="4" y="8" width="16" height="12" rx="1.5"/><path d="M9 14h6"/>"#
        }
        Icon::History => {
            r#"<path d="M4.5 8A8.5 8.5 0 113.6 13"/><path d="M4 4v4.5h4.5"/><path d="M12 8v4.5l3 2"/>"#
        }
    }
}

#[component]
pub fn IconView(icon: Icon) -> impl IntoView {
    view! {
        <svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor"
            stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"
            aria-hidden="true" inner_html=drawing(icon)></svg>
    }
}
