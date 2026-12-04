//! Dragging files out of 8823 into other apps (Explorer, Finder, editors, browsers, mail…).
//!
//! egui only knows about drags inside its own window, so a drag that should leave the window
//! is handed to the OS:
//! - Windows: a shell data object for the files (the same kind Explorer hands out, so every
//!   app that accepts files from Explorer accepts these) and `SHDoDragDrop`, which also draws
//!   the usual drag image and lets the drop target pick copy / move / link with Ctrl and Shift
//!   exactly as with Explorer. Its modal loop starts after the handoff frame has been painted.
//! - macOS: an `NSDraggingSession` with one file URL per item and the Finder icon as the image.
//!
//! The native drag can consume the mouse-up. Each platform returns the release to the app.

use std::path::PathBuf;

#[cfg(any(windows, test))]
pub fn finish_pointer(ctx: &egui::Context, raw: &mut egui::RawInput) {
    use egui::{Event, PointerButton::Primary};

    // winit can report CursorLeft before the mouse-up. egui-winit then has no
    // position for the release and discards it. End the old press before new input.
    let last_press = ctx.input(|i| {
        let pos = i.pointer.interact_pos().or(i.pointer.press_origin())?;
        i.pointer.primary_down().then_some((pos, i.modifiers))
    });
    let Some((pos, modifiers)) = last_press else { return };
    let next_button = raw.events.iter().find_map(|e| match e {
        Event::PointerButton { button: Primary, pressed, .. } => Some(*pressed),
        _ => None,
    });
    if next_button != Some(false) {
        let up = Event::PointerButton { pos, button: Primary, pressed: false, modifiers };
        raw.events.splice(..0, [up, Event::PointerGone]);
    }
}

