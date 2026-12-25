//! Develop on phones and tablets: the desktop's panel, one section at a time.
//!
//! The photo gets the space; a rail at the thumb picks the section whose controls show
//! in the tray (the same sections, in the same component, as the desktop's long panel:
//! the stylesheet shows only the active one). Tapping the active section again closes
//! the tray. Crop, Masks and Heal are tools: while their section is open, a finger on
//! the photo works them.

use leptos::prelude::*;
use safelight_pipeline::histogram::Histogram;
use safelight_protocol::DevelopSettings;

use crate::icons::{Icon, IconView};
use crate::state::{App, DevelopCommand, View};

/// A section of Develop's controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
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
    /// Copy, paste, sync, reset...: opened from the top bar, not the rail.
    More,
}

impl Section {
    /// Those on the rail, most used first.
    pub const RAIL: [Section; 12] = [
        Section::Light,
        Section::Color,
        Section::Effects,
        Section::Crop,
        Section::Masks,
        Section::Heal,
        Section::Curve,
        Section::Mixer,
        Section::Grading,
        Section::Detail,
        Section::Presets,
        Section::History,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Section::Light => "Light",
            Section::Color => "Color",
            Section::Effects => "Effects",
            Section::Crop => "Crop",
            Section::Masks => "Masks",
            Section::Heal => "Heal",
            Section::Curve => "Curve",
            Section::Mixer => "Mixer",
            Section::Grading => "Grading",
            Section::Detail => "Detail",
            Section::Presets => "Presets",
            Section::History => "History",
            Section::More => "More",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Section::Light => Icon::Light,
            Section::Color => Icon::Color,
            Section::Effects => Icon::Effects,
            Section::Crop => Icon::Crop,
            Section::Masks => Icon::Masks,
            Section::Heal => Icon::Heal,
            Section::Curve => Icon::Curve,
            Section::Mixer => Icon::Mixer,
            Section::Grading => Icon::Grading,
            Section::Detail => Icon::Detail,
            Section::Presets => Icon::Presets,
            Section::History => Icon::History,
            Section::More => Icon::More,
        }
    }

    /// Whether a finger on the photo works this section's tool (rather than moving the
    /// view).
    pub fn is_tool(self) -> bool {
        matches!(self, Section::Crop | Section::Masks | Section::Heal)
    }

    /// Needs more room than four sliders.
    fn is_tall(self) -> bool {
        matches!(
            self,
            Section::Curve | Section::Masks | Section::Presets | Section::History | Section::More
        )
    }

    /// Whether the edit changes anything in this section (a dot on the rail says so).
    pub fn edited(self, s: &DevelopSettings) -> bool {
        let d = DevelopSettings::default();
        match self {
            Section::Light => {
                (s.exposure, s.contrast, s.highlights) != (d.exposure, d.contrast, d.highlights)
                    || (s.shadows, s.whites, s.blacks) != (d.shadows, d.whites, d.blacks)
            }
            Section::Color => {
                s.white_balance != d.white_balance || s.profile != d.profile || s.look != d.look
            }
            Section::Effects => {
                (
                    s.clarity,
                    s.dehaze,
                    s.vibrance,
                    s.saturation,
                    s.detail.texture,
                ) != (
                    d.clarity,
                    d.dehaze,
                    d.vibrance,
                    d.saturation,
                    d.detail.texture,
                )
            }
            Section::Crop => s.crop != d.crop,
            Section::Masks => !s.masks.is_empty(),
            Section::Heal => !s.spots.is_empty(),
            Section::Curve => s.curves != d.curves,
            Section::Mixer => s.hsl != d.hsl,
            Section::Grading => s.color_grading != d.color_grading,
            Section::Detail => {
                let mut detail = s.detail;
                detail.texture = d.detail.texture;
                detail != d.detail || s.lens_correction != d.lens_correction
            }
            Section::Presets | Section::History | Section::More => false,
        }
    }
}

/// Go to a section from the rail: the one that's open closes (or reopens) the tray.
fn choose(app: App, section: Section) {
    if app.section.get_untracked() == section {
        app.tray_open.update(|o| *o = !*o);
    } else {
        app.section.set(section);
        app.tray_open.set(true);
    }
    app.strip_open.set(false);
}

/// Classes for `.develop` that size the tray.
pub fn tray_class(app: App) -> impl Fn() -> &'static str {
    // (Upright tablets show sliders two abreast: eight bands and their tabs are what
    // doesn't fit the usual height there.)
    let tall = move || {
        let (section, form) = (app.section.get(), app.form.get());
        section.is_tall() || (section == Section::Mixer && !form.phone)
    };
    move || match (app.tray_open.get(), tall()) {
        (false, _) => "develop tray-closed",
        (true, true) => "develop tray-tall",
        (true, false) => "develop",
    }
}

/// The sections, along the bottom or up the right side.
#[component]
pub fn Rail(app: App, settings: RwSignal<DevelopSettings>) -> impl IntoView {
    view! {
        <nav class="rail" aria-label="Adjustments">
            {Section::RAIL.into_iter().map(|section| {
                let edited = Memo::new(move |_| settings.with(|s| section.edited(s)));
                let on = move || app.section.get() == section;
                view! {
                    <button class:on=on class:open=move || on() && app.tray_open.get()
                        aria-pressed=move || on().to_string()
                        aria-label=move || format!("{}{}", section.label(),
                            if edited.get() { ", edited" } else { "" })
                        on:click=move |_| choose(app, section)>
                        <IconView icon=section.icon() />
                        <span>{section.label()}</span>
                        <Show when=move || edited.get()><i class="edit-dot"></i></Show>
                    </button>
                }
            }).collect_view()}
        </nav>
    }
}

