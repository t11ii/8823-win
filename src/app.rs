use crate::fsx::{self, Bg, Msg};
use crate::pane::{Action, Pane, Rename, SearchState};
use crate::preview::{self, Preview};
use crate::text::{fold, fuzzy_score};
use crate::theme::{self, Glyph};
use eframe::egui::{self, Key};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

enum Dialog {
    NewFolder { pane: usize, name: String, focus: bool },
    ConfirmDelete { paths: Vec<PathBuf> },
    /// Names are taken in the folder the items of `job` should go to.
    Clash { job: fsx::Transfer, names: Vec<String> },
    Search { pane: usize, query: String, focus: bool },
    Palette { text: String, sel: usize, focus: bool },
    Errors(Vec<String>),
    Preview(Preview),
    Help,
}

/// How many file operations back Ctrl+Z reaches.
const UNDO_STEPS: usize = 50;
/// How long a file operation runs before it gets a Stop button.
const STOP_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

struct Tab {
    /// Stable identity, so a tab can be dragged while its position changes.
    id: u64,
    pane: Pane,
}

struct PaneTabs {
    tabs: Vec<Tab>,
    selected: usize,
    scroll_to_selected: bool,
}

impl PaneTabs {
    fn new(id: u64, path: PathBuf) -> Self {
        Self {
            tabs: vec![Tab { id, pane: Pane::new(path) }],
            selected: 0,
            scroll_to_selected: true,
        }
    }

    fn pane(&self) -> &Pane {
        &self.tabs[self.selected].pane
    }

    fn pane_mut(&mut self) -> &mut Pane {
        &mut self.tabs[self.selected].pane
    }
}

pub struct App {
    panes: [PaneTabs; 2],
    active: usize,
    dual: bool,
    next_tab_id: u64,
    /// Tab strip on the left (stacked vertically) instead of along the top.
    tabs_vertical: bool,
    /// Dual pane arranged top/bottom instead of left/right.
    split_stacked: bool,
    /// The sidebar (favorites, volumes, recent folders) is shown.
    show_sidebar: bool,
    thumbs: crate::thumbs::Thumbs,
    ui_zoom: f32,
    type_to_filter: bool,
    show_hidden: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    next_req: u64,
    /// What this app last put on the clipboard, for the status bar.
    copied: Option<Copied>,
    status: String,
    /// File operations running in the background.
    ops: usize,
    /// When the first of them started: one that takes a while gets a Stop button.
    ops_since: std::time::Instant,
    /// Set to make them stop after the file they are at.
    stop: Arc<AtomicBool>,
    /// Finished file operations that can be taken back, the latest last.
    undo: Vec<fsx::Undo>,
    dialog: Option<Dialog>,
    preview_running: bool,
    recent: Vec<PathBuf>,
    /// Sidebar favourites as (label, folder), in display order.
    quick: Vec<(String, PathBuf)>,
    /// Favourites were reordered by a drag that is still going; save when it ends.
    fav_dirty: bool,
    drives: Vec<PathBuf>,
    font: Option<String>,
    /// Frame-rate cap on Windows, where vsync is off (see `pace.rs`).
    pacer: crate::pace::Pacer,
    /// The last drag of files out of the window (see `dragout.rs`).
    drag_out: Option<DragOut>,
    /// Where each pane was last drawn (the second one only in dual-pane view).
    pane_rects: [egui::Rect; 2],
    /// Files being dragged inside the window.
    file_drag: Option<FileDrag>,
    /// Folders drawn in this frame that dragged files can be dropped on, and where: folders
    /// in the lists, tabs, sidebar places, parts of the address bars. Later ones lie on top.
    drop_zones: Vec<(egui::Rect, PathBuf)>,
    /// A tab being dragged in dual-pane view.
    tab_drag: Option<TabDrag>,
    /// Tab was pressed, and taken out of the input before egui saw it (`raw_input_hook`).
    tab_pressed: bool,
}

struct Copied {
    count: usize,
    cut: bool,
    /// The clipboard as it was right after; once it changes, it no longer holds this.
    generation: u64,
}

struct DragOut {
    paths: Vec<PathBuf>,
    /// When egui saw the mouse button released after the drag; None while it is still going.
    released: Option<std::time::Instant>,
}

/// A pane's selection, dragged inside the window. Released over a folder (one in a list, a
/// tab, a place in the sidebar, a part of an address bar, or the other pane as a whole), the
/// files move or are copied there. If the pointer leaves the window instead, the drag is
/// handed to the OS (`DragOut`) and can end in another app.
struct FileDrag {
    paths: Vec<PathBuf>,
    /// False once the drag was cancelled or handed to the OS; it then only waits for the release.
    live: bool,
    /// What the file system says about the folder under the pointer, asked once per folder.
    dest: Option<DropDest>,
}

struct DropDest {
    folder: PathBuf,
    same_volume: bool,
    /// Every dragged file is already in the folder.
    holds_all: bool,
    /// The folder is one of the dragged items, or inside one.
    inside: bool,
}

/// What releasing dragged files over a folder does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OnDrop {
    Copy,
    Move,
    /// The files are in that folder already.
    Nothing,
    /// They cannot go there: a folder into itself, or onto search results.
    Refused,
}

impl FileDrag {
    fn drop_on(&mut self, folder: &Path, m: egui::Modifiers) -> OnDrop {
        if self.dest.as_ref().is_none_or(|d| d.folder != folder) {
            self.dest = Some(DropDest {
                folder: folder.to_path_buf(),
                same_volume: self.paths.first().is_some_and(|p| fsx::same_volume(p, folder)),
                holds_all: self.paths.iter().all(|p| p.parent() == Some(folder)),
                inside: self.paths.iter().any(|p| folder.starts_with(p)),
            });
        }
        let dest = self.dest.as_ref().unwrap();
        // As in Explorer and Finder: move within a volume, copy to another one, unless a key
        // says otherwise (Ctrl copies and Shift moves on Windows, ⌥ and ⌘ on the Mac).
        let (copy_key, move_key) = if cfg!(target_os = "macos") { (m.alt, m.command) } else { (m.command, m.shift) };
        let copy = copy_key || (!move_key && !dest.same_volume);
        match (dest.inside, copy, dest.holds_all) {
            (true, ..) => OnDrop::Refused,
            (false, true, _) => OnDrop::Copy,
            (false, false, true) => OnDrop::Nothing,
            (false, false, false) => OnDrop::Move,
        }
    }
}

