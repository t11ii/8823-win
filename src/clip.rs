//! Files on the system clipboard, so copy, cut and paste work between 8823 and Explorer,
//! Finder and every other app that takes files that way.
//!
//! - Windows: the classic file list (`CF_HDROP`) plus "Preferred DropEffect", which is how
//!   Explorer tells a cut from a copy. A cut made here is moved by Explorer when it pastes,
//!   and the other way round.
//! - macOS: one file URL per item, as Finder writes them. The pasteboard has no notion of a
//!   cut, so a cut made here is remembered for as long as the pasteboard is unchanged.
//! - Elsewhere, and in tests: a clipboard of our own that only this app sees.
//!
//! The clipboard is read when the user pastes and at no other time.

use eframe::egui;
use std::path::PathBuf;

pub struct Files {
    pub paths: Vec<PathBuf>,
    /// The files were cut: pasting moves them.
    pub cut: bool,
}

/// Whether this module turns ⌘/Ctrl+C/X/V into egui's clipboard events (`shortcuts_to_events`)
/// in place of egui-winit. egui-winit only reports a paste when the clipboard holds text or
/// an image, and files copied in Explorer come with neither.
pub const OWN_SHORTCUTS: bool = cfg!(any(windows, target_os = "macos"));

#[cfg(all(windows, not(test)))]
use win as os;
#[cfg(all(target_os = "macos", not(test)))]
use mac::general as os;
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
use local as os;

/// Put the files on the clipboard, replacing what it held. False if that failed.
pub fn set_files(paths: &[PathBuf], cut: bool) -> bool {
    !paths.is_empty() && os::set_files(paths, cut)
}

/// The files on the clipboard, if it holds any.
pub fn files() -> Option<Files> {
    os::files().filter(|f| !f.paths.is_empty())
}

/// Empty the clipboard: after a cut was pasted, its files are no longer where it says.
pub fn clear() {
    os::clear()
}

/// The text on the clipboard, for pasting into a text field.
pub fn text() -> Option<String> {
    os::text()
}

/// A number that changes whenever the clipboard's content does.
pub fn generation() -> u64 {
    os::generation()
}

/// Replace the key presses that mean cut, copy and paste with egui's clipboard events, the
/// way egui-winit would, except that a paste is always reported: with the clipboard's text
/// for text fields, or with none.
pub fn shortcuts_to_events(events: &mut [egui::Event], text: impl Fn() -> Option<String>) {
    use egui::Key;
    let windows = cfg!(windows);
    for event in events {
        let egui::Event::Key { key, pressed: true, modifiers: m, .. } = *event else { continue };
        let plain = m.command_only();
        *event = if key == Key::Cut || (plain && key == Key::X) || (windows && m.shift && key == Key::Delete) {
            egui::Event::Cut
        } else if key == Key::Copy || (plain && key == Key::C) || (windows && m.ctrl && key == Key::Insert) {
            egui::Event::Copy
        } else if key == Key::Paste || (plain && key == Key::V) || (windows && m.shift && key == Key::Insert) {
            egui::Event::Paste(text().unwrap_or_default().replace("\r\n", "\n"))
        } else {
            continue;
        };
    }
}

/// A clipboard inside the app, one per thread so tests do not see each other's.
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
mod local {
    use super::Files;
    use std::cell::RefCell;
    use std::path::PathBuf;

    #[derive(Default)]
    struct Board {
        files: Option<(Vec<PathBuf>, bool)>,
        generation: u64,
    }

    thread_local! {
        static BOARD: RefCell<Board> = RefCell::default();
    }

    fn put(files: Option<(Vec<PathBuf>, bool)>) {
        BOARD.with_borrow_mut(|b| {
            b.files = files;
            b.generation += 1;
        });
    }

    pub fn set_files(paths: &[PathBuf], cut: bool) -> bool {
        put(Some((paths.to_vec(), cut)));
        true
    }

    pub fn files() -> Option<Files> {
        BOARD.with_borrow(|b| b.files.clone()).map(|(paths, cut)| Files { paths, cut })
    }

    pub fn clear() {
        put(None)
    }

    pub fn text() -> Option<String> {
        None
    }

