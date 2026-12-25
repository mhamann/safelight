//! Application state. Everything is a signal (cheap to copy into closures); views read
//! what they need and re-render only when it changes.

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use safelight_core::{
    CollectionId, ColorLabel, Flag, GridItem, PhotoDetail, PhotoFilter, PhotoId, RatingFilter,
    SortOrder,
};
use safelight_protocol::{Event, Request, Response, Sidebar, WorkProgress};

use crate::api::{self, Status};
use crate::develop_touch::Section;
use crate::form::Form;
use crate::shell::Notice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Grid,
    Loupe,
    Develop,
    /// The focused photo beside a candidate (C).
    Compare,
    /// The selection tiled (N).
    Survey,
}

/// What the library is showing (the sidebar selection).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Source {
    #[default]
    All,
    Picks,
    Rejects,
    Folder(String),
    Collection(CollectionId),
    Keyword(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevelopCommand {
    Undo,
    Redo,
    /// 100% zoom on/off (centered).
    ToggleZoom,
    /// Crop tool on/off.
    ToggleCrop,
    /// Spot removal tool on/off.
    ToggleSpots,
    /// Delete the selected spot.
    DeleteSpot,
}

/// Which panel is slid over the photos on a narrow screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drawer {
    Sidebar,
    Inspector,
}

#[derive(Clone, Copy)]
pub struct App {
    pub items: RwSignal<Vec<GridItem>>,
    pub focus: RwSignal<Option<usize>>,
    pub selection: RwSignal<HashSet<PhotoId>>,
    pub view: RwSignal<View>,
    pub source: RwSignal<Source>,
    pub search: RwSignal<String>,
    pub min_rating: RwSignal<u8>,
    pub sort: RwSignal<SortOrder>,
    /// Grid cell size in CSS px.
    pub thumb: RwSignal<u32>,
    /// Grid columns (set by the grid; keyboard navigation needs it).
    pub cols: RwSignal<usize>,
    pub sidebar: RwSignal<Option<Sidebar>>,
    pub detail: RwSignal<Option<PhotoDetail>>,
    pub connection: RwSignal<Status>,
    pub scan_status: RwSignal<Option<String>>,
    /// Long-running work on the server (denoise, merges), as it reports.
    pub work: RwSignal<Option<WorkProgress>>,
    pub loading: RwSignal<bool>,
    /// Photo to focus once it appears in the grid (from a deep link).
    pub pending_focus: RwSignal<Option<PhotoId>>,
    pub import_open: RwSignal<bool>,
    /// An import under way on the server: what to say, and how far it is (0–1).
    pub importing: RwSignal<Option<(String, f64)>>,
    /// Photos being uploaded from this device.
    pub uploads: crate::upload::Uploads,
    /// Develop: show the unedited version (`\\`).
    pub before: RwSignal<bool>,
    /// Copied develop settings (⌘⇧C), pasted with ⌘⇧V.
    pub clipboard: RwSignal<Option<safelight_protocol::DevelopSettings>>,
    /// Bumped when the focused photo's edit changes elsewhere (paste), so Develop reloads.
    pub develop_reload: RwSignal<u32>,
    /// Bumped when the focused photo changed on the server (maybe edited elsewhere:
    /// another device, the assistant), so an open Develop can pick the edit up.
    pub develop_changed: RwSignal<u32>,
    /// Develop presets (None until first loaded); kept current by `PresetsChanged`.
    pub presets: RwSignal<Option<Vec<safelight_protocol::PresetInfo>>>,
    /// Undo/redo requests for the Develop view (counter, so repeats register).
    pub develop_command: RwSignal<(u32, DevelopCommand)>,
    /// Develop's crop tool is open.
    pub crop_mode: RwSignal<bool>,
    /// The spot removal tool is on (Develop).
    pub spot_mode: RwSignal<bool>,
    /// Filmstrip shown under Loupe and Develop (F6; remembered in localStorage).
    pub filmstrip: RwSignal<bool>,
    /// On a phone, the sidebar or inspector slid over the photos (they don't fit
    /// beside them).
    pub drawer: RwSignal<Option<Drawer>>,
    /// What the app is running on (phone, tablet, desktop).
    pub form: Memo<Form>,
    /// Touch Develop: the section whose controls show, and whether they do.
    pub section: RwSignal<Section>,
    pub tray_open: RwSignal<bool>,
    /// Phones: the filmstrip, called up over the controls.
    pub strip_open: RwSignal<bool>,
    /// The slider being moved by touch, as "Exposure +0.35".
    pub sliding: RwSignal<Option<String>>,
    /// Touch grid: taps pick photos instead of opening them.
    pub selecting: RwSignal<bool>,
    /// Touch grid: the search box is open.
    pub searching: RwSignal<bool>,
    /// Touch photo view: the bars show.
    pub chrome: RwSignal<bool>,
    /// Go to the next photo after picking or rejecting one (remembered).
    pub auto_advance: RwSignal<bool>,
    pub notice: RwSignal<Option<Notice>>,
    /// Compare's candidate (an index into `items`).
    pub compare_with: RwSignal<Option<usize>>,
    /// Paired computers (`safelight agent`), once loaded; kept current by
    /// `AgentsChanged`.
    pub agents: RwSignal<Option<Vec<safelight_protocol::AgentInfo>>>,
    /// Bumped per grid query so stale responses are dropped.
    query_gen: RwSignal<u32>,
    sidebar_pending: RwSignal<bool>,
}