/// A tab dragged in dual-pane view. Over the other pane it shows where it would go, and
/// moves there when released. Inside its own strip it is reordered right away.
struct TabDrag {
    from: usize,
    id: u64,
    /// False once the drag was cancelled; it then only waits for the release.
    live: bool,
    /// Where in the other pane's strip the tab would go. That pane sets it while it is drawn.
    drop: Option<usize>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let font = crate::fonts::install(&cc.egui_ctx);
        theme::install(&cc.egui_ctx);
        let ui_zoom = crate::config::load_ui_zoom();
        cc.egui_ctx.set_zoom_factor(ui_zoom);
        let (tx, rx) = channel();
        let mut args = std::env::args_os().skip(1);
        let start = args.next().and_then(|first| {
            #[cfg(windows)]
            if first == "--open-folder" {
                return args.next().and_then(crate::plat::windows_shell_folder);
            }
            let path = PathBuf::from(first);
            path.is_dir().then_some(path)
        }).unwrap_or_else(fsx::home_dir);
        let mut app = App {
            panes: [PaneTabs::new(0, start.clone()), PaneTabs::new(1, start)],
            active: 0,
            dual: false,
            next_tab_id: 2,
            tabs_vertical: false,
            split_stacked: false,
            show_sidebar: true,
            thumbs: crate::thumbs::Thumbs::new(),
            ui_zoom,
            type_to_filter: true,
            show_hidden: false,
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            next_req: 1,
            copied: None,
            status: String::new(),
            ops: 0,
            ops_since: std::time::Instant::now(),
            stop: Arc::default(),
            undo: Vec::new(),
            dialog: None,
            preview_running: false,
            recent: Vec::new(),
            quick: initial_favorites(),
            fav_dirty: false,
            drives: fsx::drives(),
            font,
            pacer: crate::pace::Pacer::new(),
            drag_out: None,
            pane_rects: [egui::Rect::NOTHING; 2],
            file_drag: None,
            drop_zones: Vec::new(),
            tab_drag: None,
            tab_pressed: false,
        };
        if app.font.is_none() {
            app.status = "No Japanese font found; set FONT_8823 to a .ttf/.ttc path".into();
        }
        app.publish_favorites();
        app.load(0);
        app
    }

    /// Let the panes see the favourites, so their menus can offer Add or Remove.
    fn publish_favorites(&self) {
        let paths: Vec<PathBuf> = self.quick.iter().map(|(_, p)| p.clone()).collect();
        self.ctx.data_mut(|d| d.insert_temp(crate::pane::favorites_id(), Arc::new(paths)));
    }

    fn favorites_changed(&mut self) {
        self.publish_favorites();
        let paths: Vec<PathBuf> = self.quick.iter().map(|(_, p)| p.clone()).collect();
        if let Err(e) = crate::config::save_favorites(&paths) {
            self.status = format!("Could not save Favorites: {e}");
        }
    }

    fn is_favorite(&self, path: &Path) -> bool {
        self.quick.iter().any(|(_, p)| p == path)
    }

    fn add_favorite(&mut self, path: PathBuf) {
        if self.is_favorite(&path) {
            self.status = "Already in Favorites".into();
            return;
        }
        let name = favorite_name(&path, &fsx::quick_access(&fsx::standard_folders()));
        self.status = format!("Added to Favorites: {name}");
        self.quick.push((name, path));
        self.favorites_changed();
    }

    fn remove_favorite(&mut self, path: &Path) {
        if let Some(i) = self.quick.iter().position(|(_, p)| p == path) {
            let (name, _) = self.quick.remove(i);
            self.status = format!("Removed from Favorites: {name}");
            self.favorites_changed();
        }
    }

    fn bg(&self) -> Bg {
        Bg { tx: self.tx.clone(), ctx: self.ctx.clone() }
    }

    fn load(&mut self, p: usize) {
        let req = self.next_req;
        self.next_req += 1;
        let pane = self.panes[p].pane_mut();
        pane.req = req;
        pane.loading = true;
        let path = pane.path.clone();
        let (sort, asc) = (pane.sort, pane.asc);
        fsx::spawn_listing(self.bg(), p, req, path, sort, asc);
    }

    fn navigate(&mut self, p: usize, path: PathBuf, record: bool) {
        if !path.is_dir() {
            self.panes[p].pane_mut().error = Some(format!("Not a folder: {}", path.display()));
            return;
        }
        let pane = self.panes[p].pane_mut();
        if let Some(s) = pane.search.take() {
            s.cancel.store(true, Ordering::Relaxed);
        }
        if record && pane.path != path {
            pane.back.push(pane.path.clone());
            pane.fwd.clear();
        }
        pane.path = path.clone();
        pane.filter.clear();
        pane.error = None;
        pane.rename = None;
        pane.scroll_y = 0.0;
        self.recent.retain(|r| r != &path);
        self.recent.insert(0, path);
        self.recent.truncate(200);
        self.load(p);
    }

    fn switch_tab(&mut self, p: usize, to: usize) {
        let group = &mut self.panes[p];
        if to >= group.tabs.len() {
            return;
        }
        self.active = p;
        group.scroll_to_selected = true;
        if to != group.selected {
            group.selected = to;
            // The folder may have changed while the tab was in the background.
            if group.pane().search.is_none() {
                self.load(p);
            }
        }
    }

    fn new_tab(&mut self, p: usize, path: PathBuf) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let group = &mut self.panes[p];
        let mut pane = Pane::new(path);
        pane.gallery = group.pane().gallery;
        let to = group.selected + 1;
        group.tabs.insert(to, Tab { id, pane });
        self.switch_tab(p, to);
    }

    fn close_tab(&mut self, p: usize, i: usize) {
        let group = &self.panes[p];
        if group.tabs.len() <= 1 {
            return;
        }
        if i == group.selected {
            let to = if i + 1 < group.tabs.len() { i + 1 } else { i - 1 };
            self.switch_tab(p, to);
        }
        let group = &mut self.panes[p];
        let tab = group.tabs.remove(i);
        if let Some(s) = tab.pane.search {
            s.cancel.store(true, Ordering::Relaxed);
        }
        if i < group.selected {
            group.selected -= 1;
        }
    }

    /// Find the tab that started the listing or search. It was in `pane` then, and may have
    /// been dragged to the other one since.
    fn pane_for(&mut self, pane: usize, req: u64) -> Option<&mut Pane> {
        let stayed = self.panes[pane].tabs.iter().any(|tab| tab.pane.req == req);
        self.panes[if stayed { pane } else { 1 - pane }].tabs
            .iter_mut()
            .map(|tab| &mut tab.pane)
            .find(|p| p.req == req)
    }

    fn move_tab(&mut self, p: usize, from: usize, to: usize) {
        let group = &mut self.panes[p];
        let selected_id = group.tabs[group.selected].id;
        let tab = group.tabs.remove(from);
        group.tabs.insert(to, tab);
        group.selected = group.tabs.iter().position(|tab| tab.id == selected_id).unwrap();
    }

    /// Move a tab to the other pane, to `index` in its strip, and show it there.
    fn send_tab(&mut self, from: usize, id: u64, index: usize) {
        let to = 1 - from;
        let Some(i) = self.panes[from].tabs.iter().position(|tab| tab.id == id) else { return };
        let group = &self.panes[from];
        if group.tabs.len() == 1 {
            // A pane always has a tab: its last one leaves a new tab on the same folder behind.
            self.new_tab(from, group.pane().path.clone());
        } else if i == group.selected {
            self.switch_tab(from, if i + 1 < group.tabs.len() { i + 1 } else { i - 1 });
        }
        let group = &mut self.panes[from];
        let mut tab = group.tabs.remove(i);
        if i < group.selected {
            group.selected -= 1;
        }
        // The list is drawn under another id in the other pane; scroll it back to where it was.
        tab.pane.scroll_to_cursor = true;
        let group = &mut self.panes[to];
        let index = index.min(group.tabs.len());
        group.tabs.insert(index, tab);
        group.selected = index;
        group.scroll_to_selected = true;
        self.active = to;
        // The folder may have changed while the tab was in the background.
        if group.pane().search.is_none() {
            self.load(to);
        }
    }

    /// The tab strip: along the top (`vertical == false`) or stacked in a left column.
    /// Click to switch, drag to reorder, middle-click or × to close.
    fn tab_bar(&mut self, ui: &mut egui::Ui, p: usize, vertical: bool) {
        let mut switch = None;
        let mut close = None;
        let mut rects: Vec<egui::Rect> = Vec::new();
        let mut dragging: Option<usize> = None;
        let group = &mut self.panes[p];
        let scroll_to_selected = std::mem::take(&mut group.scroll_to_selected);
        let n = group.tabs.len();
        let font = egui::FontId::proportional(13.0);
        let mut body = |ui: &mut egui::Ui| {
            for (i, tab) in group.tabs.iter().enumerate() {
                let path = &tab.pane.path;
                let title = path.file_name().map(crate::text::display_name).unwrap_or_else(|| path.display().to_string());
                let selected = i == group.selected;
                let pal = theme::pal(ui);
                let color = if selected { pal.strong } else { pal.weak };
                let chrome = if n > 1 { 42.0 } else { 22.0 };
                let max_w = if vertical {
                    (ui.available_width() - chrome).max(0.0)
                } else {
                    (ui.clip_rect().width() - chrome).clamp(0.0, 180.0)
                };
                let galley = theme::elided(ui, &title, font.clone(), color, max_w);
                let text_w = galley.size().x.min(max_w);
                let w = if vertical { ui.available_width() } else { text_w + chrome };
                let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 28.0), egui::Sense::hover());
                let id = egui::Id::unique(("tab", tab.id));
                let r = ui.interact(rect, id, egui::Sense::click_and_drag());
                if selected && scroll_to_selected {
                    r.scroll_to_me(None);
                }
                let fill = if selected {
                    pal.surface
                } else if r.hovered() || r.dragged() {
                    pal.hover
                } else {
                    egui::Color32::TRANSPARENT
                };
                ui.painter().rect_filled(rect, 6.0, fill);
                if selected {
                    // Accent marker: under the tab when tabs are on top, beside it when on the left.
                    let mark = if vertical {
                        egui::Rect::from_min_max(egui::pos2(rect.left(), rect.top() + 6.0), egui::pos2(rect.left() + 3.0, rect.bottom() - 6.0))
                    } else {
                        egui::Rect::from_min_max(egui::pos2(rect.left() + 8.0, rect.bottom() - 2.5), egui::pos2(rect.right() - 8.0, rect.bottom() - 0.5))
                    };
                    ui.painter().rect_filled(mark, 1.5, pal.accent);
                }
                let tx = if vertical { 12.0 } else { 10.0 };
                let text_clip = egui::Rect::from_min_max(rect.min, egui::pos2(rect.left() + tx + text_w, rect.bottom()));
                ui.painter().with_clip_rect(text_clip).galley(
                    egui::pos2(rect.left() + tx, rect.center().y - galley.size().y / 2.0),
                    galley,
                    color,
                );
                let r = r.on_hover_text(path.display().to_string());
                if r.clicked() {
                    switch = Some(i);
                }
                if r.middle_clicked() {
                    close = Some(i);
                }
                if r.dragged() {
                    dragging = Some(i);
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                if n > 1 {
                    let x_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 13.0, rect.center().y), egui::vec2(16.0, 16.0));
                    let xr = ui.interact(x_rect, id.with("close"), egui::Sense::click());
                    if xr.hovered() {
                        ui.painter().rect_filled(x_rect, 4.0, pal.border);
                    }
                    let show_x = selected || r.hovered() || xr.hovered();
                    let c = if xr.hovered() { pal.strong } else if show_x { pal.weak } else { egui::Color32::TRANSPARENT };
                    let d = 3.5;
                    let m = x_rect.center();
                    let st = egui::Stroke::new(1.3, c);
                    ui.painter().line_segment([m + egui::vec2(-d, -d), m + egui::vec2(d, d)], st);
                    ui.painter().line_segment([m + egui::vec2(-d, d), m + egui::vec2(d, -d)], st);
                    if xr.on_hover_text(format!("Close tab ({})", crate::plat::keys("Ctrl+W"))).clicked() {
                        close = Some(i);
                    }
                }
                rects.push(rect);
            }
        };
        if vertical {
            ui.spacing_mut().item_spacing.y = 2.0;
            body(ui);
        } else {
            ui.spacing_mut().item_spacing.x = 2.0;
            body(ui);
        }

        // Dragged files can be dropped on a tab, into its folder.
        if self.file_drag.as_ref().is_some_and(|d| d.live) {
            let visible = ui.clip_rect();
            for (rect, tab) in rects.iter().zip(&self.panes[p].tabs) {
                if tab.pane.search.is_none() && visible.intersects(*rect) {
                    self.drop_zones.push((rect.intersect(visible), tab.pane.path.clone()));
                }
            }
        }

        let pos = ui.ctx().pointer_interact_pos();
        let along = |p: egui::Pos2| if vertical { p.y } else { p.x };
        let over_pane = |p: usize| pos.is_some_and(|pos| self.pane_rects[p].contains(pos));
        // With two panes, the drag can also end on the other one (see `TabDrag`).
        if let Some(i) = dragging
            && self.dual
            && self.tab_drag.is_none()
            && ui.input(|i| i.pointer.primary_down())
        {
            self.tab_drag = Some(TabDrag { from: p, id: self.panes[p].tabs[i].id, live: true, drop: None });
        }
        // A tab of the other pane is over this one: mark the place it would take in the strip,
        // or the end of the strip when it is over the file list.
        if over_pane(p)
            && let Some(pos) = pos
            && let Some(drag) = self.tab_drag.as_mut().filter(|d| d.live && d.from != p)
        {
            let on_strip = if vertical { rects[0].x_range().contains(pos.x) } else { rects[0].y_range().contains(pos.y) };
            let index = if on_strip { rects.iter().filter(|r| along(r.center()) < along(pos)).count() } else { rects.len() };
            drag.drop = Some(index);
            let at = if index == 0 { along(rects[0].min) + 1.0 } else { along(rects[index - 1].max) + 1.0 };
            let (a, b) = if vertical {
                (egui::pos2(rects[0].left() + 4.0, at), egui::pos2(rects[0].right() - 4.0, at))
            } else {
                (egui::pos2(at, rects[0].top() + 4.0), egui::pos2(at, rects[0].bottom() - 4.0))
            };
            ui.painter().line_segment([a, b], egui::Stroke::new(2.0, theme::pal(ui).accent));
        }

        // Drag to reorder: move the dragged tab once the pointer passes a neighbour's middle.
        // Not while it is over the other pane, where it is about to leave this strip.
        if let (Some(i), Some(pos)) = (dragging, pos)
            && !(self.dual && over_pane(1 - p))
        {
            let mut to = i;
            for (j, r) in rects.iter().enumerate() {
                if (j > i && along(pos) > along(r.center())) || (j < i && along(pos) < along(r.center()) && to == i) {
                    to = j;
                }
            }
            if to != i {
                self.move_tab(p, i, to);
                switch = None;
            }
        }
        if let Some(i) = switch {
            self.switch_tab(p, i);
        }
        if let Some(i) = close {
            self.close_tab(p, i);
        }
    }

    fn new_tab_button(&mut self, ui: &mut egui::Ui, p: usize) {
        let pal = theme::pal(ui);
        let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::click());
        if response.hovered() {
            ui.painter().rect_filled(rect, 6.0, pal.surface);
        }
        let stroke = egui::Stroke::new(1.4, if response.hovered() { pal.strong } else { pal.weak });
        let center = rect.center();
        let x = egui::vec2(5.0, 0.0);
        let y = egui::vec2(0.0, 5.0);
        ui.painter().line_segment([center - x, center + x], stroke);
        ui.painter().line_segment([center - y, center + y], stroke);
        if response.on_hover_text(format!("New tab ({})", crate::plat::keys("Ctrl+T"))).clicked() {
            let path = self.panes[p].pane().path.clone();
            self.new_tab(p, path);
        }
    }

    fn horizontal_tabs(&mut self, ui: &mut egui::Ui, p: usize, width: f32) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            egui::ScrollArea::horizontal()
                .id_salt(("tabs-scroll", p))
                .max_width((width - 30.0).max(1.0))
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| ui.horizontal(|ui| self.tab_bar(ui, p, false)));
            self.new_tab_button(ui, p);
        });
    }

    fn vertical_tabs(&mut self, ui: &mut egui::Ui, p: usize) {
        self.new_tab_button(ui, p);
        egui::ScrollArea::vertical()
            .id_salt(("vtabs-scroll", p))
            .show(ui, |ui| self.tab_bar(ui, p, true));
    }

    fn pane_ui(&mut self, ui: &mut egui::Ui, p: usize, actions: &mut Vec<Action>) {
        let dragging = self.file_drag.as_ref().is_some_and(|d| d.live);
        let group = &mut self.panes[p];
        let tab = &mut group.tabs[group.selected];
        tab.pane.has_other = self.dual;
        tab.pane.drag_pos = if dragging { ui.ctx().pointer_interact_pos() } else { None };
        let scope = egui::Id::unique(("pane-tab", tab.id));
        ui.scope_builder(egui::UiBuilder::new().scope_id(scope), |ui| {
            tab.pane.ui(ui, p, self.active == p, self.show_hidden, &mut self.thumbs, actions);
        });
        if let Some((folder, rect)) = tab.pane.drop_at.take() {
            self.drop_zones.push((rect, folder));
        }
    }

    fn split_pane_ui(&mut self, ui: &mut egui::Ui, p: usize, tabs_vertical: bool, actions: &mut Vec<Action>) {
        // The second pane has no listing until it is first displayed or navigated to.
        if self.panes[p].pane().req == 0 {
            self.load(p);
        }
        let area = ui.available_rect_before_wrap();
        self.pane_rects[p] = area;
        let pos = ui.ctx().pointer_interact_pos();
        let takes_drop = pos.is_some_and(|pos| area.contains(pos)) && self.tab_drag.as_ref().is_some_and(|d| d.live && d.from != p);
        ui.shrink_clip_rect(area.expand(1.0));
        pane_frame(ui, self.active == p, takes_drop, |ui| {
            let width = ui.available_width();
            if tabs_vertical {
                let pal = theme::pal(ui);
                egui::Panel::left(("pane-tabs", p))
                    .exact_size((width / 3.0).min(160.0))
                    .resizable(false)
                    .frame(egui::Frame::new().fill(pal.panel).inner_margin(4.0))
                    .show(ui, |ui| self.vertical_tabs(ui, p));
            } else {
                self.horizontal_tabs(ui, p, width);
            }
            self.pane_ui(ui, p, actions);
        });
    }

    /// View switches, right-aligned: list/gallery, single/dual pane, tab strip position.
    fn view_icons(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.x = 2.0;
        if icon_button(ui, Icon::TabsSide(self.tabs_vertical), false, if self.tabs_vertical { "Tabs on the left (click for top)" } else { "Tabs on top (click for left)" }) {
            self.tabs_vertical = !self.tabs_vertical;
        }
        ui.add_space(8.0);
        let dual_tip = format!("Dual pane, side by side ({})", crate::plat::keys("Ctrl+\\"));
        if icon_button(ui, Icon::DualStacked, self.dual && self.split_stacked, "Dual pane, top and bottom") {
            self.dual = true;
            self.split_stacked = true;
        }
        if icon_button(ui, Icon::Dual, self.dual && !self.split_stacked, &dual_tip) {
            self.dual = true;
            self.split_stacked = false;
        }
        if icon_button(ui, Icon::Single, !self.dual, "Single pane") {
            self.dual = false;
            self.active = 0;
        }
        ui.add_space(8.0);
        let a = self.active;
        let g = self.panes[a].pane().gallery;
        let gal_tip = format!("Gallery view ({})", crate::plat::keys("Ctrl+G"));
        let list_tip = format!("List view ({})", crate::plat::keys("Ctrl+G"));
        if icon_button(ui, Icon::Gallery, g, &gal_tip) {
            self.set_gallery(true);
        }
        if icon_button(ui, Icon::List, !g, &list_tip) {
            self.set_gallery(false);
        }
    }

    fn set_gallery(&mut self, on: bool) {
        let p = self.panes[self.active].pane_mut();
        p.gallery = on;
        p.scroll_to_cursor = true;
    }

    fn refresh_all(&mut self) {
        for p in 0..2 {
            let pane = self.panes[p].pane();
            if pane.req != 0 && pane.search.is_none() {
                self.load(p);
            }
        }
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Listing { pane, req, path, sorted, result } => {
                    let sh = self.show_hidden;
                    let Some(p) = self.pane_for(pane, req) else { continue };
                    if p.path != path {
                        continue;
                    }
                    p.loading = false;
                    match result {
                        Ok(entries) => {
                            p.error = None;
                            p.set_entries(entries, sorted, sh);
                        }
                        Err(e) => {
                            p.error = Some(e);
                            p.set_entries(Vec::new(), sorted, sh);
                        }
                    }
                }
                Msg::SearchBatch { pane, req, items, scanned } => {
                    let sh = self.show_hidden;
                    let Some(p) = self.pane_for(pane, req) else { continue };
                    if let Some(s) = &mut p.search {
                        s.scanned = scanned;
                    }
                    p.entries.extend(items);
                    p.rebuild_view(sh);
                }
                Msg::SearchDone { pane, req, scanned } => {
                    let sh = self.show_hidden;
                    let Some(p) = self.pane_for(pane, req) else { continue };
                    if let Some(s) = &mut p.search {
                        s.running = false;
                        s.scanned = scanned;
                    }
                    p.resort(sh);
                }
                Msg::PreviewReady { req, result } => {
                    self.preview_running = false;
                    if let Some(Dialog::Preview(preview)) = &mut self.dialog
                        && preview.req == req
                    {
                        preview.finish(&self.ctx, result);
                    }
                    self.start_preview();
                }
                Msg::OpProgress(s) => self.status = s,
                Msg::OpDone { summary, errors, undo } => {
                    self.ops = self.ops.saturating_sub(1);
                    self.status = if errors.is_empty() { summary } else { format!("{summary}, {} error(s)", errors.len()) };
                    if !errors.is_empty() {
                        self.dialog = Some(Dialog::Errors(errors));
                    }
                    if let Some(undo) = undo {
                        self.undo.push(undo);
                        if self.undo.len() > UNDO_STEPS {
                            self.undo.remove(0);
                        }
                    }
                    self.refresh_all();
                }
                Msg::OpClash { job, names } => {
                    self.ops = self.ops.saturating_sub(1);
                    self.status.clear();
                    self.dialog = Some(Dialog::Clash { job, names });
                }
            }
        }
    }

    fn start_preview(&mut self) {
        if self.preview_running {
            return;
        }
        let bg = self.bg();
        if let Some(Dialog::Preview(preview)) = &mut self.dialog {
            self.preview_running = preview.start(bg);
        }
    }

    fn start_search(&mut self, p: usize, query: String) {
        let req = self.next_req;
        self.next_req += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let pane = self.panes[p].pane_mut();
        if let Some(s) = pane.search.take() {
            s.cancel.store(true, Ordering::Relaxed);
        }
        pane.req = req;
        pane.entries.clear();
        pane.view.clear();
        pane.selected.clear();
        pane.cursor = 0;
        pane.filter.clear();
        pane.search = Some(SearchState { query: query.clone(), running: true, scanned: 0, cancel: cancel.clone() });
        let root = pane.path.clone();
        fsx::spawn_search(self.bg(), p, req, root, query, cancel);
    }

    /// A file operation starts on a background thread; `Msg::OpDone` ends it.
    fn op_started(&mut self) {
        if self.ops == 0 {
            self.stop = Arc::default();
            self.ops_since = std::time::Instant::now();
        }
        self.ops += 1;
        self.status = "Working…".into();
    }

    /// Copy or move `sources` into the folder `dest`. `on_clash`: what to do about names that
    /// are taken there. With `None`, the user is asked if there are any.
    fn transfer(&mut self, sources: Vec<PathBuf>, dest: PathBuf, mv: bool, on_clash: Option<fsx::OnClash>) {
        self.op_started();
        fsx::spawn_transfer(self.bg(), fsx::Transfer { sources, dest, mv }, on_clash, self.stop.clone());
    }

    fn delete(&mut self, paths: Vec<PathBuf>, permanent: bool) {
        self.op_started();
        fsx::spawn_delete(self.bg(), paths, permanent, self.stop.clone());
    }

    /// Take the latest file operation back.
    fn undo(&mut self) {
        if self.ops > 0 {
            self.status = "Still working; undo when that is done".into();
            return;
        }
        let Some(undo) = self.undo.pop() else {
            self.status = "Nothing to undo".into();
            return;
        };
        self.op_started();
        fsx::spawn_undo(self.bg(), undo);
    }

    /// The pane's selection is being dragged. Once per press: egui keeps reporting the drag
    /// until it sees the button released.
    fn drag_files(&mut self, p: usize) {
        if self.file_drag.is_some() || self.drag_out.as_ref().is_some_and(|d| d.released.is_none()) {
            return;
        }
        let paths = self.panes[p].pane().targets();
        if paths.is_empty() {
            return;
        }
        self.file_drag = Some(FileDrag { paths, live: true, dest: None });
    }

    /// Hand the files to the OS as a drag that can leave the window (see `dragout.rs`).
    fn start_drag_out(&mut self, frame: &eframe::Frame, paths: Vec<PathBuf>) {
        crate::dragout::start(frame, &paths);
        self.drag_out = Some(DragOut { paths, released: None });
    }

    /// The pane under the pointer.
    fn pane_at(&self, pos: egui::Pos2) -> Option<usize> {
        (0..2).find(|&p| self.pane_rects[p].contains(pos))
    }

    /// The folder that files dragged to `pos` would go into, and the part of the window that
    /// stands for it: the smallest thing drawn there that is a folder, down to the pane.
    /// `None` for the folder of a pane that shows search results, which are no folder.
    fn drop_target(&self, pos: egui::Pos2) -> Option<(Option<PathBuf>, egui::Rect)> {
        if let Some((rect, folder)) = self.drop_zones.iter().rev().find(|(rect, _)| rect.contains(pos)) {
            return Some((Some(folder.clone()), *rect));
        }
        let p = self.pane_at(pos)?;
        let pane = self.panes[p].pane();
        Some((pane.search.is_none().then(|| pane.path.clone()), self.pane_rects[p]))
    }

    /// Each frame of a file drag: drop the files where the button was released, pass the drag
    /// to the OS once it leaves the window, and show what is carried and where it would go.
    fn file_drag_tick(&mut self, ui: &egui::Ui, frame: &eframe::Frame) {
        let Some(drag) = &self.file_drag else { return };
        let live = drag.live;
        let (down, pos, modifiers, inside) = ui.input(|i| {
            // The outermost pixels count as outside. A maximised or full-screen window has
            // nothing beyond them, yet the taskbar or the Dock may be waiting right there.
            let inside = i.focused && i.pointer.latest_pos().is_some_and(|p| i.content_rect().shrink(2.0).contains(p));
            (i.pointer.primary_down(), i.pointer.interact_pos(), i.modifiers, inside)
        });
        let target = pos.filter(|_| live).and_then(|pos| self.drop_target(pos));
        let drag = self.file_drag.as_mut().unwrap();
        let drop = target.as_ref().map(|(folder, _)| match folder {
            Some(folder) => drag.drop_on(folder, modifiers),
            None => OnDrop::Refused,
        });
        if !down {
            let drag = self.file_drag.take().unwrap();
            if let (Some((Some(folder), _)), Some(OnDrop::Copy | OnDrop::Move)) = (target, drop) {
                self.transfer(drag.paths, folder, drop == Some(OnDrop::Move), None);
            }
            return;
        }
        if !live {
            return;
        }
        if !inside {
            drag.live = false;
            let paths = drag.paths.clone();
            self.start_drag_out(frame, paths);
            return;
        }
        let what = match drag.paths.as_slice() {
            [one] => one.file_name().map(crate::text::display_name).unwrap_or_else(|| one.display().to_string()),
            many => format!("{} items", many.len()),
        };
        let to = match &target {
            Some((Some(folder), _)) => folder.file_name().map(crate::text::display_name).unwrap_or_else(|| folder.display().to_string()),
            _ => String::new(),
        };
        let (text, cursor) = match drop {
            Some(OnDrop::Copy) => (format!("Copy {what} to {to}"), egui::CursorIcon::Copy),
            Some(OnDrop::Move) => (format!("Move {what} to {to}"), egui::CursorIcon::Grabbing),
            Some(OnDrop::Refused) => (what, egui::CursorIcon::NoDrop),
            Some(OnDrop::Nothing) | None => (what, egui::CursorIcon::Grabbing),
        };
        ui.ctx().set_cursor_icon(cursor);
        if let (Some((_, rect)), Some(OnDrop::Copy | OnDrop::Move)) = (&target, drop) {
            // Above the lists, below the label that follows the pointer.
            let pal = theme::pal(ui);
            let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop-target")));
            let radius = if rect.height() > 60.0 { 8.0 } else { 5.0 };
            painter.rect_filled(*rect, radius, pal.accent.gamma_multiply(0.08));
            painter.rect_stroke(*rect, radius, egui::Stroke::new(2.0, pal.accent), egui::StrokeKind::Inside);
        }
        if let Some(pos) = pos {
            drag_label(ui, pos, &text);
        }
    }

    /// Each frame of a tab drag in dual-pane view: move the tab to the other pane when it is
    /// released there, and show it under the pointer while it is over that pane.
    fn tab_drag_tick(&mut self, ui: &egui::Ui) {
        let Some(drag) = &mut self.tab_drag else { return };
        let drop = drag.drop.take();
        if !ui.input(|i| i.pointer.primary_down()) {
            let drag = self.tab_drag.take().unwrap();
            if let (true, Some(index)) = (drag.live, drop) {
                self.send_tab(drag.from, drag.id, index);
            }
            return;
        }
        let id = drag.id;
        if let (Some(_), Some(pos)) = (drop, ui.ctx().pointer_interact_pos())
            && let Some(tab) = self.panes[drag.from].tabs.iter().find(|tab| tab.id == id)
        {
            let path = &tab.pane.path;
            let title = path.file_name().map(crate::text::display_name).unwrap_or_else(|| path.display().to_string());
            drag_label(ui, pos, &title);
        }
    }

    /// Esc gives up a drag between panes. The button is still down then; the drag is only
    /// forgotten when it is released.
    fn cancel_drags(&mut self, ctx: &egui::Context) {
        let files = self.file_drag.as_mut().filter(|d| d.live).map(|d| &mut d.live);
        let tab = self.tab_drag.as_mut().filter(|d| d.live).map(|d| &mut d.live);
        if (files.is_some() || tab.is_some()) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            for live in files.into_iter().chain(tab) {
                *live = false;
            }
        }
    }

    /// After a drag out: when the button is up, reload if the target moved files away, and
    /// forget the drag a little later (it is kept briefly to ignore a drop back onto us).
    fn drag_out_tick(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.drag_out else { return };
        match d.released {
            None if !ctx.input(|i| i.pointer.any_down()) => {
                d.released = Some(std::time::Instant::now());
                if d.paths.iter().any(|p| !p.exists()) {
                    for p in 0..if self.dual { 2 } else { 1 } {
                        self.load(p);
                    }
                }
                ctx.request_repaint_after(std::time::Duration::from_secs(3));
            }
            Some(t) if t.elapsed().as_secs() >= 3 => self.drag_out = None,
            _ => {}
        }
    }

    fn apply(&mut self, a: Action, frame: &eframe::Frame) {
        let sh = self.show_hidden;
        match a {
            Action::Activate(p) => self.active = p,
            Action::Navigate(p, path) => self.navigate(p, path, true),
            Action::OpenCursor(p) => {
                let Some(e) = self.panes[p].pane().cursor_entry().cloned() else { return };
                if e.is_dir {
                    self.navigate(p, e.path, true);
                } else if let Err(err) = open::that_detached(&e.path) {
                    self.status = format!("Could not open {}: {err}", e.name);
                }
            }
            #[cfg(windows)]
            Action::OpenWith(path) => {
                if let Err(err) = crate::plat::open_with(frame, &path) {
                    self.status = format!("Could not open {}: {err}", path.display());
                }
            }
            Action::Preview(path) => {
                if self.dialog.is_some() {
                    return;
                }
                let req = self.next_req;
                self.next_req += 1;
                self.dialog = Some(Dialog::Preview(Preview::new(req, path)));
                self.start_preview();
                self.ctx.request_repaint();
            }
            Action::Up(p) => {
                let pane = self.panes[p].pane_mut();
                if pane.search.is_some() {
                    self.apply(Action::CloseSearch(p), frame);
                    return;
                }
                if let Some(parent) = pane.path.parent().map(|x| x.to_path_buf()) {
                    pane.pending_select = Some(pane.path.clone());
                    self.navigate(p, parent, true);
                }
            }
            Action::Back(p) => {
                let pane = self.panes[p].pane_mut();
                if let Some(prev) = pane.back.pop() {
                    pane.fwd.push(pane.path.clone());
                    pane.pending_select = Some(pane.path.clone());
                    self.navigate(p, prev, false);
                }
            }
            Action::Forward(p) => {
                let pane = self.panes[p].pane_mut();
                if let Some(next) = pane.fwd.pop() {
                    pane.back.push(pane.path.clone());
                    self.navigate(p, next, false);
                }
            }
            Action::Refresh(p) => {
                self.drives = fsx::drives();
                self.thumbs.invalidate();
                self.load(p)
            }
            Action::Copy(p) | Action::Cut(p) => {
                let cut = matches!(a, Action::Cut(_));
                let t = self.panes[p].pane().targets();
                if t.is_empty() {
                    return;
                }
                // The files themselves go on the system clipboard, as from Explorer or Finder.
                if crate::clip::set_files(&t, cut) {
                    self.status = format!("{} {} item(s)", if cut { "Cut" } else { "Copied" }, t.len());
                    self.copied = Some(Copied { count: t.len(), cut, generation: crate::clip::generation() });
                } else {
                    self.status = "Could not put the files on the clipboard".into();
                }
            }
            Action::Paste(p, moving) => {
                if self.panes[p].pane().search.is_some() {
                    return;
                }
                // Whatever is on the clipboard now, from this app or another.
                let Some(files) = crate::clip::files() else {
                    self.status = "No files on the clipboard".into();
                    return;
                };
                if files.cut {
                    // A cut is pasted once.
                    crate::clip::clear();
                }
                self.transfer(files.paths, self.panes[p].pane().path.clone(), files.cut || moving, None);
            }
            Action::Undo => self.undo(),
            Action::Delete(p, permanent) => {
                let paths = self.panes[p].pane().targets();
                if paths.is_empty() {
                    return;
                }
                if permanent {
                    self.dialog = Some(Dialog::ConfirmDelete { paths });
                } else {
                    self.delete(paths, false);
                }
            }
            Action::StartRename(p) => {
                let pane = self.panes[p].pane_mut();
                if let Some(e) = pane.cursor_entry() {
                    pane.rename = Some(Rename { path: e.path.clone(), text: e.name.clone(), focus: true });
                }
            }
            Action::CommitRename(p, from, name) => {
                let name = name.trim().to_string();
                let Some(dir) = from.parent() else { return };
                if name.is_empty() || from.file_name().is_some_and(|f| f.to_string_lossy() == name) {
                    return;
                }
                if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                    self.status = "A name can't contain \\ / : * ? \" < > |".into();
                    return;
                }
                let to = dir.join(&name);
                if to.exists() && !to.to_string_lossy().eq_ignore_ascii_case(&from.to_string_lossy()) {
                    self.status = format!("“{name}” already exists");
                    return;
                }
                match std::fs::rename(&from, &to) {
                    Ok(()) => {
                        self.status = format!("Renamed to {name}");
                        self.undo.push(fsx::Undo::moved(self.status.clone(), to.clone(), from));
                        self.panes[p].pane_mut().pending_select = Some(to);
                        self.refresh_all();
                    }
                    Err(e) => self.status = format!("Rename failed: {e}"),
                }
            }
            Action::NewFolder(p) => {
                self.dialog = Some(Dialog::NewFolder { pane: p, name: "新しいフォルダー".into(), focus: true });
            }
            Action::OpenInNewTab(p, path) => self.new_tab(p, path),
            Action::Drag(p) => self.drag_files(p),
            Action::ToOther(p, mv) => {
                let other = self.panes[1 - p].pane();
                if !self.dual {
                    self.status = format!("Show the second pane first ({})", crate::plat::keys("Ctrl+\\"));
                } else if other.search.is_some() {
                    self.status = "The other pane shows search results, not a folder".into();
                } else {
                    let (sources, dest) = (self.panes[p].pane().targets(), other.path.clone());
                    if !sources.is_empty() {
                        self.transfer(sources, dest, mv, None);
                    }
                }
            }
            Action::ToggleFavorite(path) => {
                if self.is_favorite(&path) {
                    self.remove_favorite(&path);
                } else {
                    self.add_favorite(path);
                }
            }
            Action::OpenInOther(p) => {
                if let Some(e) = self.panes[p].pane().cursor_entry().cloned() {
                    self.dual = true;
                    let o = 1 - p;
                    self.navigate(o, e.path, true);
                }
            }
            Action::CopyPath(p) => {
                let t = self.panes[p].pane().targets();
                let s: Vec<String> = t.iter().map(|x| x.display().to_string()).collect();
                if !s.is_empty() {
                    self.ctx.copy_text(s.join("\r\n"));
                    self.status = format!("Copied {} path(s)", s.len());
                }
            }
            Action::Reveal(path) => crate::plat::reveal(&path),
            Action::Terminal(path) => crate::plat::terminal(&path),
            Action::CloseSearch(p) => {
                if let Some(s) = self.panes[p].pane_mut().search.take() {
                    s.cancel.store(true, Ordering::Relaxed);
                }
                self.load(p);
            }
        }
        let _ = sh;
    }

    fn global_keys(&mut self, ctx: &egui::Context, out: &mut Vec<Action>) {
        self.cancel_drags(ctx);
        if self.dialog.is_some() {
            if matches!(self.dialog, Some(Dialog::Preview(_))) && ctx.input_mut(|i| {
                preview::consume_shortcut(i) || i.consume_key(egui::Modifiers::NONE, Key::Escape)
            }) {
                self.dialog = None;
            }
            return;
        }
        // Outside dialogs, only a text field keeps the keyboard. egui also hands it to buttons
        // (it walks through them with Tab), and would then keep every key from the file list.
        if let Some(focused) = ctx.memory(|m| m.focused())
            && !ctx.text_edit_focused()
        {
            ctx.memory_mut(|m| m.surrender_focus(focused));
        }
        let typing = ctx.egui_wants_keyboard_input();
        // Tabs: ⌘/Ctrl+T new, ⌘/Ctrl+W close, Ctrl+Tab / Ctrl+Shift+Tab cycle, ⌘/Ctrl+1…9 jump.
        let (t_new, t_close, t_next, t_prev, t_jump) = ctx.input_mut(|i| {
            let ctrl_tab = egui::Modifiers { ctrl: true, ..Default::default() };
            let ctrl_shift_tab = egui::Modifiers { ctrl: true, shift: true, ..Default::default() };
            let mut next = i.consume_key(ctrl_tab, Key::Tab);
            let mut prev = i.consume_key(ctrl_shift_tab, Key::Tab);
            if cfg!(target_os = "macos") {
                // Safari/Finder style: ⇧⌘] / ⇧⌘[
                next |= i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::CloseBracket);
                prev |= i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::OpenBracket);
            }
            let digits = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
            let jump = digits.iter().position(|k| i.consume_key(egui::Modifiers::COMMAND, *k));
            (
                i.consume_key(egui::Modifiers::COMMAND, Key::T),
                i.consume_key(egui::Modifiers::COMMAND, Key::W),
                next,
                prev,
                jump,
            )
        });
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::G)) {
            let g = self.panes[self.active].pane().gallery;
            self.set_gallery(!g);
        }
        // ⌘/Ctrl+D: add the selected folders to Favorites, or this folder when none is selected.
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::D)) {
            let pane = self.panes[self.active].pane();
            let mut picks: Vec<PathBuf> =
                pane.selected.iter().filter_map(|&ei| pane.entries.get(ei)).filter(|e| e.is_dir).map(|e| e.path.clone()).collect();
            picks.sort();
            if picks.is_empty() {
                picks.push(pane.path.clone());
            }
            for p in picks {
                self.add_favorite(p);
            }
        }
        let p = self.active;
        if t_new {
            let path = self.panes[p].pane().path.clone();
            self.new_tab(p, path);
        }
        if t_close {
            self.close_tab(p, self.panes[p].selected);
        }
        let n = self.panes[p].tabs.len();
        if t_next {
            self.switch_tab(p, (self.panes[p].selected + 1) % n);
        }
        if t_prev {
            self.switch_tab(p, (self.panes[p].selected + n - 1) % n);
        }
        if let Some(j) = t_jump {
            // ⌘9 is always the last tab, as in browsers.
            self.switch_tab(p, if j == 8 { n - 1 } else { j });
        }

        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::B)) {
            self.show_sidebar = !self.show_sidebar;
        }
        let (tab, toggle_dual, hidden, palette, search, help) = ctx.input_mut(|i| {
            (
                !typing && i.consume_key(egui::Modifiers::NONE, Key::Tab),
                i.consume_key(egui::Modifiers::COMMAND, Key::Backslash),
                i.consume_key(egui::Modifiers::COMMAND, Key::H),
                i.consume_key(egui::Modifiers::COMMAND, Key::P),
                i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::F),
                i.consume_key(egui::Modifiers::NONE, Key::F1),
            )
        });
        // Finder-style aliases: ⌘⇧. toggles hidden files, ⌘⇧G opens "Go to folder".
        // (⌘H is the system "Hide app" shortcut on macOS, so it can't be ours there.)
        let (hidden, palette) = if cfg!(target_os = "macos") {
            ctx.input(|i| {
                let ms = i.modifiers.command && i.modifiers.shift;
                let hit = |want: Key| {
                    i.events.iter().any(|e| {
                        matches!(e, egui::Event::Key { key, physical_key, pressed: true, .. }
                            if ms && (*key == want || *physical_key == Some(want)))
                    })
                };
                (hidden || hit(Key::Period), palette || hit(Key::G))
            })
        } else {
            (hidden, palette)
        };
        if (tab || std::mem::take(&mut self.tab_pressed)) && self.dual {
            self.active = 1 - self.active;
        }
        if toggle_dual {
            self.dual = !self.dual;
            if !self.dual {
                self.active = 0;
            }
        }
        if hidden {
            self.show_hidden = !self.show_hidden;
            let sh = self.show_hidden;
            for group in &mut self.panes {
                group.pane_mut().rebuild_view(sh);
            }
            self.status = if sh { "Showing hidden files".into() } else { "Hiding hidden files".into() };
        }
        if palette {
            self.dialog = Some(Dialog::Palette { text: String::new(), sel: 0, focus: true });
        }
        if search {
            self.dialog = Some(Dialog::Search { pane: self.active, query: String::new(), focus: true });
        }
        if help {
            self.dialog = Some(Dialog::Help);
        }
        if !typing && self.dialog.is_none() {
            let a = self.active;
            let sh = self.show_hidden;
            let pane = self.panes[a].pane_mut();
            let had_filter = !pane.filter.is_empty();
            pane.keys(ctx, a, self.type_to_filter, out);
            if had_filter && pane.filter.is_empty() {
                pane.rebuild_view(sh);
            }
        }

        // Files dropped from Explorer/Finder are copied into the active folder. Our own drag
        // dropped back onto the window is ignored (it would duplicate the files in place).
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        let own = self.drag_out.as_ref().is_some_and(|d| dropped.iter().all(|p| d.paths.contains(p)));
        if !dropped.is_empty() && !own {
            self.transfer(dropped, self.panes[self.active].pane().path.clone(), false, None);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let mut add_current = false;
        let mut remove: Option<PathBuf> = None;
        let mut reorder: Option<(usize, usize)> = None;
        // Dragged files can be dropped on the places listed here.
        let dropping = self.file_drag.as_ref().is_some_and(|d| d.live);
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let a = self.active;
            let cur = self.panes[a].pane().path.clone();
            let add_tip = format!("Add this folder to Favorites ({})", crate::plat::keys("Ctrl+D"));
            add_current = section_with_add(ui, "FAVORITES", &add_tip);
            // Click to go, drag to reorder, right-click to remove.
            let mut rects: Vec<egui::Rect> = Vec::new();
            let mut dragging: Option<usize> = None;
            for (i, (label, path)) in self.quick.iter().enumerate() {
                let id = egui::Id::unique(("favorite", path));
                let r = side_row(ui, place_glyph(label, path), label, &cur == path, Some(id));
                rects.push(r.rect);
                if dropping {
                    self.drop_zones.push((r.rect.intersect(ui.clip_rect()), path.clone()));
                }
                if r.clicked() {
                    out.push(Action::Navigate(a, path.clone()));
                }
                if r.middle_clicked() {
                    out.push(Action::OpenInNewTab(a, path.clone()));
                }
                if r.dragged() {
                    dragging = Some(i);
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                r.context_menu(|ui| {
                    if ui.button("Open in new tab").clicked() {
                        out.push(Action::OpenInNewTab(a, path.clone()));
                    }
                    if ui.button("Remove from Favorites").clicked() {
                        remove = Some(path.clone());
                    }
                });
                if dragging.is_none() {
                    r.on_hover_text(path.display().to_string());
                }
            }
            // Move the dragged favourite once the pointer passes a neighbour's middle.
            if let (Some(i), Some(pos)) = (dragging, ui.ctx().pointer_interact_pos()) {
                let mut to = i;
                for (j, r) in rects.iter().enumerate() {
                    if (j > i && pos.y > r.center().y) || (j < i && pos.y < r.center().y && to == i) {
                        to = j;
                    }
                }
                if to != i {
                    reorder = Some((i, to));
                }
            }
            section(ui, if cfg!(windows) { "DRIVES" } else { "VOLUMES" });
            for d in &self.drives {
                let label = match d.file_name() {
                    Some(n) => crate::text::display_name(n),
                    None => d.display().to_string(),
                };
                let r = side_row(ui, Glyph::Drive, &label, &cur == d, None);
                if dropping {
                    self.drop_zones.push((r.rect.intersect(ui.clip_rect()), d.clone()));
                }
                if r.on_hover_text(d.display().to_string()).clicked() {
                    out.push(Action::Navigate(a, d.clone()));
                }
            }
            if !self.recent.is_empty() {
                section(ui, "RECENT");
                for r in self.recent.iter().take(8) {
                    let name = r.file_name().map(crate::text::display_name).unwrap_or_else(|| r.display().to_string());
                    let row = side_row(ui, Glyph::Clock, &name, false, None);
                    if dropping {
                        self.drop_zones.push((row.rect.intersect(ui.clip_rect()), r.clone()));
                    }
                    if row.on_hover_text(r.display().to_string()).clicked() {
                        out.push(Action::Navigate(a, r.clone()));
                    }
                }
            }
        });
        if add_current {
            let p = self.panes[self.active].pane().path.clone();
            self.add_favorite(p);
        }
        if let Some(p) = remove {
            self.remove_favorite(&p);
        }
        if let Some((from, to)) = reorder {
            let f = self.quick.remove(from);
            self.quick.insert(to, f);
            self.fav_dirty = true;
        }
        if self.fav_dirty && !ui.input(|i| i.pointer.any_down()) {
            self.fav_dirty = false;
            self.favorites_changed();
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut d) = self.dialog.take() else { return };
        let preview = matches!(d, Dialog::Preview(_));
        let mut keep = true;
        let mut after: Option<Box<dyn FnOnce(&mut App)>> = None;
        let modal = egui::Modal::new(egui::Id::unique("dialog")).show(ctx, |ui| {
            if !preview {
                ui.set_width(460.0);
            }
            match &mut d {
                Dialog::NewFolder { pane, name, focus } => {
                    ui.heading("New folder");
                    let r = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
                    if *focus {
                        r.request_focus();
                        *focus = false;
                    }
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("Create").clicked() || enter {
                            let (p, n) = (*pane, name.trim().to_string());
                            after = Some(Box::new(move |app: &mut App| app.create_folder(p, n)));
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::ConfirmDelete { paths, .. } => {
                    ui.heading("Delete permanently?");
                    ui.label(format!("{} item(s) will be deleted without going to the {}.", paths.len(), crate::plat::TRASH));
                    for p in paths.iter().take(8) {
                        ui.monospace(p.display().to_string());
                    }
                    if paths.len() > 8 {
                        ui.weak(format!("…and {} more", paths.len() - 8));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Delete").clicked() {
                            let ps = paths.clone();
                            after = Some(Box::new(move |app: &mut App| app.delete(ps, true)));
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::Clash { job, names } => {
                    ui.heading(if names.len() == 1 { "This name is already taken" } else { "These names are already taken" });
                    ui.label(format!("{} of {} item(s) already exist in:", names.len(), job.sources.len()));
                    ui.weak(job.dest.display().to_string());
                    for name in names.iter().take(8) {
                        ui.monospace(name);
                    }
                    if names.len() > 8 {
                        ui.weak(format!("…and {} more", names.len() - 8));
                    }
                    ui.add_space(4.0);
                    let answers = [
                        ("Replace", fsx::OnClash::Replace, format!("The items that are there go to the {}", crate::plat::TRASH)),
                        ("Skip", fsx::OnClash::Skip, "Leave these where they are; the other items still go".to_string()),
                        ("Keep both", fsx::OnClash::KeepBoth, "Give the new items another name, like “name (2)”".to_string()),
                    ];
                    ui.horizontal(|ui| {
                        for (label, answer, tip) in answers {
                            if ui.button(label).on_hover_text(tip).clicked() {
                                let (sources, dest, mv) = (std::mem::take(&mut job.sources), job.dest.clone(), job.mv);
                                after = Some(Box::new(move |app: &mut App| app.transfer(sources, dest, mv, Some(answer))));
                                keep = false;
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::Search { pane, query, focus } => {
                    ui.heading("Search in subfolders");
                    ui.weak(self.panes[*pane].pane().path.display().to_string());
                    ui.weak("Matches ignore case, full/half-width and hiragana/katakana. Spaces separate terms.");
                    let r = ui.add(egui::TextEdit::singleline(query).desired_width(f32::INFINITY).hint_text("例: 請求書 2024"));
                    if *focus {
                        r.request_focus();
                        *focus = false;
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !query.trim().is_empty() {
                        let (p, q) = (*pane, query.trim().to_string());
                        after = Some(Box::new(move |app: &mut App| app.start_search(p, q)));
                        keep = false;
                    }
                }
                Dialog::Palette { text, sel, focus } => {
                    ui.heading("Go to folder");
                    let r = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY).hint_text("Type a path, or part of a recent/quick-access folder name"));
                    if *focus {
                        r.request_focus();
                        *focus = false;
                    }
                    let q = fold(text);
                    let mut items: Vec<(i32, PathBuf)> = self
                        .quick
                        .iter()
                        .map(|(_, p)| p.clone())
                        .chain(self.recent.iter().cloned())
                        .chain(self.drives.iter().cloned())
                        .filter_map(|p| fuzzy_score(&fold(&p.to_string_lossy()), &q).map(|s| (s, p)))
                        .collect();
                    items.sort_by(|a, b| b.0.cmp(&a.0));
                    items.dedup_by(|a, b| a.1 == b.1);
                    let typed = PathBuf::from(text.trim().trim_matches('"'));
                    if !text.trim().is_empty() && typed.is_dir() {
                        items.insert(0, (i32::MAX, typed));
                    }
                    items.truncate(12);
                    let (down, up) = ui.input_mut(|i| (i.consume_key(egui::Modifiers::NONE, Key::ArrowDown), i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)));
                    if down {
                        *sel = (*sel + 1).min(items.len().saturating_sub(1));
                    }
                    if up {
                        *sel = sel.saturating_sub(1);
                    }
                    if r.changed() {
                        *sel = 0;
                    }
                    let mut pick = None;
                    for (k, (_, p)) in items.iter().enumerate() {
                        if ui.selectable_label(k == *sel, p.display().to_string()).clicked() {
                            pick = Some(p.clone());
                        }
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        pick = items.get(*sel).map(|x| x.1.clone());
                        if pick.is_none() {
                            keep = false;
                        }
                    }
                    if let Some(p) = pick {
                        let a = self.active;
                        after = Some(Box::new(move |app: &mut App| app.navigate(a, p, true)));
                        keep = false;
                    }
                }
                Dialog::Errors(errs) => {
                    ui.heading("Some items failed");
                    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        for e in errs.iter() {
                            ui.label(e);
                        }
                    });
                    if ui.button("OK").clicked() {
                        keep = false;
                    }
                }
                Dialog::Preview(preview) => keep = !preview.show(ui),
                Dialog::Help => {
                    ui.heading("Keyboard");
                    egui::Grid::new("help").striped(true).show(ui, |ui| {
                        for (k, v) in crate::plat::help() {
                            ui.monospace(k);
                            ui.label(v);
                            ui.end_row();
                        }
                    });
                    if ui.button("Close").clicked() {
                        keep = false;
                    }
                }
            }
        });
        if modal.should_close() {
            keep = false;
        }
        if keep {
            self.dialog = Some(d);
        }
        if let Some(f) = after {
            f(self);
        }
    }

    fn create_folder(&mut self, p: usize, name: String) {
        if name.is_empty() {
            return;
        }
        let dir = self.panes[p].pane().path.clone();
        let target = fsx::unique_target(&dir, &name);
        match std::fs::create_dir(&target) {
            Ok(()) => {
                self.status = format!("Created folder {name}");
                self.undo.push(fsx::Undo::made(self.status.clone(), target.clone()));
                self.panes[p].pane_mut().pending_select = Some(target);
                self.load(p);
            }
            Err(e) => self.status = format!("Could not create folder: {e}"),
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if crate::clip::OWN_SHORTCUTS {
            crate::clip::shortcuts_to_events(&mut raw.events, crate::clip::text);
        }
        // Tab switches panes here. Seen by egui, it would move the keyboard focus onto the
        // next button instead, except in a dialog or a text field, where that is its job.
        if self.dialog.is_none() && !ctx.text_edit_focused() {
            raw.events.retain(|e| match e {
                egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } if !modifiers.any() => {
                    self.tab_pressed = true;
                    false
                }
                egui::Event::Key { key: Key::Tab, pressed: true, modifiers, .. } => !modifiers.shift_only(),
                _ => true,
            });
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.pacer.frame_start();
        let ctx = ui.ctx().clone();
        let zoom = ctx.zoom_factor();
        if zoom != self.ui_zoom {
            self.ui_zoom = zoom;
            if let Err(err) = crate::config::save_ui_zoom(zoom) {
                self.status = format!("Could not save display scale: {err}");
            }
        }
        self.poll();
        self.thumbs.poll(&ctx);
        let mut actions = Vec::new();
        self.global_keys(&ctx, &mut actions);
        let (dual, stacked, tabs_vertical) = (self.dual, self.split_stacked, self.tabs_vertical);
        if !dual {
            self.pane_rects[1] = egui::Rect::NOTHING;
        }
        self.drop_zones.clear();

        let pal = theme::pal(ui);
        let side_frame = egui::Frame::new().fill(pal.panel).inner_margin(egui::Margin { left: 8, right: 8, top: 4, bottom: 8 });
        egui::Panel::bottom("status")
            .frame(egui::Frame::new().fill(pal.panel).inner_margin(egui::Margin::symmetric(12, 5)))
            .show_separator_line(false)
            .show(ui, |ui| {
            ui.style_mut().override_font_id = Some(egui::FontId::proportional(12.0));
            ui.visuals_mut().override_text_color = Some(pal.weak);
            ui.horizontal(|ui| {
                let p = self.panes[self.active].pane();
                let sel_size: u64 = p.selected.iter().map(|&i| p.entries[i].size).sum();
                ui.label(format!("{} items", p.view.len()));
                if !p.selected.is_empty() {
                    ui.label(format!("·  {} selected ({})", p.selected.len(), fsx::human_size(sel_size)));
                }
                if p.loading {
                    ui.spinner();
                }
                // Shown while the clipboard still holds what was copied here.
                self.copied.take_if(|c| c.generation != crate::clip::generation());
                if let Some(c) = &self.copied {
                    ui.weak(format!("· clipboard: {} {}", c.count, if c.cut { "to move" } else { "to copy" }));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("?").on_hover_text("Keyboard shortcuts (F1)").clicked() {
                        self.dialog = Some(Dialog::Help);
                    }
                    ui.menu_button(format!("{:.0}%", zoom * 100.0), egui::gui_zoom::zoom_menu_buttons)
                        .response
                        .on_hover_text("Display scale");
                    ui.checkbox(&mut self.type_to_filter, "Type to filter")
                        .on_hover_text("Start typing in the file list to filter it, without pressing Ctrl+F first");
                    if self.ops > 0 {
                        // Only for an operation that takes a while, so the bar does not flicker.
                        let wait = STOP_AFTER.saturating_sub(self.ops_since.elapsed());
                        if !wait.is_zero() {
                            ui.ctx().request_repaint_after(wait);
                        } else if ui.small_button("Stop").on_hover_text("Stop after the file that is being copied or deleted").clicked() {
                            self.stop.store(true, Ordering::Relaxed);
                            self.status = "Stopping…".into();
                        }
                        ui.spinner();
                    }
                    ui.weak(&self.status);
                });
            });
        });

        if self.show_sidebar {
            egui::Panel::left("sidebar")
                .default_size(200.0)
                .frame(side_frame)
                .show_separator_line(false)
                .show(ui, |ui| self.sidebar(ui, &mut actions));
        }

        if tabs_vertical && !dual {
            egui::Panel::left("vtabs").default_size(180.0).frame(side_frame).show_separator_line(false).show(ui, |ui| {
                section(ui, "TABS");
                self.vertical_tabs(ui, 0);
            });
        }

        let central = egui::Frame::new().fill(pal.bg).inner_margin(egui::Margin { left: 10, right: 10, top: 8, bottom: 4 });
        egui::CentralPanel::default().frame(central).show(ui, |ui| {
            ui.horizontal(|ui| {
                let tip = format!("{} sidebar ({})", if self.show_sidebar { "Hide" } else { "Show" }, crate::plat::keys("Ctrl+B"));
                // Beside the tab strip the row is a little taller than the button; lower it
                // to the level of the icons on the right.
                let lower = if !dual && !tabs_vertical { 2.0 } else { 0.0 };
                let toggle = ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add_space(lower);
                    icon_button(ui, Icon::Sidebar, self.show_sidebar, &tip)
                });
                if toggle.inner {
                    self.show_sidebar = !self.show_sidebar;
                }
                ui.add_space(4.0);
                let icons_w = 210.0;
                if !dual && !tabs_vertical {
                    let w = (ui.available_width() - icons_w).max(80.0);
                    self.horizontal_tabs(ui, 0, w);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| self.view_icons(ui));
            });
            ui.add_space(4.0);
            if dual && stacked {
                let avail = ui.available_rect_before_wrap();
                let gap = 6.0;
                let h = ((avail.height() - gap) / 2.0).max(60.0);
                for i in 0..2 {
                    let top = avail.top() + i as f32 * (h + gap);
                    let rect = egui::Rect::from_min_size(egui::pos2(avail.left(), top), egui::vec2(avail.width(), h));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect).id_salt(("stacked", i)), |ui| {
                        self.split_pane_ui(ui, i, tabs_vertical, &mut actions);
                    });
                }
            } else if dual {
                ui.columns(2, |cols| {
                    for (i, col) in cols.iter_mut().enumerate() {
                        self.split_pane_ui(col, i, tabs_vertical, &mut actions);
                    }
                });
            } else {
                self.pane_rects[0] = ui.available_rect_before_wrap();
                self.pane_ui(ui, 0, &mut actions);
            }
        });
        if (dual, stacked, tabs_vertical) != (self.dual, self.split_stacked, self.tabs_vertical) {
            for group in &mut self.panes {
                group.scroll_to_selected = true;
            }
            ctx.request_repaint();
        }

        self.dialogs(&ctx);
        for a in actions {
            self.apply(a, frame);
        }
        self.file_drag_tick(ui, frame);
        self.tab_drag_tick(ui);
        if self.drag_out.is_some() {
            self.drag_out_tick(&ctx);
        }
        self.pacer.frame_end();
    }
}