    pub fn generation() -> u64 {
        BOARD.with_borrow(|b| b.generation)
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::PathBuf;

    use objc2::ClassType;
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString, NSPasteboardURLReadingFileURLsOnlyKey, NSPasteboardWriting};
    use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSURL};

    /// File URLs, which is what Finder writes and reads, and the paths as text for a paste
    /// into an editor (Finder adds the names there).
    pub fn write(board: &NSPasteboard, paths: &[PathBuf]) -> bool {
        let urls: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
            .iter()
            .map(|p| {
                let path = NSString::from_str(&p.to_string_lossy());
                // A link is copied as the link, not as what it points at.
                let is_dir = std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
                ProtocolObject::from_retained(NSURL::fileURLWithPath_isDirectory(&path, is_dir))
            })
            .collect();
        board.clearContents();
        if !board.writeObjects(&NSArray::from_retained_slice(&urls)) {
            return false;
        }
        let text: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        // SAFETY: an AppKit constant.
        board.setString_forType(&NSString::from_str(&text.join("\n")), unsafe { NSPasteboardTypeString });
        true
    }

    pub fn read(board: &NSPasteboard) -> Vec<PathBuf> {
        let classes = NSArray::from_slice(&[NSURL::class()]);
        let files_only = NSNumber::new_bool(true);
        // SAFETY: an AppKit constant, and the option it names takes a boolean number.
        let options = NSDictionary::from_slices(&[unsafe { NSPasteboardURLReadingFileURLsOnlyKey }], &[files_only.as_ref()]);
        // SAFETY: NSURL can be read from a pasteboard, and the options are as documented.
        let Some(objects) = (unsafe { board.readObjectsForClasses_options(&classes, Some(&options)) }) else { return Vec::new() };
        objects
            .iter()
            .filter_map(|object| object.downcast::<NSURL>().ok())
            // Finder hands out file references (file:///.file/id=…); ask for the path form.
            .filter_map(|url| url.filePathURL().unwrap_or(url).path())
            .map(|path| as_stored(PathBuf::from(path.to_string())))
            .collect()
    }

    /// A URL gives its path with kana decomposed (ダ as タ + ゛), whatever the name on disk
    /// looks like. Used as it is, a copy of the file would get the decomposed name. Ask the
    /// file system for the path as it is stored.
    fn as_stored(path: PathBuf) -> PathBuf {
        let is_link = path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
        if !is_link {
            return path.canonicalize().unwrap_or(path);
        }
        // For a link that would give what it points at. Take its folder, and look the name up.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return path };
        let Ok(parent) = parent.canonicalize() else { return path };
        let key = |name: &std::ffi::OsStr| crate::text::display_name(name);
        let stored = std::fs::read_dir(&parent).ok().and_then(|dir| dir.flatten().map(|e| e.file_name()).find(|n| key(n) == key(name)));
        parent.join(stored.as_deref().unwrap_or(name))
    }

    pub fn text(board: &NSPasteboard) -> Option<String> {
        // SAFETY: an AppKit constant.
        board.stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string())
    }

    /// The clipboard every app shares.
    #[cfg_attr(test, allow(dead_code))]
    pub mod general {
        use super::super::Files;
        use objc2_app_kit::NSPasteboard;
        use std::path::PathBuf;
        use std::sync::Mutex;

        /// What this app wrote, and the pasteboard's change count right after. While it still
        /// has that count, it holds exactly this: the paths as we know them, and whether
        /// they were cut.
        static OURS: Mutex<Option<(isize, Vec<PathBuf>, bool)>> = Mutex::new(None);

        pub fn set_files(paths: &[PathBuf], cut: bool) -> bool {
            let board = NSPasteboard::generalPasteboard();
            let written = super::write(&board, paths);
            *OURS.lock().unwrap() = written.then(|| (board.changeCount(), paths.to_vec(), cut));
            written
        }

        pub fn files() -> Option<Files> {
            let board = NSPasteboard::generalPasteboard();
            if let Some((count, paths, cut)) = &*OURS.lock().unwrap()
                && *count == board.changeCount()
            {
                return Some(Files { paths: paths.clone(), cut: *cut });
            }
            Some(Files { paths: super::read(&board), cut: false })
        }

        pub fn clear() {
            NSPasteboard::generalPasteboard().clearContents();
        }

        pub fn text() -> Option<String> {
            super::text(&NSPasteboard::generalPasteboard())
        }

        pub fn generation() -> u64 {
            NSPasteboard::generalPasteboard().changeCount() as u64
        }
    }
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) mod win {
    use super::Files;
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
        SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows_sys::Win32::UI::Shell::DragQueryFileW;

    /// The clipboard, open for this thread until dropped. Another app may hold it for a
    /// moment, so opening is tried for a little while.
    struct Open;

    impl Open {
        fn new() -> Option<Self> {
            for attempt in 0..10 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                if unsafe { OpenClipboard(null_mut()) } != 0 {
                    return Some(Open);
                }
            }
            None
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }

    /// The format in which Explorer says whether pasting should copy or move.
    fn drop_effect_format() -> u32 {
        let name: Vec<u16> = "Preferred DropEffect".encode_utf16().chain(Some(0)).collect();
        unsafe { RegisterClipboardFormatW(name.as_ptr()) }
    }

    /// A movable global block holding `bytes`, as the clipboard wants its data.
    pub(crate) unsafe fn global(bytes: &[u8]) -> Option<HGLOBAL> {
        unsafe {
            let h = GlobalAlloc(GHND, bytes.len());
            if h.is_null() {
                return None;
            }
            let base = GlobalLock(h) as *mut u8;
            if base.is_null() {
                GlobalFree(h);
                return None;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), base, bytes.len());
            GlobalUnlock(h);
            Some(h)
        }
    }

    /// A CF_HDROP block: DROPFILES header, then NUL-separated wide paths, then a final NUL.
    pub(crate) unsafe fn hdrop(paths: &[PathBuf]) -> Option<HGLOBAL> {
        const HEADER: usize = 20; // DROPFILES: pFiles u32, pt POINT, fNC BOOL, fWide BOOL
        let mut block = vec![0u8; HEADER];
        block[..4].copy_from_slice(&(HEADER as u32).to_ne_bytes());
        block[16..20].copy_from_slice(&1i32.to_ne_bytes());
        for unit in paths.iter().flat_map(|p| p.as_os_str().encode_wide().chain(Some(0))).chain(Some(0)) {
            block.extend_from_slice(&unit.to_ne_bytes());
        }
        unsafe { global(&block) }
    }

    /// Give `data` to the open clipboard, which owns it from then on.
    unsafe fn set(format: u32, data: Option<HGLOBAL>) -> bool {
        let Some(h) = data else { return false };
        unsafe {
            if SetClipboardData(format, h).is_null() {
                GlobalFree(h);
                return false;
            }
        }
        true
    }

    /// The bytes the open clipboard holds in `format`.
    unsafe fn get(format: u32) -> Option<Vec<u8>> {
        unsafe {
            let h = GetClipboardData(format);
            if h.is_null() {
                return None;
            }
            let base = GlobalLock(h) as *const u8;
            if base.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(base, GlobalSize(h)).to_vec();
            GlobalUnlock(h);
            Some(bytes)
        }
    }

    pub fn set_files(paths: &[PathBuf], cut: bool) -> bool {
        let Some(_open) = Open::new() else { return false };
        unsafe {
            EmptyClipboard();
            if !set(CF_HDROP as u32, hdrop(paths)) {
                return false;
            }
            // What Explorer itself writes: move for a cut, copy-or-link for a copy.
            let effect = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY | DROPEFFECT_LINK };
            set(drop_effect_format(), global(&effect.to_ne_bytes()));
        }
        true
    }

    /// Copy the names while the clipboard or the OLE data object still owns the HDROP.
    pub(crate) unsafe fn read_hdrop(list: *mut c_void) -> Option<Vec<PathBuf>> {
        unsafe {
            if list.is_null() {
                return None;
            }
            let count = DragQueryFileW(list, u32::MAX, null_mut(), 0);
            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                let len = DragQueryFileW(list, i, null_mut(), 0) as usize;
                let mut name = vec![0u16; len + 1];
                let got = DragQueryFileW(list, i, name.as_mut_ptr(), name.len() as u32) as usize;
                if got == 0 || got != len {
                    return None;
                }
                paths.push(PathBuf::from(OsString::from_wide(&name[..got])));
            }
            (!paths.is_empty()).then_some(paths)
        }
    }

    pub fn files() -> Option<Files> {
        let _open = Open::new()?;
        unsafe {
            let paths = read_hdrop(GetClipboardData(CF_HDROP as u32))?;
            let effect = get(drop_effect_format()).and_then(|b| Some(u32::from_ne_bytes(b.get(..4)?.try_into().ok()?)));
            Some(Files { paths, cut: effect.is_some_and(|e| e & DROPEFFECT_MOVE != 0) })
        }
    }

    pub fn clear() {
        if let Some(_open) = Open::new() {
            unsafe { EmptyClipboard() };
        }
    }

    pub fn text() -> Option<String> {
        let _open = Open::new()?;
        let bytes = unsafe { get(CF_UNICODETEXT as u32) }?;
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_ne_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
        Some(String::from_utf16_lossy(&units))
    }

    pub fn generation() -> u64 {
        unsafe { GetClipboardSequenceNumber() as u64 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Key, Modifiers};

    fn key(key: Key, modifiers: Modifiers, pressed: bool) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }
    }

    #[test]
    fn clipboard_shortcuts_become_clipboard_events() {
        let mut events = vec![
            key(Key::C, Modifiers::COMMAND, true),
            key(Key::X, Modifiers::COMMAND, true),
            key(Key::V, Modifiers::COMMAND, true),
            // Not the plain shortcuts: these stay keys (copy path, paste and move).
            key(Key::C, Modifiers::COMMAND | Modifiers::SHIFT, true),
            key(Key::V, Modifiers::COMMAND | Modifiers::ALT, true),
            key(Key::V, Modifiers::COMMAND, false),
            key(Key::V, Modifiers::NONE, true),
        ];
        shortcuts_to_events(&mut events, || Some("one\r\ntwo".into()));
        assert!(matches!(events[0], egui::Event::Copy));
        assert!(matches!(events[1], egui::Event::Cut));
        assert!(matches!(&events[2], egui::Event::Paste(text) if text == "one\ntwo"));
        assert!(events[3..].iter().all(|e| matches!(e, egui::Event::Key { .. })));

        // Files copied in Explorer come without text: the paste is reported all the same.
        let mut events = vec![key(Key::V, Modifiers::COMMAND, true)];
        shortcuts_to_events(&mut events, || None);
        assert!(matches!(&events[0], egui::Event::Paste(text) if text.is_empty()));
    }

    /// The real pasteboard code, on a pasteboard of its own so the user's clipboard is left alone.
    #[cfg(target_os = "macos")]
    #[test]
    fn files_roundtrip_through_a_pasteboard() {
        let dir = std::env::temp_dir().join(format!("app8823-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("フォルダ")).unwrap();
        std::fs::write(dir.join("メモ.txt"), "x").unwrap();
        // The temp folder is reached through a link (/var → /private/var); paths come back resolved.
        let dir = dir.canonicalize().unwrap();
        let paths = vec![dir.join("メモ.txt"), dir.join("フォルダ")];

        std::os::unix::fs::symlink(&paths[0], dir.join("リンク")).unwrap();
        let paths = [paths, vec![dir.join("リンク")]].concat();

        let board = objc2_app_kit::NSPasteboard::pasteboardWithUniqueName();
        assert!(mac::read(&board).is_empty());
        assert!(mac::write(&board, &paths));
        // The type other apps look for when they take files from the clipboard.
        assert!(board.types().is_some_and(|types| types.iter().any(|t| t.to_string() == "public.file-url")));
        // Names come back as they are on disk (ダ in one piece), and a link as the link.
        assert_eq!(mac::read(&board), paths);
        assert_eq!(mac::text(&board), Some(paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n")));
        // The text is extra: the files are still all there.
        assert_eq!(mac::read(&board).len(), 3);
        // SAFETY: a plain NSPasteboard method without arguments. It frees the test's pasteboard.
        let _: () = unsafe { objc2::msg_send![&*board, releaseGlobally] };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