/// Request an OS drag from this window. Windows runs it on the UI thread's message queue.
pub fn start(frame: &eframe::Frame, paths: &[PathBuf], ctx: &egui::Context) -> bool {
    #[cfg(not(windows))]
    let _ = ctx;
    if paths.is_empty() {
        return false;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(handle) = frame.window_handle() else { return false };
        match handle.as_raw() {
            #[cfg(windows)]
            RawWindowHandle::Win32(h) => win::post(h.hwnd.get() as _, paths, ctx),
            #[cfg(target_os = "macos")]
            RawWindowHandle::AppKit(h) => mac::start(h.ns_view.as_ptr(), paths),
            _ => false,
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = frame;
        false
    }
}

#[cfg(windows)]
pub(crate) mod win {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::OnceLock;

    use crate::clip::win::hdrop;
    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, S_OK};
    use windows_sys::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows_sys::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, GetKeyState, ReleaseCapture, VK_ESCAPE, VK_LBUTTON};
    use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFindLastID, ILFree, SHCreateDataObject, SHDoDragDrop};
    use windows_sys::Win32::UI::WindowsAndMessaging::{MSG, PostMessageW, RegisterWindowMessageW};
    use windows_sys::core::{GUID, w};
    use winit::platform::windows::EventLoopBuilderExtWindows;

    struct Request {
        hwnd: HWND,
        paths: Vec<PathBuf>,
        ctx: egui::Context,
    }

    thread_local! {
        static PENDING: RefCell<Option<Request>> = const { RefCell::new(None) };
        static FINISHED: Cell<Option<bool>> = const { Cell::new(None) };
    }

    fn drag_message() -> u32 {
        static ID: OnceLock<u32> = OnceLock::new();
        *ID.get_or_init(|| unsafe { RegisterWindowMessageW(w!("8823.StartFileDrag")) })
    }

    pub(super) fn post(hwnd: HWND, paths: &[PathBuf], ctx: &egui::Context) -> bool {
        let message = drag_message();
        PENDING.with_borrow_mut(|slot| {
            if slot.is_some() || message == 0 || unsafe { PostMessageW(hwnd, message, 0, 0) } == 0 {
                return false;
            }
            // The UI thread cannot dispatch this message until this frame returns.
            *slot = Some(Request { hwnd, paths: paths.to_vec(), ctx: ctx.clone() });
            true
        })
    }

    pub fn install(builder: &mut eframe::EventLoopBuilder<eframe::UserEvent>) {
        let message = drag_message();
        builder.with_msg_hook(move |raw| {
            // winit passes a MSG valid for the duration of this callback.
            let msg = unsafe { &*raw.cast::<MSG>() };
            if message == 0 || msg.message != message {
                return false;
            }
            let request = PENDING.with_borrow_mut(|slot| slot.take_if(|r| r.hwnd == msg.hwnd));
            let Some(request) = request else { return false };
            let held = unsafe { GetKeyState(VK_LBUTTON.into()) < 0 && GetKeyState(VK_ESCAPE.into()) >= 0 };
            let ok = !held || start(request.hwnd, &request.paths);
            FINISHED.set(Some(ok));
            request.ctx.request_repaint();
            true
        });
    }

    pub fn take_result() -> Option<bool> {
        FINISHED.take()
    }

    const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);

    /// STGMEDIUM with the union reduced to the one member used here (all members are pointers).
    #[repr(C)]
    struct StgMedium {
        tymed: u32,
        hglobal: HGLOBAL,
        unk_for_release: *mut c_void,
    }

    /// The start of the IDataObject vtable, up to the last method called here.
    #[repr(C)]
    struct DataObjectVtbl {
        _query_interface: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        _get_data: usize,
        _get_data_here: usize,
        query_get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC) -> i32,
        _get_canonical_format_etc: usize,
        set_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *const StgMedium, i32) -> i32,
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// Absolute shell item ids, freed on drop.
    struct Pidls(Vec<*mut ITEMIDLIST>);
    impl Drop for Pidls {
        fn drop(&mut self) {
            for &p in &self.0 {
                unsafe { ILFree(p) };
            }
        }
    }

    fn start(hwnd: HWND, paths: &[PathBuf]) -> bool {
        unsafe {
            // winit initialized OLE on this thread when it registered the window as a drop target.
            let items = Pidls(paths.iter().map(|p| ILCreateFromPathW(wide(p).as_ptr())).collect());
            if items.0.is_empty() || items.0.iter().any(|p| p.is_null()) {
                return false;
            }
            // Usually all items share a folder: describe them relative to it, as Explorer does.
            // Search results can span folders; then use absolute ids under the desktop.
            let parent = paths[0].parent().filter(|par| paths.iter().all(|p| p.parent() == Some(*par)));
            let folder = Pidls(parent.map(|p| ILCreateFromPathW(wide(p).as_ptr())).into_iter().filter(|p| !p.is_null()).collect());
            let (folder_id, children): (*const ITEMIDLIST, Vec<*const ITEMIDLIST>) = match folder.0.first() {
                Some(&f) => (f, items.0.iter().map(|&p| ILFindLastID(p) as *const _).collect()),
                None => (null(), items.0.iter().map(|&p| p as *const _).collect()),
            };

            let mut obj: *mut c_void = null_mut();
            let hr = SHCreateDataObject(folder_id, children.len() as u32, children.as_ptr(), null_mut(), &IID_IDATAOBJECT, &mut obj);
            if hr != S_OK || obj.is_null() {
                return false;
            }
            let vt = &**(obj as *const *const DataObjectVtbl);
            // Apps that only read the classic file list (CF_HDROP) must get it too. The shell
            // object normally provides it; add it ourselves if this one does not.
            let fmt = FORMATETC { cfFormat: CF_HDROP, ptd: null_mut(), dwAspect: DVASPECT_CONTENT, lindex: -1, tymed: TYMED_HGLOBAL as u32 };
            if (vt.query_get_data)(obj, &fmt) != S_OK
                && let Some(h) = hdrop(paths)
            {
                let med = StgMedium { tymed: TYMED_HGLOBAL as u32, hglobal: h, unk_for_release: null_mut() };
                if (vt.set_data)(obj, &fmt, &med, 1) != S_OK {
                    GlobalFree(h);
                }
            }

            let mut effect = 0;
            // winit captured the initial press for the in-window drag. OLE now
            // owns mouse tracking, including the release over the destination.
            if GetCapture() == hwnd {
                ReleaseCapture();
            }
            let result = SHDoDragDrop(hwnd, obj, null_mut(), DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect);
            (vt.release)(obj);
            result >= 0 // Both a drop and an ordinary cancellation complete the gesture.
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::c_void;
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource, NSEvent,
        NSEventModifierFlags, NSEventType, NSView, NSWorkspace,
    };
    use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "App8823DragSource"]
        #[ivars = isize]
        struct DragSource;

        unsafe impl NSObjectProtocol for DragSource {}

        unsafe impl NSDraggingSource for DragSource {
            #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
            fn operation_mask(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
                // Same choices as a drag from Finder; the target picks (⌥ copies, ⌘ moves).
                NSDragOperation::Copy | NSDragOperation::Move | NSDragOperation::Link | NSDragOperation::Generic
            }

            #[unsafe(method(draggingSession:endedAtPoint:operation:))]
            fn ended(&self, _session: &NSDraggingSession, _point: NSPoint, _op: NSDragOperation) {
                // The session swallowed the mouse-up; post one so egui sees the button released.
                let mtm = self.mtm();
                let app = NSApplication::sharedApplication(mtm);
                let Some(window) = app.windowWithWindowNumber(*self.ivars()) else { return };
                let at = window.mouseLocationOutsideOfEventStream();
                let ts = app.currentEvent().map(|e| e.timestamp()).unwrap_or(0.0);
                let up = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                    NSEventType::LeftMouseUp,
                    at,
                    NSEventModifierFlags::empty(),
                    ts,
                    window.windowNumber(),
                    None,
                    0,
                    1,
                    0.0,
                );
                if let Some(up) = up {
                    app.postEvent_atStart(&up, false);
                }
            }
        }
    );

    impl DragSource {
        fn new(window_number: isize, mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(window_number);
            unsafe { msg_send![super(this), init] }
        }
    }

    pub fn start(ns_view: *mut c_void, paths: &[PathBuf]) -> bool {
        let Some(mtm) = MainThreadMarker::new() else { return false };
        // SAFETY: winit's NSView for our window, alive for the frame.
        let view = unsafe { &*(ns_view as *const NSView) };
        let Some(window) = view.window() else { return false };
        let app = NSApplication::sharedApplication(mtm);
        let at_window = window.mouseLocationOutsideOfEventStream();
        let at = view.convertPoint_fromView(at_window, None);

        let ws = NSWorkspace::sharedWorkspace();
        let size = 48.0;
        let mut items = Vec::with_capacity(paths.len());
        for (i, p) in paths.iter().enumerate() {
            let s = NSString::from_str(&p.to_string_lossy());
            let url = NSURL::fileURLWithPath_isDirectory(&s, p.is_dir());
            let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), &ProtocolObject::from_retained(url));
            let icon = ws.iconForFile(&s);
            let off = (i.min(8) as f64) * 3.0;
            let frame = NSRect::new(NSPoint::new(at.x - size / 2.0 + off, at.y - size / 2.0 - off), NSSize::new(size, size));
            unsafe { item.setDraggingFrame_contents(frame, Some(&*icon)) };
            items.push(item);
        }
        let items = NSArray::from_retained_slice(&items);

        let ts = app.currentEvent().map(|e| e.timestamp()).unwrap_or(0.0);
        let Some(event) = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            NSEventType::LeftMouseDragged,
            at_window,
            NSEventModifierFlags::empty(),
            ts,
            window.windowNumber(),
            None,
            0,
            1,
            1.0,
        ) else {
            return false;
        };
        let source = DragSource::new(window.windowNumber(), mtm);
        view.beginDraggingSessionWithItems_event_source(&items, &event, ProtocolObject::from_ref(&*source));
        true
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finishing_a_native_drag_releases_the_button_outside_the_window() {
        let ctx = egui::Context::default();
        let from = egui::pos2(50.0, 50.0);
        let press = egui::Event::PointerButton {
            pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE,
        };
        let frame = |raw| ctx.run_ui(raw, |_| {}).drop_without_applying_deltas();
        frame(egui::RawInput {
            events: vec![press, egui::Event::PointerMoved(egui::pos2(1200.0, 50.0)), egui::Event::PointerGone],
            ..Default::default()
        });
        assert!(ctx.input(|i| i.pointer.primary_down() && i.pointer.latest_pos().is_none()));
        let mut raw = egui::RawInput::default();
        super::finish_pointer(&ctx, &mut raw);
        frame(raw);
        assert!(ctx.input(|i| !i.pointer.primary_down() && i.pointer.latest_pos().is_none()));
    }
}
