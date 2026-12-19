//! Native Explorer drops. winit's file events discard the POINTL, key state, and
//! allowed effects, and ordinary mouse events don't follow an OLE drag.

use super::{DropOptions, Inbox, OnDrop};
use crate::clip::win::{global, read_hdrop};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::{OnceCell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use windows::Win32::Foundation::{E_POINTER, HGLOBAL, HWND, POINT, POINTL};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize,
    RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_SHIFT, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{CFSTR_PERFORMEDDROPEFFECT, CLSID_DragDropHelper, IDropTargetHelper};
use windows::core::{Ref, Result, implement};
use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;

pub(in crate::app) struct Registration(HWND);

impl Registration {
    pub(in crate::app) fn new(cc: &eframe::CreationContext<'_>, inbox: Rc<RefCell<Inbox>>) -> Result<Option<Self>> {
        let Ok(handle) = cc.window_handle() else { return Ok(None) }; // headless tests
        let RawWindowHandle::Win32(win) = handle.as_raw() else { return Ok(None) };
        let hwnd = HWND(win.hwnd.get() as _);
        // The app, the target and the outbound SHDoDragDrop all run on this STA.
        unsafe { OleInitialize(None)? };
        let target: IDropTarget = Target { hwnd, ctx: cc.egui_ctx.clone(), inbox, helper: OnceCell::new() }.into();
        let result = unsafe { RegisterDragDrop(hwnd, &target) };
        drop(target); // RegisterDragDrop retains its own reference on success.
        if let Err(err) = result {
            unsafe { OleUninitialize() };
            return Err(err);
        }
        Ok(Some(Self(hwnd)))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            let _ = RevokeDragDrop(self.0);
            OleUninitialize();
        }
    }
}

fn format(id: u16) -> FORMATETC {
    FORMATETC { cfFormat: id, dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32, ..Default::default() }
}

fn files(data: &IDataObject) -> Option<Vec<PathBuf>> {
    unsafe {
        let mut medium = data.GetData(&format(CF_HDROP.0)).ok()?;
        let paths = if medium.tymed == TYMED_HGLOBAL.0 as u32 { read_hdrop(medium.u.hGlobal.0) } else { None };
        ReleaseStgMedium(&mut medium);
        paths
    }
}

/// 8823 performs the whole move, including conflicts, cancellation and undo.
/// An unoptimized MOVE response would authorize the source to delete files
/// before our worker has even started. Report an optimized move to the Shell.
fn target_handles_move(data: &IDataObject) {
    unsafe {
        let id = RegisterClipboardFormatW(CFSTR_PERFORMEDDROPEFFECT.as_ptr());
        if id == 0 {
            return;
        }
        let Some(block) = global(&DROPEFFECT_NONE.0.to_ne_bytes()) else { return };
        let mut medium = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: HGLOBAL(block) }, ..Default::default() };
        if data.SetData(&format(id as u16), &medium, true).is_err() {
            ReleaseStgMedium(&mut medium);
        }
    }
}

fn options(keys: MODIFIERKEYS_FLAGS, allowed: DROPEFFECT) -> DropOptions {
    DropOptions {
        copy_key: keys.contains(MK_CONTROL),
        move_key: keys.contains(MK_SHIFT),
        can_copy: allowed.contains(DROPEFFECT_COPY),
        can_move: allowed.contains(DROPEFFECT_MOVE),
    }
}

fn effect(action: OnDrop) -> DROPEFFECT {
    match action {
        OnDrop::Copy => DROPEFFECT_COPY,
        OnDrop::Move => DROPEFFECT_MOVE,
        OnDrop::Nothing | OnDrop::Refused => DROPEFFECT_NONE,
    }
}

fn screen(pt: &POINTL) -> POINT {
    POINT { x: pt.x, y: pt.y }
}

#[implement(IDropTarget, Agile = false)]
struct Target {
    hwnd: HWND,
    ctx: egui::Context,
    inbox: Rc<RefCell<Inbox>>,
    helper: OnceCell<Option<IDropTargetHelper>>,
}

impl Target {
    fn client(&self, pt: &POINTL) -> Option<egui::Pos2> {
        let mut p = screen(pt);
        unsafe { ScreenToClient(self.hwnd, &mut p) }.as_bool().then(|| egui::pos2(p.x as f32, p.y as f32))
    }