const AUTO_ADVANCE_KEY: &str = "safelight.advance";

/// A remembered setting of this browser.
pub fn stored(key: &str) -> Option<String> {
    web_sys::window()?
        .local_storage()
        .ok()??
        .get_item(key)
        .ok()?
}

pub fn store(key: &str, value: &str) {
    if let Some(s) = web_sys::window().and_then(|w| w.local_storage().ok()?) {
        let _ = s.set_item(key, value);
    }
}

impl App {
    pub fn new() -> Self {
        let form = crate::form::use_form();
        // Phones: three columns.
        let thumb = if form.get_untracked().phone { 130 } else { 200 };
        Self {
            form,
            section: RwSignal::new(Section::Light),
            tray_open: RwSignal::new(true),
            strip_open: RwSignal::new(false),
            sliding: RwSignal::new(None),
            selecting: RwSignal::new(false),
            searching: RwSignal::new(false),
            chrome: RwSignal::new(true),
            auto_advance: RwSignal::new(stored(AUTO_ADVANCE_KEY).as_deref() == Some("on")),
            notice: RwSignal::new(None),
            items: RwSignal::new(Vec::new()),
            focus: RwSignal::new(None),
            selection: RwSignal::new(HashSet::new()),
            view: RwSignal::new(View::Grid),
            source: RwSignal::new(Source::All),
            search: RwSignal::new(String::new()),
            min_rating: RwSignal::new(0),
            sort: RwSignal::new(SortOrder::CaptureTimeDesc),
            thumb: RwSignal::new(thumb),
            cols: RwSignal::new(1),
            sidebar: RwSignal::new(None),
            detail: RwSignal::new(None),
            connection: RwSignal::new(Status::Connecting),
            scan_status: RwSignal::new(None),
            work: RwSignal::new(None),
            loading: RwSignal::new(false),
            pending_focus: RwSignal::new(None),
            import_open: RwSignal::new(false),
            importing: RwSignal::new(None),
            uploads: crate::upload::Uploads::new(),
            before: RwSignal::new(false),
            clipboard: RwSignal::new(None),
            develop_reload: RwSignal::new(0),
            develop_changed: RwSignal::new(0),
            presets: RwSignal::new(None),
            develop_command: RwSignal::new((0, DevelopCommand::Undo)),
            crop_mode: RwSignal::new(false),
            spot_mode: RwSignal::new(false),
            filmstrip: RwSignal::new(crate::filmstrip::remembered_open()),
            drawer: RwSignal::new(None),
            compare_with: RwSignal::new(None),
            agents: RwSignal::new(None),
            query_gen: RwSignal::new(0),
            sidebar_pending: RwSignal::new(false),
        }
    }

