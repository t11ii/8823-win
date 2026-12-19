//! Explorer's OLE callbacks run on the UI thread, between frames. Use the last
//! drawn layout even if Enter and Drop both arrive before the next repaint.

use super::{App, DropOptions, DropZone, FileDrag, OnDrop, PathBuf, egui, fsx};

#[cfg(windows)]
pub(super) mod win;

struct Hover {
    drag: FileDrag,
    client: Option<egui::Pos2>,
    options: DropOptions,
}

impl Hover {
    fn pos(&self, scale: f32) -> Option<egui::Pos2> {
        self.client.map(|p| p / scale)
    }
}

#[derive(Default)]
pub(super) struct Inbox {
    zones: Vec<DropZone>,
    scale: f32,
    hover: Option<Hover>,
    pending: Vec<fsx::Transfer>,
}

impl Inbox {
    pub(super) fn enter(&mut self, paths: Vec<PathBuf>, client: Option<egui::Pos2>, options: DropOptions) -> OnDrop {
        self.leave();
        if self.zones.is_empty() || paths.is_empty() || paths.iter().any(|p| !p.is_absolute() || p.file_name().is_none()) {
            return OnDrop::Refused;
        }
        self.hover = Some(Hover { drag: FileDrag::new(paths), client, options });
        self.update(client, options, false)
    }

    pub(super) fn update(&mut self, client: Option<egui::Pos2>, options: DropOptions, release: bool) -> OnDrop {
        let Some(hover) = &mut self.hover else { return OnDrop::Refused };
        hover.client = client;
        hover.options = options;
        let target = DropZone::at(&self.zones, hover.pos(self.scale));
        let action = hover.drag.drop_on(target, options);
        if release {
            let hover = self.hover.take().unwrap();
            if let Some(job) = hover.drag.release(target, action) {
                self.pending.push(job);
            }
        }
        action
    }

    pub(super) fn leave(&mut self) {
        self.hover = None;
    }
}

impl App {
    pub(super) fn incoming_tick(&mut self, ui: &egui::Ui) {
        // Never re-import a selection we just handed off to SHDoDragDrop.
        let blocked = self.dialog.is_some()
            || egui::Popup::is_any_open(ui.ctx())
            || self.file_drag.is_some()
            || self.tab_drag.is_some()
            || self.drag_out.as_ref().is_some_and(|d| d.released.is_none());
        let mut inbox = self.incoming.borrow_mut();
        let Inbox { zones, scale, hover, pending } = &mut *inbox;
        std::mem::swap(zones, &mut self.drop_zones);
        *scale = ui.ctx().pixels_per_point();
        if blocked {
            zones.clear();
            *hover = None;
        }
        let spring = hover.as_mut().and_then(|hover| {
            let Some(pos) = hover.pos(*scale) else {
                hover.drag.held_over = None;
                return None;
            };
            let target = DropZone::at(zones, Some(pos));
            let action = hover.drag.drop_on(target, hover.options);
            hover.drag.hover(ui, pos, target, action, self.spring_after)
        });
        let jobs = std::mem::take(pending);
        drop(inbox);
        if let Some((folder, spring)) = spring {
            self.open_spring(folder, spring);
        }
        for job in jobs {
            self.transfer(job.sources, job.dest, job.mv, None);
        }
    }
}