/// `takes_drop`: a tab is dragged over the pane and can be dropped on it.
fn pane_frame(ui: &mut egui::Ui, active: bool, takes_drop: bool, add: impl FnOnce(&mut egui::Ui)) {
    let pal = theme::pal(ui);
    let stroke = if active { pal.accent.gamma_multiply(0.7) } else { pal.border };
    let frame = egui::Frame::new().stroke(egui::Stroke::new(1.0, stroke)).inner_margin(6.0).corner_radius(8.0).show(ui, |ui| {
        ui.set_min_size(ui.available_size());
        add(ui)
    });
    if takes_drop {
        let rect = frame.response.rect;
        ui.painter().rect_filled(rect, 8.0, pal.accent.gamma_multiply(0.08));
        ui.painter().rect_stroke(rect, 8.0, egui::Stroke::new(2.0, pal.accent), egui::StrokeKind::Inside);
    }
}

/// What a drag between panes carries, shown beside the pointer above everything else.
fn drag_label(ui: &egui::Ui, pointer: egui::Pos2, text: &str) {
    let pal = theme::pal(ui);
    let galley = theme::elided(ui, text, egui::FontId::proportional(12.0), pal.strong, 260.0);
    let rect = egui::Rect::from_min_size(pointer + egui::vec2(14.0, 16.0), galley.size() + egui::vec2(16.0, 10.0));
    // Near the right or bottom edge of the window, stay inside it.
    let room = ui.ctx().content_rect().shrink(4.0).max - rect.max;
    let rect = rect.translate(room.min(egui::Vec2::ZERO));
    let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("drag-label")));
    painter.rect_filled(rect, 6.0, pal.surface);
    painter.rect_stroke(rect, 6.0, egui::Stroke::new(1.0, pal.accent), egui::StrokeKind::Inside);
    painter.galley(rect.min + egui::vec2(8.0, 5.0), galley, pal.strong);
}