    fn image(&self) -> Option<&IDropTargetHelper> {
        self.helper.get_or_init(|| unsafe { CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok() }).as_ref()
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, out: *mut DROPEFFECT) -> Result<()> {
        let out = unsafe { out.as_mut() }.ok_or(E_POINTER)?;
        let data = data.ok()?;
        let paths = files(data).unwrap_or_default();
        let pos = self.client(pt);
        *out = effect(self.inbox.borrow_mut().enter(paths, pos, options(keys, *out)));
        if let Some(helper) = self.image() {
            let _ = unsafe { helper.DragEnter(self.hwnd, data, &screen(pt), *out) };
        }
        self.ctx.request_repaint();
        Ok(())
    }

    fn DragOver(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, out: *mut DROPEFFECT) -> Result<()> {
        let out = unsafe { out.as_mut() }.ok_or(E_POINTER)?;
        let pos = self.client(pt);
        *out = effect(self.inbox.borrow_mut().update(pos, options(keys, *out), false));
        if let Some(helper) = self.image() {
            let _ = unsafe { helper.DragOver(&screen(pt), *out) };
        }
        self.ctx.request_repaint();
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.inbox.borrow_mut().leave();
        if let Some(helper) = self.image() {
            let _ = unsafe { helper.DragLeave() };
        }
        self.ctx.request_repaint();
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, out: *mut DROPEFFECT) -> Result<()> {
        let out = unsafe { out.as_mut() }.ok_or(E_POINTER)?;
        let data = data.ok()?;
        let pos = self.client(pt);
        let action = self.inbox.borrow_mut().update(pos, options(keys, *out), true);
        *out = if action == OnDrop::Copy { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
        if action == OnDrop::Move {
            target_handles_move(data);
        }
        if let Some(helper) = self.image() {
            let _ = unsafe { helper.Drop(data, &screen(pt), effect(action)) };
        }
        self.ctx.request_repaint();
        Ok(())
    }
}

#[test]
fn explorer_cross_drive_copy_and_shift_move() {
    use crate::app::{DropZone, FileDrag, Spring};
    let zone = DropZone { rect: egui::Rect::EVERYTHING, folder: Some(PathBuf::from(r"D:\target")), spring: Spring::No };
    let mut drag = FileDrag::new(vec![PathBuf::from(r"C:\source\test.txt")]);
    let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE;
    assert_eq!(drag.drop_on(Some(&zone), options(MODIFIERKEYS_FLAGS(0), allowed)), OnDrop::Copy);
    assert_eq!(drag.drop_on(Some(&zone), options(MK_SHIFT, allowed)), OnDrop::Move);
    assert_eq!(drag.drop_on(Some(&zone), options(MK_CONTROL, DROPEFFECT_MOVE)), OnDrop::Refused);
}

/// Exercise the COM vtable and a real Shell IDataObject without dragging the
/// user's pointer or executing the queued file operation.
#[test]
fn explorer_shell_data_and_move_handshake() -> Result<()> {
    use crate::app::{DropZone, Spring};
    use windows::Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName};
    use windows::core::HSTRING;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { OleUninitialize() }
        }
    }
    unsafe { OleInitialize(None)? };
    let _apartment = Apartment;
    let path = std::env::temp_dir().join(format!("8823-受け取り-{}.txt", std::process::id()));
    std::fs::write(&path, "source").unwrap();
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)? };
    let data: IDataObject = unsafe { item.BindToHandler(None, &BHID_DataObject)? };
    let sources = files(&data).expect("Explorer file list");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].file_name(), path.file_name());
    let dest = sources[0].with_file_name("destination");
    let inbox = Rc::new(RefCell::new(Inbox {
        scale: 1.0,
        zones: vec![DropZone { rect: egui::Rect::EVERYTHING, folder: Some(dest.clone()), spring: Spring::No }],
        ..Default::default()
    }));
    let target: IDropTarget = Target {
        hwnd: HWND(unsafe { GetDesktopWindow() }),
        ctx: egui::Context::default(),
        inbox: inbox.clone(),
        helper: OnceCell::from(None),
    }
    .into();
    let allowed = DROPEFFECT_MOVE | DROPEFFECT_COPY;
    let mut response = allowed;
    let point = POINTL::default();
    unsafe {
        target.DragEnter(&data, MK_CONTROL, point, &mut response)?;
        assert_eq!(response, DROPEFFECT_COPY);
        response = allowed;
        target.DragOver(MK_SHIFT, point, &mut response)?;
        assert_eq!(response, DROPEFFECT_MOVE);
        response = allowed;
        target.Drop(&data, MK_SHIFT, point, &mut response)?;
        assert_eq!(response, DROPEFFECT_NONE, "Explorer must not delete the source");
    }
    let jobs = &inbox.borrow().pending;
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].mv && jobs[0].dest == dest && jobs[0].sources == sources);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "source");
    std::fs::remove_file(path).unwrap();
    Ok(())
}
