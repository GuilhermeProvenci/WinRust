//! Drags from other apps over the bar, like the Windows taskbar: held over a window button they open its previews and then
//! bring the window forward so the files can be dropped into it; held over a preview card they bring that window.
//!
//! With normal rights the bar and the previews are OLE drop targets (IDropTarget): DragEnter/DragOver/DragLeave/Drop come
//! from the drag itself. Windows does not deliver OLE drags from normal-rights apps to an elevated window, so an elevated bar
//! falls back to following the drag: a WinEvent hook reports when another process takes the mouse capture and, only while
//! that capture lasts, a low-level mouse hook reports where the pointer is. Nothing is polled in either mode; the only
//! timers are one-shot "held long enough" timers. Elevated, dropping on the bar arrives as WM_DROPFILES (pin / add to Start).
use super::*;
use std::path::PathBuf;
use windows::{
    Win32::{
        Foundation::{HWND as WHWND, POINTL},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
            Ole::{CF_HDROP, DROPEFFECT, DROPEFFECT_LINK, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop},
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::Shell::{DragQueryFileW, HDROP as WHDROP},
    },
    core::{Ref, Result, implement},
};
use windows_sys::Win32::{
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
    UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook},
};

thread_local! {
    static OLE: Cell<bool> = const { Cell::new(false) };
    static MOUSE: Cell<HHOOK> = const { Cell::new(null_mut()) };
    // where the pointer was at the last move (hook mode): 0 elsewhere, 1 over the bar, 2 over the previews
    static WHERE: Cell<u8> = const { Cell::new(0) };
}

/// Starts taking part in drags from other apps (once, on the bar's thread).
pub unsafe fn init(bar: HWND) {
    let elevated = elevated();
    if !elevated && OleInitialize(None).is_ok() {
        let t: IDropTarget = Target { hwnd: bar as isize, previews: false }.into();
        OLE.set(RegisterDragDrop(WHWND(bar), &t).is_ok());
    }
    if !OLE.get() {
        SetWinEventHook(EVENT_SYSTEM_CAPTURESTART, EVENT_SYSTEM_CAPTUREEND, null_mut(), Some(on_capture), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
    }
    log(&format!("drag over the bar: {} (elevated: {elevated})", if OLE.get() { "OLE drop target" } else { "capture hook" }));
}

/// The previews popup takes part in a drag too (OLE mode; the hook mode finds it by its rectangle).
pub unsafe fn register_previews(popup: HWND) {
    if OLE.get() {
        let t: IDropTarget = Target { hwnd: popup as isize, previews: true }.into();
        let _ = RegisterDragDrop(WHWND(popup), &t);
    }
}

/// Before the popup is destroyed (RevokeDragDrop needs the live window).
pub unsafe fn revoke(popup: HWND) {
    if OLE.get() {
        let _ = RevokeDragDrop(WHWND(popup));
    }
}

fn log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(appdata_file("topbar-drag.log")) {
        let _ = writeln!(f, "{msg}");
    }
}

fn elevated() -> bool {
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0;
        let ok = GetTokenInformation(token, TokenElevation, &mut e as *mut _ as _, size_of::<TOKEN_ELEVATION>() as u32, &mut len) != 0;
        CloseHandle(token);
        ok && e.TokenIsElevated != 0
    }
}

// ---------- OLE drop target (normal rights) ----------

#[implement(IDropTarget)]
struct Target {
    hwnd: isize,
    previews: bool,
}