#[derive(Clone, Copy)]
enum Icon {
    List,
    Gallery,
    Single,
    Dual,
    DualStacked,
    /// Tab strip position; `true` = currently on the left.
    TabsSide(bool),
    Sidebar,
}

/// A small painted toolbar button. Returns true when clicked.
fn icon_button(ui: &mut egui::Ui, icon: Icon, selected: bool, tip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 26.0), egui::Sense::click());
    let pal = theme::pal(ui);
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 6.0, pal.surface);
    } else if resp.hovered() {
        p.rect_filled(rect, 6.0, pal.hover);
    }
    let c = if selected { pal.accent } else if resp.hovered() { pal.strong } else { pal.weak };
    let st = egui::Stroke::new(1.3, c);
    let r = egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 12.0));
    match icon {
        Icon::List => {
            for k in 0..3 {
                let y = r.top() + 1.5 + k as f32 * 4.5;
                p.line_segment([egui::pos2(r.left(), y), egui::pos2(r.right(), y)], st);
            }
        }
        Icon::Gallery => {
            for (ix, iy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let min = egui::pos2(r.left() + 1.0 + ix as f32 * 8.0, r.top() + iy as f32 * 6.5);
                p.rect_filled(egui::Rect::from_min_size(min, egui::vec2(6.0, 5.0)), 1.0, c);
            }
        }
        Icon::Single => {
            p.rect_stroke(r, 2.0, st, egui::StrokeKind::Inside);
        }
        Icon::Dual => {
            p.rect_stroke(r, 2.0, st, egui::StrokeKind::Inside);
            p.line_segment([egui::pos2(r.center().x, r.top()), egui::pos2(r.center().x, r.bottom())], st);
        }
        Icon::DualStacked => {
            p.rect_stroke(r, 2.0, st, egui::StrokeKind::Inside);
            p.line_segment([egui::pos2(r.left(), r.center().y), egui::pos2(r.right(), r.center().y)], st);
        }
        Icon::Sidebar => {
            // A window with its side column marked off, and two entries in the column.
            p.rect_stroke(r, 2.0, st, egui::StrokeKind::Inside);
            let x = r.left() + 6.0;
            p.line_segment([egui::pos2(x, r.top()), egui::pos2(x, r.bottom())], st);
            for y in [r.top() + 4.0, r.top() + 7.0] {
                p.line_segment([egui::pos2(r.left() + 2.5, y), egui::pos2(x - 2.0, y)], egui::Stroke::new(1.0, c));
            }
        }
        Icon::TabsSide(left) => {
            p.rect_stroke(r, 2.0, st, egui::StrokeKind::Inside);
            let strip = if left {
                egui::Rect::from_min_max(r.min, egui::pos2(r.left() + 5.0, r.bottom()))
            } else {
                egui::Rect::from_min_max(r.min, egui::pos2(r.right(), r.top() + 4.0))
            };
            p.rect_filled(strip, 2.0, c);
        }
    }
    resp.on_hover_text(tip).clicked()
}

