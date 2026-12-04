//! The preview panel: what the item under the cursor looks like. File reads and decoding
//! happen on a worker thread, and only while the panel is open.

use crate::fsx::{Bg, Entry, Msg};
use eframe::egui::{self, ColorImage, Key, Modifiers, TextureHandle};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const TEXT_BYTES: usize = 64 * 1024;
const RASTER_EDGE: u32 = 1280;
const MEDIA_BYTES: u64 = 80 * 1024 * 1024;
/// How long the item shown before stays on screen while the next one loads. Most files
/// load faster than this, so walking down a list does not flicker.
const KEEP: Duration = Duration::from_millis(200);
/// The minimum panel width when the window has room for it.
pub const MIN_WIDTH: f32 = 180.0;

pub enum Content<T> {
    Raster { image: T, pdf: bool },
    Text { text: String, truncated: bool },
}

pub type LoadResult = Result<Content<ColorImage>, String>;

enum State {
    Waiting,
    Loading,
    Ready(Result<Content<TextureHandle>, String>),
}

/// The item shown, as the file list had it. A file that has changed since is read again.
struct Item {
    path: PathBuf,
    name: String,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
}

pub struct Preview {
    pub req: u64,
    item: Option<Item>,
    state: State,
    /// What the item before this one looked like (see `KEEP`), and since when it is stale.
    before: Option<Content<TextureHandle>>,
    since: Instant,
    reset_scroll: bool,
}

impl Preview {
    /// A panel with nothing in it yet.
    pub fn new() -> Self {
        Self {
            req: 0,
            item: None,
            state: State::Ready(Err(String::new())),
            before: None,
            since: Instant::now(),
            reset_scroll: true,
        }
    }

    pub fn shows(&self, entry: Option<&Entry>) -> bool {
        match (&self.item, entry) {
            (None, None) => true,
            (Some(item), Some(e)) => {
                item.path == e.path && item.is_dir == e.is_dir && item.size == e.size && item.modified == e.modified
            }
            _ => false,
        }
    }

    /// Show another item. A file waits for `start`; a folder has nothing to load.
    pub fn set(&mut self, req: u64, entry: Option<&Entry>) {
        self.req = req;
        self.item = entry.map(|e| Item {
            path: e.path.clone(),
            name: e.name.clone(),
            is_dir: e.is_dir,
            size: e.size,
            modified: e.modified,
        });
        let loads = entry.is_some_and(|e| !e.is_dir);
        let next = if loads { State::Waiting } else { State::Ready(Err(String::new())) };
        if let State::Ready(shown) = std::mem::replace(&mut self.state, next) {
            self.before = shown.ok().filter(|_| loads);
            self.since = Instant::now();
        } else if !loads {
            self.before = None;
        }
    }

    /// The caller starts a waiting request only when the previous worker has finished.
    pub fn start(&mut self, bg: Bg) -> bool {
        let (State::Waiting, Some(item)) = (&self.state, &self.item) else {
            return false;
        };
        let req = self.req;
        let path = item.path.clone();
        match std::thread::Builder::new()
            .name("preview".into())
            .spawn(move || {
                bg.send(Msg::PreviewReady {
                    req,
                    result: load(&path),
                });
            }) {
            Ok(_) => {
                self.state = State::Loading;
                true
            }
            Err(err) => {
                self.state = State::Ready(Err(format!("Could not start preview. {err}")));
                false
            }
        }
    }