    /// Current query (tracked: reading this inside an effect subscribes to every input).
    pub fn filter(&self) -> PhotoFilter {
        let mut f = PhotoFilter {
            sort: self.sort.get(),
            ..Default::default()
        };
        match self.source.get() {
            Source::All => {}
            Source::Picks => f.flag = Some(Flag::Pick),
            Source::Rejects => f.flag = Some(Flag::Reject),
            Source::Folder(path) => f.folder = Some(path),
            Source::Collection(id) => f.collection = Some(id),
            Source::Keyword(k) => f.keyword = Some(k),
        }
        let text = self.search.get();
        if !text.trim().is_empty() {
            f.text = Some(text);
        }
        let r = self.min_rating.get();
        if r > 0 {
            f.rating = Some(RatingFilter::AtLeast(r));
        }
        f
    }

    /// Run the grid query, keeping focus on the same photo if it's still there. Big
    /// libraries arrive in pages: the first shows at once, the rest are appended.
    pub fn reload(&self, filter: PhotoFilter) {
        const PAGE: u32 = 10_000;
        let app = *self;
        let generation = self.query_gen.get_untracked().wrapping_add(1);
        self.query_gen.set(generation);
        self.loading.set(true);
        leptos::task::spawn_local(async move {
            let want = app
                .pending_focus
                .get_untracked()
                .or(app.focused_item().map(|i| i.id));
            let mut offset = 0u32;
            let mut found_focus = false;
            loop {
                let page = PhotoFilter {
                    limit: Some(PAGE),
                    offset: Some(offset),
                    ..filter.clone()
                };
                let result = api::request(Request::Grid { filter: page }).await;
                if app.query_gen.get_untracked() != generation {
                    return; // a newer query superseded this one
                }
                let items = match result {
                    Ok(Response::Grid { items }) => items,
                    Ok(other) => {
                        leptos::logging::error!("unexpected response: {other:?}");
                        break;
                    }
                    Err(e) => {
                        leptos::logging::error!("grid query failed: {e}");
                        break;
                    }
                };
                let n = items.len() as u32;
                let at = want.and_then(|id| items.iter().position(|i| i.id == id));
                if offset == 0 {
                    app.loading.set(false);
                    app.items.set(items);
                    app.focus.set(match at {
                        Some(i) => Some(i),
                        None if n == 0 => None,
                        None => Some(0),
                    });
                } else {
                    app.items.update(|v| v.extend(items));
                    if let Some(i) = at.filter(|_| !found_focus) {
                        app.focus.set(Some(offset as usize + i));
                    }
                }
                found_focus |= at.is_some();
                if n < PAGE {
                    break;
                }
                offset += n;
            }
            app.loading.set(false);
            if found_focus || want.is_none() {
                app.pending_focus.set(None);
            }
            // The selection keeps only what's still shown.
            let ids: HashSet<PhotoId> = app
                .items
                .with_untracked(|v| v.iter().map(|i| i.id).collect());
            app.selection.update(|s| s.retain(|id| ids.contains(id)));
        });
    }

    pub fn refresh_sidebar(&self) {
        // Coalesce bursts (e.g. many PhotosChanged events while culling).
        if self.sidebar_pending.get_untracked() {
            return;
        }
        self.sidebar_pending.set(true);
        let app = *self;
        crate::util::set_timeout(150, move || {
            app.sidebar_pending.set(false);
            leptos::task::spawn_local(async move {
                if let Ok(Response::Sidebar(s)) = api::request(Request::Sidebar).await {
                    app.sidebar.set(Some(s));
                }
            });
        });
    }

    pub fn focused_item(&self) -> Option<GridItem> {
        let i = self.focus.get_untracked()?;
        self.items.with_untracked(|v| v.get(i).cloned())
    }

    /// Photos an action applies to: the selection, or else the focused photo.
    pub fn targets(&self) -> Vec<PhotoId> {
        // Comparing or surveying: the active photo only (the selection is what's shown).
        // On touch screens the photo view too: nothing there shows that others are
        // selected.
        let view = self.view.get_untracked();
        if matches!(view, View::Compare | View::Survey)
            || (view == View::Loupe && self.form.get_untracked().touch)
        {
            return self.focused_item().map(|i| vec![i.id]).unwrap_or_default();
        }
        let sel = self.selection.get_untracked();
        if !sel.is_empty() {
            return sel.into_iter().collect();
        }
        self.focused_item().map(|i| vec![i.id]).unwrap_or_default()
    }