fn section(ui: &mut egui::Ui, title: &str) -> egui::Rect {
    ui.add_space(12.0);
    let pal = theme::pal(ui);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), egui::Sense::hover());
    ui.painter().text(
        egui::pos2(rect.left() + 10.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(10.5),
        pal.weak.gamma_multiply(0.85),
    );
    rect
}

/// A section title with a small "+" at its right edge. Returns true when the "+" is clicked.
fn section_with_add(ui: &mut egui::Ui, title: &str, tip: &str) -> bool {
    let rect = section(ui, title);
    let pal = theme::pal(ui);
    let pr = egui::Rect::from_center_size(egui::pos2(rect.right() - 16.0, rect.center().y), egui::vec2(20.0, 18.0));
    let resp = ui.interact(pr, ui.scope_id().with(("section-add", title)), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(pr, 4.0, pal.hover);
    }
    let st = egui::Stroke::new(1.3, if resp.hovered() { pal.strong } else { pal.weak });
    let m = pr.center();
    ui.painter().line_segment([m - egui::vec2(4.0, 0.0), m + egui::vec2(4.0, 0.0)], st);
    ui.painter().line_segment([m - egui::vec2(0.0, 4.0), m + egui::vec2(0.0, 4.0)], st);
    resp.on_hover_text(tip).clicked()
}