    pub fn finish(&mut self, ctx: &egui::Context, result: LoadResult) {
        let result = result.map(|content| match content {
            Content::Raster { image, pdf } => Content::Raster {
                image: ctx.load_texture("preview", image, egui::TextureOptions::LINEAR),
                pdf,
            },
            Content::Text { text, truncated } => Content::Text { text, truncated },
        });
        self.state = State::Ready(result);
        self.before = None;
        self.reset_scroll = true;
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        // A panel is as wide as what is in it: fill it, or it would change with every item.
        ui.set_min_width(ui.available_width());
        let Some(item) = &self.item else { return };
        ui.add(egui::Label::new(egui::RichText::new(&item.name).strong()).truncate())
            .on_hover_text(item.path.display().to_string());
        let modified = crate::fsx::format_time(item.modified);
        let kind = if item.is_dir { "Folder".to_string() } else { crate::fsx::human_size(item.size) };
        let details = if modified.is_empty() { kind } else { format!("{kind}  ·  {modified}") };
        ui.add(egui::Label::new(egui::RichText::new(details).weak().size(12.0)).truncate());
        ui.add_space(6.0);

        let content = match &self.state {
            State::Ready(Ok(content)) => content,
            State::Ready(Err(message)) => {
                if !message.is_empty() {
                    ui.weak(message);
                }
                return;
            }
            State::Waiting | State::Loading => {
                let wait = KEEP.saturating_sub(self.since.elapsed());
                if wait.is_zero() {
                    self.before = None;
                    ui.weak("Loading…");
                    return;
                }
                ui.ctx().request_repaint_after(wait);
                let Some(before) = &self.before else { return };
                before
            }
        };
        match content {
            Content::Raster { image, pdf } => {
                if *pdf {
                    ui.weak("Page 1");
                }
                // Never larger than the picture itself: a small icon stays sharp.
                ui.add(
                    egui::Image::new(egui::load::SizedTexture::from_handle(image))
                        .fit_to_original_size(1.0)
                        .max_size(ui.available_size()),
                );
            }
            Content::Text { text, truncated } => {
                if *truncated {
                    ui.weak("Showing the first 64 KiB");
                }
                if text.is_empty() {
                    ui.weak("Empty file");
                    return;
                }
                let mut scroll = egui::ScrollArea::vertical().id_salt("preview_text").auto_shrink([false, false]);
                if std::mem::take(&mut self.reset_scroll) {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).monospace().size(12.0)).wrap());
                });
            }
        }
    }
}

fn shortcut_modifiers(modifiers: Modifiers) -> bool {
    modifiers.matches_exact(Modifiers::CTRL)
        || (cfg!(target_os = "macos") && modifiers.matches_exact(Modifiers::MAC_CMD))
}

pub fn consume_shortcut(input: &mut egui::InputState) -> bool {
    if !input.key_pressed(Key::I) {
        return false;
    }
    let mut pressed = false;
    input.events.retain(|e| {
        if let egui::Event::Key {
            key: Key::I,
            pressed: true,
            repeat,
            modifiers,
            ..
        } = e
            && shortcut_modifiers(*modifiers)
        {
            pressed |= !repeat;
            false
        } else {
            true
        }
    });
    pressed
}