/// Where you are, undo/redo, before/after, and the rest.
#[component]
pub fn TopBar(app: App, can_undo: Signal<bool>, can_redo: Signal<bool>) -> impl IntoView {
    view! {
        <header class="touch-bar develop-bar">
            <button class="bar-btn" aria-label="Back to the photo"
                on:click=move |_| app.view.set(View::Loupe)><IconView icon=Icon::Back /></button>
            <crate::shell::PhotoCount app=app />
            <span class="spacer"></span>
            <button class="bar-btn" aria-label="Undo" disabled=move || !can_undo.get()
                on:click=move |_| app.send_develop_command(DevelopCommand::Undo)>
                <IconView icon=Icon::Undo /></button>
            <button class="bar-btn" aria-label="Redo" disabled=move || !can_redo.get()
                on:click=move |_| app.send_develop_command(DevelopCommand::Redo)>
                <IconView icon=Icon::Redo /></button>
            <button class="bar-btn" aria-label="Show the photo before the edit"
                class:on=move || app.before.get()
                aria-pressed=move || app.before.get().to_string()
                on:click=move |_| app.before.update(|b| *b = !*b)>
                <IconView icon=Icon::Before /></button>
            <button class="bar-btn" aria-label="Copy, paste, reset and more"
                class:on=move || app.section.get() == Section::More && app.tray_open.get()
                on:click=move |_| choose(app, Section::More)>
                <IconView icon=Icon::More /></button>
        </header>
    }
}

const HISTOGRAM_KEY: &str = "safelight.histogram";

/// The histogram over a corner of the photo: a tap makes it large, then puts it away.
#[component]
pub fn HistogramChip(histogram: RwSignal<Option<Histogram>>) -> impl IntoView {
    let size = RwSignal::new(crate::state::stored(HISTOGRAM_KEY).unwrap_or_else(|| "small".into()));
    let next = move |_| {
        let to = match size.get_untracked().as_str() {
            "small" => "large",
            "large" => "hidden",
            _ => "small",
        };
        size.set(to.to_owned());
        crate::state::store(HISTOGRAM_KEY, to);
    };
    view! {
        <button class=move || format!("histogram-chip {}", size.get()) aria-label="Histogram"
            on:click=move |ev| { ev.stop_propagation(); next(()) }>
            <crate::histogram_view::HistogramView histogram=histogram />
            <IconView icon=Icon::Histogram />
        </button>
    }
}

/// What the slider under the finger says, where the finger isn't.
#[component]
pub fn SlidePill(app: App) -> impl IntoView {
    view! {
        <div class="slide-pill" aria-hidden="true" class:shown=move || app.sliding.with(Option::is_some)>
            {move || app.sliding.get()}
        </div>
    }
}

/// Keep the section and the tools in step: opening Crop starts cropping, leaving it ends
/// it, and turning a tool on by keyboard opens its section.
pub fn sync_tools(
    app: App,
    toggle_crop: impl Fn() + Copy + 'static,
    toggle_spots: impl Fn() + Copy + 'static,
    leave_masks: impl Fn() + Copy + 'static,
) {
    // (A tool left open last time doesn't start by itself.)
    if app.section.get_untracked().is_tool() || app.section.get_untracked() == Section::More {
        app.section.set(Section::Light);
    }
    Effect::new(move |_| {
        let section = app.section.get();
        if !app.form.get().touch {
            return;
        }
        if app.crop_mode.get_untracked() != (section == Section::Crop) {
            toggle_crop();
        }
        if app.spot_mode.get_untracked() != (section == Section::Heal) {
            toggle_spots();
        }
        if section != Section::Masks {
            leave_masks();
        }
    });
    Effect::new(move |_| {
        let (crop, spots) = (app.crop_mode.get(), app.spot_mode.get());
        if !app.form.get_untracked().touch {
            return;
        }
        let section = app.section.get_untracked();
        let next = match (crop, spots) {
            (true, _) => Section::Crop,
            (_, true) => Section::Heal,
            _ if matches!(section, Section::Crop | Section::Heal) => Section::Light,
            _ => section,
        };
        if next != section {
            app.section.set(next);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dots_mark_only_the_sections_an_edit_touches() {
        let edited = |s: &DevelopSettings| {
            Section::RAIL
                .into_iter()
                .filter(|x| x.edited(s))
                .collect::<Vec<_>>()
        };
        let mut s = DevelopSettings::default();
        assert!(edited(&s).is_empty());
        s.whites = 5.0;
        assert_eq!(edited(&s), [Section::Light]);
        // Texture is stored with the detail settings but shown under Effects.
        s.whites = 0.0;
        s.detail.texture = 20.0;
        assert_eq!(edited(&s), [Section::Effects]);
        s.detail.texture = 0.0;
        s.detail.masking = 30.0;
        assert_eq!(edited(&s), [Section::Detail]);
    }
}