/// The sidebar favourites: what the user saved, or the standard folders until they change something.
fn initial_favorites() -> Vec<(String, PathBuf)> {
    let folders = fsx::standard_folders();
    let standard = fsx::quick_access(&folders);
    match crate::config::load_favorites() {
        Some(paths) => paths
            .into_iter()
            .map(|p| {
                let p = fix_redirected(p, &folders);
                (favorite_name(&p, &standard), p)
            })
            .collect(),
        None => standard,
    }
}

/// Favourites saved by older versions point at `home/Desktop` etc. even when Windows has
/// moved that folder (often into OneDrive); point them at the real folder instead.
fn fix_redirected(p: PathBuf, folders: &[(&str, PathBuf, PathBuf)]) -> PathBuf {
    for (_, real, legacy) in folders {
        if p == *legacy && real != legacy && real.is_dir() {
            return real.clone();
        }
    }
    p
}

/// Standard folders keep their names ("Home", "Desktop"…); any other folder shows its own name.
fn favorite_name(path: &Path, standard: &[(String, PathBuf)]) -> String {
    if let Some((label, _)) = standard.iter().find(|(_, p)| p == path) {
        return label.clone();
    }
    match path.file_name() {
        Some(n) => crate::text::display_name(n),
        None => path.display().to_string(),
    }
}

fn place_glyph(label: &str, path: &std::path::Path) -> Glyph {
    match label {
        "Home" => Glyph::Home,
        "Desktop" => Glyph::Desktop,
        "Documents" => Glyph::Doc,
        "Downloads" => Glyph::Download,
        "Pictures" => Glyph::Picture,
        "Music" => Glyph::Music,
        "Videos" | "Movies" => Glyph::Video,
        "Applications" => Glyph::Apps,
        "OneDrive" | "iCloud Drive" => Glyph::Cloud,
        _ if path.to_string_lossy().contains("CloudStorage") => Glyph::Cloud,
        _ => Glyph::Folder,
    }
}