fn load(path: &Path) -> LoadResult {
    let metadata = path
        .metadata()
        .map_err(|err| format!("Could not read file. {err}"))?;
    if !metadata.is_file() {
        return Err("Preview is available for regular files.".into());
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let pdf = ext == "pdf";
    if pdf || crate::thumbs::is_image(&ext) {
        if metadata.len() > MEDIA_BYTES {
            return Err("Preview is limited to images and PDFs up to 80 MiB.".into());
        }
        let image = if pdf {
            crate::osimg::pdf_preview(path, RASTER_EDGE).ok_or("Could not preview this PDF.")?
        } else {
            crate::osimg::preview_image(path, RASTER_EDGE).ok_or("Could not preview this image.")?
        };
        return Ok(Content::Raster { image, pdf });
    }
    read_text(path)
        .map_err(|err| format!("Could not read file. {err}"))?
        .ok_or_else(|| "No preview".into())
}

fn read_text(path: &Path) -> std::io::Result<Option<Content<ColorImage>>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((TEXT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > TEXT_BYTES;
    bytes.truncate(TEXT_BYTES);
    Ok(decode_text(&bytes, truncated).map(|text| Content::Text { text, truncated }))
}

fn decode_text(bytes: &[u8], truncated: bool) -> Option<String> {
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        let little_endian = bytes[0] == 0xff;
        let units = bytes[2..].chunks_exact(2);
        if !truncated && !units.remainder().is_empty() {
            return None;
        }
        let mut units: Vec<u16> = units
            .map(|b| {
                let pair = [b[0], b[1]];
                if little_endian {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            })
            .collect();
        if truncated && units.last().is_some_and(|u| (0xd800..=0xdbff).contains(u)) {
            units.pop();
        }
        String::from_utf16(&units).ok()?
    } else {
        let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
        match std::str::from_utf8(bytes) {
            Ok(text) => text.to_string(),
            Err(err) if truncated && err.error_len().is_none() => {
                std::str::from_utf8(&bytes[..err.valid_up_to()])
                    .ok()?
                    .to_string()
            }
            Err(_) => return None,
        }
    };
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t' | '\u{000c}'))
    {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(extension: &str, bytes: &[u8]) -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "8823Preview{}-{nonce}.{extension}",
                std::process::id()
            ));
            File::options()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap()
                .write_all(bytes)
                .unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn reads_only_the_prefix_and_keeps_whole_characters() {
        let mut bytes = vec![b'a'; TEXT_BYTES - 1];
        bytes.extend("日本語".as_bytes());
        let file = Fixture::new("txt", &bytes);
        let Content::Text { text, truncated } = load(&file.0).unwrap() else {
            panic!("expected text");
        };
        assert!(truncated);
        assert_eq!(text.len(), TEXT_BYTES - 1);
        assert_eq!(
            decode_text(&[0xff, 0xfe, 0xe5, 0x65], false).as_deref(),
            Some("日")
        );
        assert!(decode_text(b"hello\0binary", false).is_none());
    }

    #[test]
    fn image_preview_is_bounded() {
        let image = image::RgbImage::from_pixel(1600, 800, image::Rgb([40, 60, 80]));
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let file = Fixture::new("PNG", &png.into_inner());
        let Content::Raster { image, pdf: false } = load(&file.0).unwrap() else {
            panic!("expected an image");
        };
        assert_eq!(image.size, [RASTER_EDGE as usize, RASTER_EDGE as usize / 2]);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn pdf_preview_renders_the_first_page_with_its_rotation() {
        let stream =
            |draw: &str| format!("<< /Length {} >>\nstream\n{draw}\nendstream", draw.len());
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Rotate 90 /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 200] /Resources << >> /Contents 6 0 R >>".into(),
            stream("1 0 0 rg 0 0 100 200 re f"),
            stream("0 0 1 rg 0 0 100 200 re f"),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            writeln!(&mut pdf, "{} 0 obj\n{object}\nendobj", i + 1).unwrap();
        }
        let xref = pdf.len();
        let count = objects.len() + 1;
        write!(&mut pdf, "xref\n0 {count}\n0000000000 65535 f \n").unwrap();
        for offset in offsets {
            writeln!(&mut pdf, "{offset:010} 00000 n ").unwrap();
        }
        writeln!(
            &mut pdf,
            "trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
        )
        .unwrap();

        let file = Fixture::new("pdf", &pdf);
        // Exercise repeated previews from separate worker threads.
        for _ in 0..2 {
            let result = std::thread::scope(|s| s.spawn(|| load(&file.0)).join().unwrap());
            let Content::Raster { image, pdf: true } = result.unwrap() else {
                panic!("expected a PDF page");
            };
            let [w, h] = image.size;
            assert_eq!([w, h], [RASTER_EDGE as usize, RASTER_EDGE as usize / 2]);
            // The page fills the picture: it is red in the middle and out towards a corner.
            for (x, y) in [(w / 2, h / 2), (w / 8, h / 8)] {
                let pixel = image.pixels[y * w + x];
                assert!(
                    pixel.r() > 200 && pixel.g() < 50 && pixel.b() < 50,
                    "{x},{y} of {w}x{h} was {pixel:?}"
                );
            }
        }
    }
}