impl Target {
    /// What a drop here would do: the bar pins files (or adds them to Start); a window button and the previews take nothing,
    /// the files go to the window they bring forward.
    unsafe fn over(&self, pt: &POINTL) -> DROPEFFECT {
        let p = POINT { x: pt.x, y: pt.y };
        if self.previews {
            previews::drag_over(p);
            return DROPEFFECT_NONE;
        }
        if drag_over(self.hwnd as HWND, p) { DROPEFFECT_LINK } else { DROPEFFECT_NONE }
    }
    unsafe fn leave(&self) {
        if self.previews { previews::drag_leave() } else { drag_leave(self.hwnd as HWND) }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, _o: Ref<'_, IDataObject>, _k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        unsafe { *e = self.over(pt) };
        Ok(())
    }
    fn DragOver(&self, _k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        unsafe { *e = self.over(pt) };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        unsafe { self.leave() };
        Ok(())
    }
    fn Drop(&self, o: Ref<'_, IDataObject>, _k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        unsafe {
            let effect = self.over(pt);
            self.leave();
            *e = effect;
            if let (false, true, Some(o)) = (self.previews, effect == DROPEFFECT_LINK, o.as_ref()) {
                let files: Vec<String> = hdrop_paths(o).into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
                if !files.is_empty() {
                    drop_files(self.hwnd as HWND, POINT { x: pt.x, y: pt.y }, files);
                }
            }
        }
        Ok(())
    }
}

fn hdrop_paths(o: &IDataObject) -> Vec<PathBuf> {
    unsafe {
        let fmt = FORMATETC { cfFormat: CF_HDROP.0, ptd: null_mut(), dwAspect: DVASPECT_CONTENT.0 as u32, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
        let Ok(mut med) = o.GetData(&fmt) else { return vec![] };
        let hd = WHDROP(med.u.hGlobal.0);
        let mut out = vec![];
        for i in 0..DragQueryFileW(hd, u32::MAX, None) {
            let mut buf = vec![0u16; DragQueryFileW(hd, i, None) as usize + 1];
            let n = DragQueryFileW(hd, i, Some(&mut buf)) as usize;
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
        }
        ReleaseStgMedium(&mut med);
        out
    }
}

// ---------- capture hook (elevated bar) ----------

const EVENT_SYSTEM_CAPTURESTART: u32 = 0x0008;
const EVENT_SYSTEM_CAPTUREEND: u32 = 0x0009;
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;

unsafe extern "system" fn on_capture(_h: HWINEVENTHOOK, event: u32, _w: HWND, _o: i32, _c: i32, _t: u32, _ms: u32) {
    // only a capture taken while a button is held can be a drag (menus and some controls capture without one)
    let held = GetAsyncKeyState(VK_LBUTTON as i32) < 0 || GetAsyncKeyState(VK_RBUTTON as i32) < 0;
    if event == EVENT_SYSTEM_CAPTURESTART && held && MOUSE.get().is_null() {
        MOUSE.set(SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), GetModuleHandleW(null()), 0));
    } else if event == EVENT_SYSTEM_CAPTUREEND {
        stop();
    }
}

unsafe fn stop() {
    let hook = MOUSE.replace(null_mut());
    if !hook.is_null() {
        UnhookWindowsHookEx(hook);
    }
    leave();
}

unsafe fn leave() {
    match WHERE.replace(0) {
        1 => drag_leave(BAR.load(Relaxed) as HWND),
        2 => previews::drag_leave(),
        _ => {}
    }
}

fn inside(r: RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

unsafe extern "system" fn on_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        match wp as u32 {
            WM_MOUSEMOVE => moved((*(lp as *const MSLLHOOKSTRUCT)).pt),
            // the drop (or a cancel): WM_DROPFILES does the rest; the capture end removes the hook
            WM_LBUTTONUP | WM_RBUTTONUP => leave(),
            _ => {}
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

/// Cheap for every move: two window rectangles; the bar's own work runs only over the bar or the previews.
unsafe fn moved(p: POINT) {
    let bar = BAR.load(Relaxed) as HWND;
    let mut r: RECT = zeroed();
    let now = if previews::rect().is_some_and(|r| inside(r, p)) {
        2
    } else if !bar.is_null() && GetWindowRect(bar, &mut r) != 0 && inside(r, p) && IsWindowVisible(bar) != 0 {
        1
    } else {
        0
    };
    if WHERE.get() != now {
        leave();
        WHERE.set(now);
    }
    match now {
        1 => { drag_over(bar, p); }
        2 => previews::drag_over(p),
        _ => {}
    }
}