/// One sidebar row: glyph + label, with a pill highlight when it is the current folder.
/// With a `drag_id` the row also senses drags, under an id that stays put
/// when rows are reordered.
fn side_row(ui: &mut egui::Ui, g: Glyph, label: &str, selected: bool, drag_id: Option<egui::Id>) -> egui::Response {
    let pal = theme::pal(ui);
    let size = egui::vec2(ui.available_width(), 24.0);
    let (rect, resp) = match drag_id {
        Some(id) => {
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            (rect, ui.interact(rect, id, egui::Sense::click_and_drag()))
        }
        None => ui.allocate_exact_size(size, egui::Sense::click()),
    };
    let p = ui.painter_at(rect);
    if selected {
        p.rect_filled(rect, 6.0, pal.surface);
    } else if resp.hovered() || resp.dragged() {
        p.rect_filled(rect, 6.0, pal.hover);
    }
    let icon_c = if selected { pal.accent } else { pal.weak };
    let text_c = if selected { pal.strong } else { pal.text };
    theme::glyph(&p, g, egui::pos2(rect.left() + 18.0, rect.center().y), icon_c);
    let galley = theme::elided(ui, label, egui::FontId::proportional(12.0), text_c, rect.width() - 44.0);
    theme::paint_left(&p, galley, egui::pos2(rect.left() + 36.0, rect.center().y), text_c);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::App as _;

    #[test]
    fn tab_shortcuts_keep_the_other_pane_in_place() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        app.dual = true;
        app.active = 1;
        app.panes[0].pane_mut().path = PathBuf::from("leftFolder");
        app.panes[1].pane_mut().path = PathBuf::from("rightFolder");
        app.panes[1].pane_mut().filter = "filter on the original tab".into();

        let mut press = |key| {
            let modifiers = egui::Modifiers::COMMAND;
            let input = egui::RawInput {
                events: vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }],
                ..Default::default()
            };
            ctx.run_ui(input, |ui| app.global_keys(ui.ctx(), &mut Vec::new())).textures_delta.clear();
            (
                app.dual,
                app.active,
                app.panes[0].pane().path.clone(),
                app.panes[1].pane().path.clone(),
                app.panes[1].pane().filter.clone(),
            )
        };
        assert_eq!(press(Key::T), (true, 1, "leftFolder".into(), "rightFolder".into(), String::new()));
        assert_eq!(press(Key::W), (true, 1, "leftFolder".into(), "rightFolder".into(), "filter on the original tab".into()));
    }

    #[test]
    fn both_panes_show_tab_strips_in_each_split_orientation() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        let mut frame = eframe::Frame::_new_kittest();
        app.dual = true;

        for (stacked, tabs_vertical) in [(false, false), (true, false), (false, true), (true, true)] {
            app.split_stacked = stacked;
            app.tabs_vertical = tabs_vertical;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 700.0))),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                app.ui(ui, &mut frame);
                let tab_rect = |p: usize| {
                    let group = &app.panes[p];
                    let id = egui::Id::unique(("tab", group.tabs[group.selected].id));
                    ctx.read_response(id).expect("pane's tab").rect
                };
                let first = tab_rect(0);
                let second = tab_rect(1);
                if stacked {
                    assert!(first.bottom() < second.top(), "vertical tabs: {tabs_vertical}, {first:?}, {second:?}");
                } else {
                    assert!(first.right() < second.left(), "vertical tabs: {tabs_vertical}, {first:?}, {second:?}");
                }
            }).drop_without_applying_deltas();
        }
    }

    #[test]
    fn changing_split_layout_preserves_the_list_scroll_position() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        let mut frame = eframe::Frame::_new_kittest();
        app.dual = true;
        let pane = app.panes[0].pane_mut();
        pane.path = PathBuf::from("scrollPositionTest");
        let entries = (0..160).map(|i| {
            let name = format!("file{i:03}");
            fsx::Entry::new(pane.path.join(&name), name.into(), None, None)
        }).collect();
        pane.set_entries(entries, (fsx::SortKey::Name, true), false);
        pane.move_cursor(80, false);

        let mut display = |app: &mut App| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 700.0))),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| app.ui(ui, &mut frame)).drop_without_applying_deltas();
            app.panes[0].pane().scroll_y
        };

        let before = display(&mut app);
        assert!(before > 0.0, "initial list did not scroll");
        app.split_stacked = true;
        assert_eq!(display(&mut app), before);
        app.dual = false;
        assert_eq!(display(&mut app), before);
    }

    #[test]
    fn ctrl_i_previews_the_current_file() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        let mut frame = eframe::Frame::_new_kittest();
        let pane = app.panes[0].pane_mut();
        pane.path = PathBuf::from("previewTest");
        let path = pane.path.join("previewTest.txt");
        let entry = fsx::Entry::new(path, "previewTest.txt".into(), None, None);
        let mut folder = fsx::Entry::new(pane.path.join("first"), "first".into(), None, None);
        folder.is_dir = true;
        pane.set_entries(vec![folder, entry], (fsx::SortKey::Name, true), false);

        let modifiers = egui::Modifiers { ctrl: true, command: !cfg!(target_os = "macos"), ..Default::default() };
        let key = |key, pressed, modifiers| egui::Event::Key {
            key, physical_key: None, pressed, repeat: false, modifiers,
        };
        let shortcut = |pressed| key(Key::I, pressed, modifiers);
        let mut send = |app: &mut App, events| {
            let input = egui::RawInput { events, ..Default::default() };
            ctx.run_ui(input, |ui| app.ui(ui, &mut frame)).drop_without_applying_deltas();
        };

        assert!(!app.preview_running);
        send(&mut app, vec![key(Key::ArrowDown, true, egui::Modifiers::NONE), shortcut(true)]);
        assert!(matches!(app.dialog, Some(Dialog::Preview(_))));
        send(&mut app, vec![shortcut(true)]);
        assert!(matches!(app.dialog, Some(Dialog::Preview(_))), "a held key should not close the preview");
        send(&mut app, vec![shortcut(false)]);
        send(&mut app, vec![shortcut(true)]);
        assert!(app.dialog.is_none());

        send(&mut app, vec![shortcut(false), egui::Event::Text("preview".into())]);
        assert!(ctx.egui_wants_keyboard_input(), "filter should have keyboard focus");
        assert_eq!(app.panes[0].pane().view.len(), 1);
        send(&mut app, vec![shortcut(true)]);
        assert!(matches!(app.dialog, Some(Dialog::Preview(_))));
        send(&mut app, vec![key(Key::Escape, true, egui::Modifiers::NONE)]);
        assert!(app.dialog.is_none());
        assert_eq!(app.panes[0].pane().filter, "preview");
    }

    #[test]
    fn stale_preview_does_not_upload_a_texture() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        let stale_req = app.next_req;
        app.next_req += 1;
        app.preview_running = true;
        app.apply(Action::Preview(PathBuf::from("newPreview.txt")), &eframe::Frame::_new_kittest());
        let num_textures = ctx.tex_manager().read().num_allocated();
        app.tx.send(Msg::PreviewReady {
            req: stale_req,
            result: Ok(preview::Content::Raster {
                image: egui::ColorImage::filled([1, 1], egui::Color32::BLACK),
                pdf: false,
            }),
        }).unwrap();
        app.poll();
        assert_eq!(ctx.tex_manager().read().num_allocated(), num_textures);
        assert!(matches!(app.dialog, Some(Dialog::Preview(ref preview)) if preview.req == stale_req + 1));
    }

    /// A dual-pane window on two new folders: `left` holding `files`, and an empty `right`.
    struct TwoPanes {
        ctx: egui::Context,
        app: App,
        frame: eframe::Frame,
        left: PathBuf,
        right: PathBuf,
    }

    impl TwoPanes {
        fn new(test: &str, files: &[&str]) -> Self {
            let root = std::env::temp_dir().join(format!("app8823-{test}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let (left, right) = (root.join("left"), root.join("right"));
            std::fs::create_dir_all(&left).unwrap();
            std::fs::create_dir_all(&right).unwrap();
            for name in files {
                std::fs::write(left.join(name), name).unwrap();
            }
            let ctx = egui::Context::default();
            let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
            app.dual = true;
            app.navigate(0, left.clone(), true);
            app.navigate(1, right.clone(), true);
            let mut this = Self { ctx, app, frame: eframe::Frame::_new_kittest(), left, right };
            this.settle();
            this
        }

        /// One frame, with `modifiers` held while `events` happen.
        fn draw(&mut self, events: Vec<egui::Event>, modifiers: egui::Modifiers) -> Vec<egui::epaint::ClippedShape> {
            self.draw_and(events, modifiers, |_| ()).0
        }

        /// `read` runs at the end of the frame. Only then does egui know for sure where the
        /// frame put its widgets; between frames it may answer with an older frame.
        fn draw_and<R>(
            &mut self,
            mut events: Vec<egui::Event>,
            modifiers: egui::Modifiers,
            read: impl Fn(&egui::Context) -> R,
        ) -> (Vec<egui::epaint::ClippedShape>, R) {
            events.insert(0, egui::Event::ModifiersChanged(modifiers));
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 700.0))),
                events,
                ..Default::default()
            };
            let mut result = None;
            let mut output = self.ctx.run_ui(input, |ui| {
                self.app.ui(ui, &mut self.frame);
                result = Some(read(ui.ctx()));
            });
            output.textures_delta.clear();
            (output.shapes, result.unwrap())
        }

        /// Draw until the listings and file operations running in the background are done.
        fn settle(&mut self) {
            for _ in 0..1000 {
                self.draw(vec![], egui::Modifiers::NONE);
                if self.app.ops == 0 && self.app.panes.iter().all(|group| !group.pane().loading) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("background work did not finish");
        }

        /// Where the list shows the file or folder called `name`.
        fn item(&mut self, name: &str) -> egui::Pos2 {
            text_in(&self.draw(vec![], egui::Modifiers::NONE), name).expect("item in a list")
        }

        fn tab(&mut self, id: u64) -> egui::Rect {
            let tab = egui::Id::unique(("tab", id));
            self.draw_and(vec![], egui::Modifiers::NONE, |ctx| ctx.read_response(tab)).1.expect("tab in a strip").rect
        }

        fn tab_ids(&self, p: usize) -> Vec<u64> {
            self.app.panes[p].tabs.iter().map(|tab| tab.id).collect()
        }

        /// Press the mouse button at `from` and drag to `to`, without releasing.
        fn drag(&mut self, from: egui::Pos2, to: egui::Pos2, modifiers: egui::Modifiers) {
            self.draw(vec![egui::Event::PointerMoved(from), button(from, true)], modifiers);
            self.draw(vec![egui::Event::PointerMoved(from + egui::vec2(12.0, 3.0))], modifiers);
            self.draw(vec![egui::Event::PointerMoved(to)], modifiers);
        }

        fn release(&mut self, at: egui::Pos2, modifiers: egui::Modifiers) {
            self.draw(vec![button(at, false)], modifiers);
            self.settle();
        }

        /// Click what the window shows as `text`: an item in a list, or a button.
        fn click(&mut self, text: &str) {
            let frame = self.draw(vec![], egui::Modifiers::NONE);
            let at = text_in(&frame, text).unwrap_or_else(|| panic!("{text:?} is not on screen"));
            self.draw(vec![egui::Event::PointerMoved(at), button(at, true), button(at, false)], egui::Modifiers::NONE);
            self.settle();
        }

        /// What the keyboard sent, and then whatever that started.
        fn send(&mut self, event: egui::Event) {
            let modifiers = match &event {
                egui::Event::Key { modifiers, .. } => *modifiers,
                _ => egui::Modifiers::NONE,
            };
            self.draw(vec![event], modifiers);
            self.settle();
        }

        fn undo(&mut self) {
            self.send(key(Key::Z, egui::Modifiers::COMMAND));
        }

        fn names(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> =
                std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        }
    }

    impl Drop for TwoPanes {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.left.parent().unwrap());
        }
    }

    /// Where a drawn frame shows `text`.
    fn text_in(frame: &[egui::epaint::ClippedShape], text: &str) -> Option<egui::Pos2> {
        frame.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(shape) if shape.galley.text() == text => Some(shape.visual_bounding_rect().center()),
            _ => None,
        })
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
    }

    fn key(key: Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    /// ⌘/Ctrl+V as it reaches the app (see `clip::shortcuts_to_events`).
    fn paste() -> egui::Event {
        egui::Event::Paste(String::new())
    }

    #[test]
    fn copied_files_are_pasted_from_the_clipboard() {
        let mut t = TwoPanes::new("clip-copy", &["メモ.txt"]);
        t.click("メモ.txt");
        t.send(egui::Event::Copy);
        let held = crate::clip::files().expect("files on the clipboard");
        assert_eq!((held.paths, held.cut), (vec![t.left.join("メモ.txt")], false));
        assert!(text_in(&t.draw(vec![], egui::Modifiers::NONE), "· clipboard: 1 to copy").is_some());

        t.send(key(Key::Tab, egui::Modifiers::NONE));
        t.send(paste());
        assert_eq!(TwoPanes::names(&t.right), ["メモ.txt"]);
        assert_eq!(TwoPanes::names(&t.left), ["メモ.txt"]);
        // A copy stays on the clipboard. Pasted into the folder it came from, it makes a
        // duplicate, without asking.
        t.send(key(Key::Tab, egui::Modifiers::NONE));
        t.send(paste());
        assert_eq!(TwoPanes::names(&t.left), ["メモ (2).txt", "メモ.txt"]);
        assert!(t.app.dialog.is_none());

        // Files that another app put there are pasted just the same.
        let outside = t.left.parent().unwrap().join("from elsewhere.txt");
        std::fs::write(&outside, "x").unwrap();
        assert!(crate::clip::set_files(std::slice::from_ref(&outside), false));
        assert!(text_in(&t.draw(vec![], egui::Modifiers::NONE), "· clipboard: 1 to copy").is_none(), "no longer what this app copied");
        t.send(paste());
        assert_eq!(TwoPanes::names(&t.left), ["from elsewhere.txt", "メモ (2).txt", "メモ.txt"]);
        // On the Mac, ⌥⌘V moves what was copied, as in Finder.
        if cfg!(target_os = "macos") {
            t.send(key(Key::Tab, egui::Modifiers::NONE));
            t.send(key(Key::V, egui::Modifiers::COMMAND | egui::Modifiers::ALT));
            assert!(!outside.exists());
            assert_eq!(TwoPanes::names(&t.right), ["from elsewhere.txt", "メモ.txt"]);
        }
    }

    #[test]
    fn a_cut_moves_the_files_once_and_can_be_undone() {
        let mut t = TwoPanes::new("clip-cut", &["メモ.txt"]);
        t.click("メモ.txt");
        t.send(egui::Event::Cut);
        assert!(text_in(&t.draw(vec![], egui::Modifiers::NONE), "· clipboard: 1 to move").is_some());
        t.send(key(Key::Tab, egui::Modifiers::NONE));
        t.send(paste());
        assert!(TwoPanes::names(&t.left).is_empty());
        assert_eq!(TwoPanes::names(&t.right), ["メモ.txt"]);

        // The clipboard no longer holds them: a second paste has nothing to move.
        assert!(crate::clip::files().is_none());
        t.send(paste());
        assert_eq!(t.app.status, "No files on the clipboard");

        t.undo();
        assert_eq!(t.app.status, "Undone: Moved 1 item(s)");
        assert_eq!(TwoPanes::names(&t.left), ["メモ.txt"]);
        assert!(TwoPanes::names(&t.right).is_empty());
        t.undo();
        assert_eq!(t.app.status, "Nothing to undo");
    }

    #[test]
    fn a_taken_name_asks_before_anything_is_touched() {
        let mut t = TwoPanes::new("clash", &["置換される.txt", "other.txt"]);
        std::fs::write(t.right.join("置換される.txt"), "old").unwrap();
        let read = |t: &TwoPanes| std::fs::read_to_string(t.right.join("置換される.txt")).unwrap();
        t.send(key(Key::A, egui::Modifiers::COMMAND));
        t.send(egui::Event::Copy);
        t.send(key(Key::Tab, egui::Modifiers::NONE));
        t.send(paste());
        assert!(matches!(&t.app.dialog, Some(Dialog::Clash { names, .. }) if names == &["置換される.txt"]));
        assert_eq!((read(&t), TwoPanes::names(&t.right).len()), ("old".into(), 1));

        // Cancel leaves everything as it was.
        t.click("Cancel");
        assert!(t.app.dialog.is_none());
        assert_eq!((read(&t), TwoPanes::names(&t.right).len()), ("old".into(), 1));

        // Replace: the old file goes to the trash, and Ctrl+Z brings it back.
        t.send(paste());
        t.click("Replace");
        assert_eq!(read(&t), "置換される.txt");
        assert_eq!(TwoPanes::names(&t.right), ["other.txt", "置換される.txt"]);
        assert!(fsx::test_trash::holds("置換される.txt"));
        t.undo();
        assert_eq!((read(&t), TwoPanes::names(&t.right).len()), ("old".into(), 1));
        assert_eq!(TwoPanes::names(&t.left), ["other.txt", "置換される.txt"]);
    }

    #[test]
    fn renaming_creating_and_trashing_can_be_undone() {
        let mut t = TwoPanes::new("undo", &["undo-app-test.txt"]);
        let file = t.left.join("undo-app-test.txt");
        t.app.apply(Action::CommitRename(0, file.clone(), "改名.txt".into()), &eframe::Frame::_new_kittest());
        t.settle();
        assert_eq!(TwoPanes::names(&t.left), ["改名.txt"]);
        t.undo();
        assert_eq!(TwoPanes::names(&t.left), ["undo-app-test.txt"]);

        t.app.create_folder(0, "新しいフォルダー".into());
        t.settle();
        assert_eq!(TwoPanes::names(&t.left), ["undo-app-test.txt", "新しいフォルダー"]);
        t.undo();
        assert_eq!(TwoPanes::names(&t.left), ["undo-app-test.txt"]);

        t.click("undo-app-test.txt");
        t.app.apply(Action::Delete(0, false), &eframe::Frame::_new_kittest());
        t.settle();
        assert!(TwoPanes::names(&t.left).is_empty() && fsx::test_trash::holds("undo-app-test.txt"));
        t.undo();
        assert_eq!(TwoPanes::names(&t.left), ["undo-app-test.txt"]);
        assert_eq!(t.app.status, format!("Undone: Moved 1 item(s) to the {}", crate::plat::TRASH));
    }

    #[test]
    fn files_dragged_to_the_other_pane_move_there() {
        let mut t = TwoPanes::new("drag-move", &["メモ.txt", "写真.png", "stays.txt"]);
        // Select two files, then drag one of them: both go.
        let first = t.item("メモ.txt");
        t.draw(vec![egui::Event::PointerMoved(first), button(first, true), button(first, false)], egui::Modifiers::NONE);
        let second = t.item("写真.png");
        t.draw(vec![egui::Event::PointerMoved(second), button(second, true), button(second, false)], egui::Modifiers::COMMAND);
        assert_eq!(t.app.panes[0].pane().selected.len(), 2);

        let over = t.app.pane_rects[1].center();
        t.drag(second, over, egui::Modifiers::NONE);
        assert!(t.app.drag_out.is_none(), "the drag stays inside the window");
        let frame = t.draw(vec![], egui::Modifiers::NONE);
        assert!(text_in(&frame, "Move 2 items to right").is_some(), "the pointer says what a release would do");
        assert_eq!(TwoPanes::names(&t.left).len(), 3, "nothing moves before the release");
        t.release(over, egui::Modifiers::NONE);

        assert_eq!(TwoPanes::names(&t.left), ["stays.txt"]);
        assert_eq!(TwoPanes::names(&t.right), ["メモ.txt", "写真.png"]);
        // Both lists were reloaded.
        assert_eq!(t.app.panes[0].pane().entries.len(), 1);
        assert_eq!(t.app.panes[1].pane().entries.len(), 2);
        assert!(t.app.file_drag.is_none());
    }

    #[test]
    fn the_copy_key_copies_dragged_files_instead() {
        let mut t = TwoPanes::new("drag-copy", &["メモ.txt"]);
        let copy_key = if cfg!(target_os = "macos") { egui::Modifiers::ALT } else { egui::Modifiers::COMMAND };
        let (item, over) = (t.item("メモ.txt"), t.app.pane_rects[1].center());
        t.drag(item, over, copy_key);
        assert!(text_in(&t.draw(vec![], copy_key), "Copy メモ.txt to right").is_some());
        t.release(over, copy_key);
        assert_eq!(TwoPanes::names(&t.left), ["メモ.txt"]);
        assert_eq!(TwoPanes::names(&t.right), ["メモ.txt"]);
    }

    #[test]
    fn a_file_drag_ends_without_a_move_unless_dropped_on_the_other_folder() {
        let mut t = TwoPanes::new("drag-nowhere", &["メモ.txt"]);
        let item = t.item("メモ.txt");
        let over = t.app.pane_rects[1].center();
        let unmoved = |t: &TwoPanes| TwoPanes::names(&t.left) == ["メモ.txt"] && TwoPanes::names(&t.right).is_empty();

        // Released over its own pane.
        let own = t.app.pane_rects[0].center();
        t.drag(item, own, egui::Modifiers::NONE);
        t.release(own, egui::Modifiers::NONE);
        assert!(unmoved(&t));

        // Esc gives the drag up, and leaves the selection alone.
        t.drag(item, over, egui::Modifiers::NONE);
        let esc = egui::Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        t.draw(vec![esc], egui::Modifiers::NONE);
        t.release(over, egui::Modifiers::NONE);
        assert!(unmoved(&t));
        assert_eq!(t.app.panes[0].pane().selected.len(), 1);

        // The other pane shows the same folder: moving the file there would do nothing.
        t.app.navigate(1, t.left.clone(), true);
        t.settle();
        t.drag(item, over, egui::Modifiers::NONE);
        assert!(text_in(&t.draw(vec![], egui::Modifiers::NONE), "メモ.txt to left").is_none(), "nothing is offered");
        t.release(over, egui::Modifiers::NONE);
        assert!(t.app.undo.is_empty() && TwoPanes::names(&t.left) == ["メモ.txt"]);

        // The other pane shows search results, which are not a folder.
        t.app.navigate(1, t.right.clone(), true);
        t.settle();
        t.app.start_search(1, "none".into());
        t.settle();
        t.drag(item, over, egui::Modifiers::NONE);
        t.release(over, egui::Modifiers::NONE);
        assert!(unmoved(&t));
    }

    #[test]
    fn a_file_drag_that_leaves_the_window_is_handed_to_the_os() {
        let mut t = TwoPanes::new("drag-out", &["メモ.txt"]);
        let item = t.item("メモ.txt");
        let over = t.app.pane_rects[1].center();
        t.drag(item, egui::pos2(1100.0, 400.0), egui::Modifiers::NONE);
        let handed = t.app.drag_out.as_ref().expect("OS drag");
        assert_eq!(handed.paths, [t.left.join("メモ.txt")]);
        // Back in the window it is the OS's drag: the release here does not move the file.
        t.draw(vec![egui::Event::PointerMoved(over)], egui::Modifiers::NONE);
        t.release(over, egui::Modifiers::NONE);
        assert_eq!(TwoPanes::names(&t.left), ["メモ.txt"]);
        assert!(t.app.file_drag.is_none());

        // The same with a single pane: inside the window the drag is ours, outside the OS's.
        t.app.drag_out = None;
        t.app.dual = false;
        t.settle();
        let item = t.item("メモ.txt");
        t.drag(item, item + egui::vec2(40.0, 0.0), egui::Modifiers::NONE);
        assert!(t.app.drag_out.is_none() && t.app.file_drag.is_some());
        t.draw(vec![egui::Event::PointerMoved(egui::pos2(400.0, 700.0))], egui::Modifiers::NONE);
        assert!(t.app.drag_out.is_some());
        t.release(egui::pos2(400.0, 700.0), egui::Modifiers::NONE);
        assert_eq!(TwoPanes::names(&t.left), ["メモ.txt"]);
    }

    #[test]
    fn dragged_files_drop_on_folders_wherever_they_are_shown() {
        let mut t = TwoPanes::new("drop-zones", &["a.txt", "b.txt", "c.txt", "d.txt"]);
        let sub = t.left.join("sub");
        let place = t.left.parent().unwrap().join("place");
        for dir in [&sub, &place] {
            std::fs::create_dir(dir).unwrap();
        }
        t.app.quick.push(("A favorite place".into(), place.clone()));
        t.app.refresh_all();
        t.settle();
        let none = egui::Modifiers::NONE;

        // A folder in the list, in the pane the files come from.
        let (from, onto) = (t.item("a.txt"), t.item("sub"));
        t.drag(from, onto, none);
        assert!(text_in(&t.draw(vec![], none), "Move a.txt to sub").is_some());
        t.release(onto, none);
        assert_eq!(TwoPanes::names(&sub), ["a.txt"]);

        // A folder does not go into itself, and nothing says it would.
        let onto = t.item("sub");
        t.drag(onto, onto + egui::vec2(30.0, 0.0), none);
        assert!(text_in(&t.draw(vec![], none), "sub").is_some() && text_in(&t.draw(vec![], none), "Move sub to sub").is_none());
        t.release(onto + egui::vec2(30.0, 0.0), none);
        assert!(sub.is_dir() && TwoPanes::names(&sub) == ["a.txt"]);

        // A place in the sidebar.
        let (from, onto) = (t.item("b.txt"), t.item("A favorite place"));
        t.drag(from, onto, none);
        t.release(onto, none);
        assert_eq!(TwoPanes::names(&place), ["b.txt"]);

        // A tab, here a background tab of the other pane.
        t.app.new_tab(1, place.clone());
        t.app.switch_tab(1, 0);
        t.settle();
        let (from, onto) = (t.item("c.txt"), t.tab(t.tab_ids(1)[1]).center());
        t.drag(from, onto, none);
        assert!(text_in(&t.draw(vec![], none), "Move c.txt to place").is_some());
        t.release(onto, none);
        assert_eq!(TwoPanes::names(&place), ["b.txt", "c.txt"]);

        // A folder of the address bar: out of `sub`, back up into `left`. With a single pane too.
        t.app.dual = false;
        t.app.navigate(0, sub.clone(), true);
        t.settle();
        // ("left" is also listed under RECENT in the sidebar; take the one inside the pane.)
        let frame = t.draw(vec![], none);
        let pane = t.app.pane_rects[0];
        let onto = frame
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "left" => Some(text.visual_bounding_rect().center()).filter(|at| pane.contains(*at)),
                _ => None,
            })
            .expect("the folder in the address bar");
        let from = t.item("a.txt");
        t.drag(from, onto, none);
        assert!(text_in(&t.draw(vec![], none), "Move a.txt to left").is_some());
        t.release(onto, none);
        assert!(TwoPanes::names(&sub).is_empty());
        assert_eq!(TwoPanes::names(&t.left), ["a.txt", "d.txt", "sub"]);
        // Each of these was a move that Ctrl+Z takes back, the last one first.
        t.undo();
        assert_eq!(TwoPanes::names(&sub), ["a.txt"]);
    }

    #[test]
    fn f6_sends_the_selection_to_the_other_pane() {
        let mut t = TwoPanes::new("f6", &["メモ.txt", "stays.txt"]);
        t.click("メモ.txt");
        t.send(key(Key::F6, egui::Modifiers::NONE));
        assert_eq!(TwoPanes::names(&t.left), ["stays.txt"]);
        assert_eq!(TwoPanes::names(&t.right), ["メモ.txt"]);
        // Shift+F6 copies. From the other pane, it comes back this way.
        t.send(key(Key::Tab, egui::Modifiers::NONE));
        t.send(key(Key::F6, egui::Modifiers::SHIFT));
        assert_eq!(TwoPanes::names(&t.left), ["stays.txt", "メモ.txt"]);
        assert_eq!(TwoPanes::names(&t.right), ["メモ.txt"]);
        // Tab keeps switching panes, and the list keeps the keyboard.
        for active in [0, 1, 0] {
            t.send(key(Key::Tab, egui::Modifiers::NONE));
            assert_eq!(t.app.active, active);
        }
        // With one pane there is nowhere to send to.
        t.app.dual = false;
        t.send(key(Key::F6, egui::Modifiers::NONE));
        assert!(t.app.status.starts_with("Show the second pane first"));
        assert_eq!(TwoPanes::names(&t.left), ["stays.txt", "メモ.txt"]);
    }

    #[test]
    fn the_sidebar_can_be_hidden_and_shown() {
        let mut t = TwoPanes::new("sidebar", &[]);
        let shown = |t: &mut TwoPanes| text_in(&t.draw(vec![], egui::Modifiers::NONE), "FAVORITES").is_some();
        assert!(shown(&mut t));
        let wide = t.app.pane_rects[0].width();
        t.send(key(Key::B, egui::Modifiers::COMMAND));
        assert!(!shown(&mut t));
        assert!(t.app.pane_rects[0].width() > wide, "the panes take the room");
        t.send(key(Key::B, egui::Modifiers::COMMAND));
        assert!(shown(&mut t));
    }

    #[test]
    fn tab_is_kept_from_egui_outside_dialogs() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        let tab = |modifiers| egui::RawInput { events: vec![key(Key::Tab, modifiers)], ..Default::default() };
        let mut raw = tab(egui::Modifiers::NONE);
        app.raw_input_hook(&ctx, &mut raw);
        assert!(raw.events.is_empty() && app.tab_pressed);
        // Ctrl+Tab (next tab) is not egui's key, and passes.
        let mut raw = tab(egui::Modifiers::CTRL);
        app.raw_input_hook(&ctx, &mut raw);
        assert_eq!(raw.events.len(), 1);
        // In a dialog Tab walks through its buttons, as usual.
        app.dialog = Some(Dialog::Help);
        let mut raw = tab(egui::Modifiers::NONE);
        app.raw_input_hook(&ctx, &mut raw);
        assert_eq!(raw.events.len(), 1);
    }

    #[test]
    fn a_tab_dragged_to_the_other_pane_moves_there() {
        let mut t = TwoPanes::new("drag-tab", &[]);
        t.app.new_tab(0, t.left.clone());
        t.app.new_tab(1, t.right.clone());
        t.settle();
        let (left, right) = (t.tab_ids(0), t.tab_ids(1));
        let moved = left[0]; // a background tab

        // Onto the second tab of the other strip, left of its middle: it goes between the two.
        let from = t.tab(moved).center();
        let onto = t.tab(right[1]).left_center() + egui::vec2(3.0, 0.0);
        t.drag(from, onto, egui::Modifiers::NONE);
        assert_eq!(t.tab_ids(0), left, "nothing moves before the release");
        t.release(onto, egui::Modifiers::NONE);
        assert_eq!(t.tab_ids(0), [left[1]]);
        assert_eq!(t.tab_ids(1), [right[0], moved, right[1]]);
        assert_eq!((t.app.active, t.app.panes[1].tabs[t.app.panes[1].selected].id), (1, moved));
        assert!(t.app.tab_drag.is_none());

        // Back, onto the file list: it goes to the end of that strip. Esc first gives a drag up.
        let from = t.tab(moved).center();
        let onto = t.app.pane_rects[0].center();
        t.drag(from, onto, egui::Modifiers::NONE);
        let esc = egui::Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        t.draw(vec![esc], egui::Modifiers::NONE);
        t.release(onto, egui::Modifiers::NONE);
        assert_eq!(t.tab_ids(1), [right[0], moved, right[1]]);
        t.drag(from, onto, egui::Modifiers::NONE);
        t.release(onto, egui::Modifiers::NONE);
        assert_eq!(t.tab_ids(0), [left[1], moved]);
        assert_eq!(t.tab_ids(1), right);
        assert_eq!((t.app.active, t.app.panes[0].selected), (0, 1));
    }

    #[test]
    fn the_last_tab_of_a_pane_leaves_a_new_tab_behind() {
        let mut t = TwoPanes::new("drag-last-tab", &["メモ.txt"]);
        let (moved, other) = (t.tab_ids(0)[0], t.tab_ids(1)[0]);
        // A search is still running in the tab when it moves.
        t.app.start_search(0, "メモ".into());
        let req = t.app.panes[0].pane().req;
        let from = t.tab(moved).center();
        let onto = t.app.pane_rects[1].center();
        t.drag(from, onto, egui::Modifiers::NONE);
        t.release(onto, egui::Modifiers::NONE);

        assert_eq!(t.tab_ids(1), [other, moved]);
        let behind = t.tab_ids(0);
        assert!(behind.len() == 1 && behind[0] != moved);
        assert_eq!(t.app.panes[0].pane().path, t.left);
        // What the search finds reaches the tab in its new pane.
        let found = fsx::Entry::new(t.left.join("late.txt"), "late.txt".into(), None, None);
        t.app.tx.send(Msg::SearchBatch { pane: 0, req, items: vec![found], scanned: 9 }).unwrap();
        t.app.poll();
        let pane = t.app.panes[1].pane();
        assert!(pane.entries.iter().any(|e| e.name == "late.txt"));
        assert_eq!(pane.search.as_ref().map(|s| s.scanned), Some(9));
    }

    #[test]
    fn the_second_pane_defers_its_listing_until_shown() {
        let ctx = egui::Context::default();
        let mut app = App::new(&eframe::CreationContext::_new_kittest(ctx.clone()));
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |app: &mut App| {
            ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui, &mut frame))
                .drop_without_applying_deltas();
        };

        app.refresh_all();
        draw(&mut app);
        assert_eq!(app.panes[1].pane().req, 0);
        app.dual = true;
        draw(&mut app);
        let req = app.panes[1].pane().req;
        assert_ne!(req, 0);
        draw(&mut app);
        assert_eq!(app.panes[1].pane().req, req);
    }
}