    pub fn move_focus(&self, delta: isize) {
        let n = self.items.with_untracked(Vec::len);
        if n == 0 {
            return;
        }
        let current = self.focus.get_untracked().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, n as isize - 1) as usize;
        self.focus.set(Some(next));
    }

    /// A click on the photo at `index` in the grid or filmstrip: plain focuses it (and
    /// clears the selection), ⌘/Ctrl toggles it in the selection, ⇧ selects the range
    /// from the focused photo.
    ///
    /// In Loupe and Develop (the filmstrip), ⌘-click leaves the focused photo where it
    /// is and keeps it selected, as in Lightroom: you're adding photos to sync or rate
    /// alongside the one you're looking at, not switching to them.
    pub fn click_photo(&self, index: usize, ev: &web_sys::MouseEvent) {
        let Some(id) = self.items.with_untracked(|v| v.get(index).map(|i| i.id)) else {
            return;
        };
        if ev.meta_key() || ev.ctrl_key() {
            let in_grid = self.view.get_untracked() == View::Grid;
            let focused = self.focused_item().map(|i| i.id);
            self.selection.update(|s| {
                if !in_grid
                    && s.is_empty()
                    && let Some(f) = focused
                {
                    s.insert(f);
                }
                if Some(id) == focused && !in_grid {
                    s.insert(id); // the photo on screen stays selected
                } else if !s.remove(&id) {
                    s.insert(id);
                }
            });
            if in_grid || focused.is_none() {
                self.focus.set(Some(index));
            }
        } else if ev.shift_key() {
            let anchor = self.focus.get_untracked().unwrap_or(index);
            let (a, b) = (anchor.min(index), anchor.max(index));
            let ids = self
                .items
                .with_untracked(|v| v[a..=b.min(v.len() - 1)].iter().map(|i| i.id).collect());
            self.selection.set(ids);
        } else {
            self.selection.update(|s| s.clear());
            self.focus.set(Some(index));
        }
    }

    /// Add a photo to the selection, or take it out (a touch in the grid). The first one
    /// picked keeps the focus: it's the one Edit opens and Sync copies from, whichever
    /// is picked last.
    pub fn toggle_select(&self, index: usize) {
        let Some(id) = self.items.with_untracked(|v| v.get(index).map(|i| i.id)) else {
            return;
        };
        self.selection.update(|s| {
            if !s.remove(&id) {
                s.insert(id);
            }
        });
        if self.selection.with_untracked(|s| s.len()) <= 1 {
            self.focus.set(Some(index));
        }
        self.focus_a_selected();
    }

    /// Make sure the focused photo is one of the selected ones (if there are any).
    pub fn focus_a_selected(&self) {
        let focused = self.focused_item().map(|i| i.id);
        let first = self.selection.with_untracked(|s| {
            if s.is_empty() || focused.is_some_and(|f| s.contains(&f)) {
                return None;
            }
            self.items
                .with_untracked(|v| v.iter().position(|i| s.contains(&i.id)))
        });
        if first.is_some() {
            self.focus.set(first);
        }
    }

    /// Leave the grid's picking mode, letting go of the selection.
    pub fn end_selecting(&self) {
        self.selecting.set(false);
        self.selection.update(|s| s.clear());
    }

    /// The focused photo as it is now, followed.
    pub fn focused_item_tracked(&self) -> Option<GridItem> {
        let i = self.focus.get()?;
        self.items.with(|v| v.get(i).cloned())
    }

    /// Open a drawer, or close it if it's the open one.
    pub fn toggle_drawer(&self, drawer: Drawer) {
        self.drawer
            .update(|d| *d = (*d != Some(drawer)).then_some(drawer));
    }

    pub fn set_auto_advance(&self, on: bool) {
        self.auto_advance.set(on);
        store(AUTO_ADVANCE_KEY, if on { "on" } else { "off" });
    }

    /// Set one photo's rating and flag, whatever else is selected.
    pub fn set_cull(&self, id: PhotoId, rating: u8, flag: Flag) {
        if !self.editable() {
            return;
        }
        let before = self
            .items
            .with_untracked(|v| v.iter().find(|i| i.id == id).map(|i| (i.rating, i.flag)));
        let ids = vec![id];
        self.optimistic(&ids, |i| {
            i.rating = rating;
            i.flag = flag;
        });
        if before.is_none_or(|(r, _)| r != rating) {
            api::fire(Request::SetRating {
                ids: ids.clone(),
                rating,
            });
        }
        if before.is_none_or(|(_, f)| f != flag) {
            api::fire(Request::SetFlag { ids, flag });
        }
    }

    /// Open a photo in the loupe (a double click, or a tap on a phone).
    pub fn open_photo(&self, index: usize) {
        self.focus.set(Some(index));
        self.view.set(View::Loupe);
    }

    pub fn focus_index(&self, index: usize) {
        if index < self.items.with_untracked(Vec::len) {
            self.focus.set(Some(index));
        }
    }

    /// Apply a change locally right away, then tell the server. The server's
    /// `PhotosChanged` event confirms it (and updates other clients).
    fn optimistic(&self, ids: &[PhotoId], change: impl Fn(&mut GridItem)) {
        let ids: HashSet<PhotoId> = ids.iter().copied().collect();
        self.items.update(|items| {
            items
                .iter_mut()
                .filter(|i| ids.contains(&i.id))
                .for_each(&change)
        });
    }

    /// Whether this account can change things (view-only accounts can't).
    pub fn editable(&self) -> bool {
        api::can_edit().get_untracked()
    }

    pub fn set_rating(&self, rating: u8) {
        if !self.editable() {
            return;
        }
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        self.optimistic(&ids, |i| i.rating = rating);
        api::fire(Request::SetRating { ids, rating });
    }

    pub fn set_flag(&self, flag: Flag) {
        if !self.editable() {
            return;
        }
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        self.optimistic(&ids, |i| i.flag = flag);
        api::fire(Request::SetFlag { ids, flag });
    }

    /// Lightroom behavior: applying the label every target already has clears it.
    pub fn toggle_label(&self, label: ColorLabel) {
        if !self.editable() {
            return;
        }
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        let set: HashSet<PhotoId> = ids.iter().copied().collect();
        let all_have = self.items.with_untracked(|v| {
            v.iter()
                .filter(|i| set.contains(&i.id))
                .all(|i| i.color_label == Some(label))
        });
        let new = if all_have { None } else { Some(label) };
        self.optimistic(&ids, |i| i.color_label = new);
        api::fire(Request::SetColorLabel { ids, label: new });
    }

    pub fn tag(&self, keyword: String) {
        let ids = self.targets();
        if !ids.is_empty() && !keyword.trim().is_empty() {
            api::fire(Request::Tag { ids, keyword });
        }
    }

    pub fn untag(&self, keyword: String) {
        let ids = self.targets();
        if !ids.is_empty() {
            api::fire(Request::Untag { ids, keyword });
        }
    }

    pub fn add_to_collection(&self, collection: String) {
        let ids = self.targets();
        if !ids.is_empty() && !collection.trim().is_empty() {
            api::fire(Request::AddToCollection { ids, collection });
        }
    }

    /// Paste copied develop settings onto the selection (or the focused photo).
    pub fn paste_develop(&self) {
        let Some(settings) = self.clipboard.get_untracked() else {
            return;
        };
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        let app = *self;
        leptos::task::spawn_local(async move {
            let req = Request::SetDevelop {
                ids,
                settings,
                label: Some("Paste settings".into()),
            };
            if api::request(req).await.is_ok() {
                app.develop_reload.update(|n| *n = n.wrapping_add(1));
            }
        });
    }

    pub fn select_all(&self) {
        let all = self
            .items
            .with_untracked(|v| v.iter().map(|i| i.id).collect());
        self.selection.set(all);
    }

    pub fn load_detail(&self) {
        let Some(item) = self.focused_item() else {
            self.detail.set(None);
            return;
        };
        let app = *self;
        leptos::task::spawn_local(async move {
            if let Ok(Response::Photo(d)) = api::request(Request::Photo { id: item.id }).await {
                // Ignore if focus moved on while we waited.
                if app.focused_item().map(|i| i.id) == Some(d.summary.id) {
                    app.detail.set(Some(*d));
                }
            }
        });
    }

    pub fn send_develop_command(&self, command: DevelopCommand) {
        self.develop_command
            .update(|(n, c)| (*n, *c) = (n.wrapping_add(1), command));
    }

    /// (Re)load the paired computers.
    pub fn load_agents(&self) {
        let agents = self.agents;
        leptos::task::spawn_local(async move {
            if let Ok(safelight_protocol::Response::Agents(list)) =
                api::request(safelight_protocol::Request::Agents).await
            {
                let _ = agents.try_set(Some(list));
            }
        });
    }

    pub fn handle_event(&self, event: Event) {
        match event {
            Event::AgentsChanged => {
                // Only once someone looked (Devices, Import); they load it themselves.
                if self.agents.with_untracked(Option::is_some) {
                    self.load_agents();
                }
            }
            Event::PresetsChanged(list) => self.presets.set(Some(list)),
            Event::Work(work) => self.work.set(work),
            Event::PhotosChanged(changed) => {
                let by_id: HashMap<PhotoId, GridItem> =
                    changed.into_iter().map(|i| (i.id, i)).collect();
                self.items.update(|items| {
                    for item in items.iter_mut() {
                        if let Some(new) = by_id.get(&item.id) {
                            *item = new.clone();
                        }
                    }
                });
                if self
                    .focused_item()
                    .is_some_and(|i| by_id.contains_key(&i.id))
                {
                    self.load_detail();
                    if self.view.get_untracked() == View::Develop {
                        self.develop_changed.update(|n| *n = n.wrapping_add(1));
                    }
                }
                self.refresh_sidebar();
            }
            Event::LibraryChanged => {
                self.reload(self.filter_untracked());
                self.refresh_sidebar();
                self.load_detail();
            }
            Event::ScanProgress { root, done, total } => {
                let name = crate::util::base_name(&root).to_owned();
                self.scan_status
                    .set(Some(format!("Scanning {name}: {done} / {total}")));
            }
            Event::ImportProgress { done, total } => {
                self.importing.set(Some((
                    format!("Importing {done} of {total}"),
                    done as f64 / total.max(1) as f64,
                )));
                self.scan_status
                    .set(Some(format!("Importing: {done} / {total}")));
            }
            Event::ImportFinished {
                imported,
                converted,
                already_in_library,
                failed,
                error,
            } => {
                self.importing.set(None);
                let text = match error {
                    Some(e) => format!("Import failed: {e}"),
                    None => {
                        let mut t = format!("Imported {imported}");
                        if converted > 0 {
                            t.push_str(&format!(" ({converted} as DNG)"));
                        }
                        if already_in_library > 0 {
                            t.push_str(&format!(", {already_in_library} already in library"));
                        }
                        if failed > 0 {
                            t.push_str(&format!(", {failed} failed"));
                        }
                        t
                    }
                };
                // (Touch layouts keep the status in the library drawer, closed.)
                if self.form.get_untracked().touch {
                    crate::shell::notify(*self, text.clone(), None);
                }
                self.scan_status.set(Some(text));
                let app = *self;
                crate::util::set_timeout(8000, move || app.scan_status.set(None));
            }
            Event::ScanFinished {
                added,
                updated,
                moved,
                missing,
                failed,
            } => {
                let mut parts = vec![format!("{added} new")];
                if updated > 0 {
                    parts.push(format!("{updated} updated"));
                }
                if moved > 0 {
                    parts.push(format!("{moved} moved"));
                }
                if missing > 0 {
                    parts.push(format!("{missing} missing"));
                }
                if failed > 0 {
                    parts.push(format!("{failed} failed"));
                }
                self.scan_status
                    .set(Some(format!("Scan complete: {}", parts.join(", "))));
                let app = *self;
                crate::util::set_timeout(6000, move || app.scan_status.set(None));
            }
        }
    }

    pub fn filter_untracked(&self) -> PhotoFilter {
        untrack(|| self.filter())
    }
}
