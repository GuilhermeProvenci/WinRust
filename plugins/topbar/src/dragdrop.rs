//! Drags from other apps over the bar, like the Windows taskbar: held over a window button they open its previews and then
//! bring the window forward so the files can be dropped into it; held over a preview card they bring that window.
//!
//! With normal rights the bar and the previews are OLE drop targets (IDropTarget): DragEnter/DragOver/DragLeave/Drop come
//! from the drag itself. Windows does not deliver OLE drags from normal-rights apps to an elevated window (the bar is
//! installed as an elevated logon task), so an elevated bar follows the mouse instead: a low-level mouse hook on a thread of
//! its own tells the bar when a button pressed elsewhere is held over it or over the previews (moving a window by its frame
//! does not count). Nothing is polled in either mode; the only timers are one-shot "held long enough" timers. Elevated,
//! dropping on the bar arrives as WM_DROPFILES (pin / add to Start).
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
};

thread_local! {
    static OLE: Cell<bool> = const { Cell::new(false) };
}

/// Starts taking part in drags from other apps (once, on the bar's thread).
pub unsafe fn init(bar: HWND) {
    let elevated = elevated();
    if !elevated && OleInitialize(None).is_ok() {
        let t: IDropTarget = Target { hwnd: bar as isize, previews: false }.into();
        OLE.set(RegisterDragDrop(WHWND(bar), &t).is_ok());
    }
    if !OLE.get() {
        start_hook_thread(bar);
    }
    log(&format!("drag over the bar: {} (elevated: {elevated})", if OLE.get() { "OLE drop target" } else { "mouse hook thread" }));
}

/// The previews popup takes part in a drag too.
pub unsafe fn register_previews(popup: HWND) {
    set_popup(popup);
    if OLE.get() {
        let t: IDropTarget = Target { hwnd: popup as isize, previews: true }.into();
        let _ = RegisterDragDrop(WHWND(popup), &t);
    }
}

/// Before the popup is destroyed (RevokeDragDrop needs the live window).
pub unsafe fn revoke(popup: HWND) {
    set_popup(null_mut());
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

// ---------- mouse hook thread (elevated bar) ----------

/// Posted to the bar by the hook thread: wp 1 = over the bar, 2 = over the previews, 0 = left them / released; lp = point.
pub const DRAG_MSG: u32 = WM_APP + 20;

static BAR_HWND: AtomicIsize = AtomicIsize::new(0);
static POPUP: AtomicIsize = AtomicIsize::new(0);
// hook thread only: a button is held / it was pressed outside the bar and the previews / last place reported
static DOWN: AtomicBool = AtomicBool::new(false);
static FROM_OUTSIDE: AtomicBool = AtomicBool::new(false);
static PLACE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// A low-level mouse hook on a thread of its own (it must answer every mouse event at once, the bar's thread may be
/// painting). Per event it compares a point with two rectangles, and only while a button pressed outside the bar is held;
/// the bar hears about it only when such a press moves over the bar or the previews.
unsafe fn start_hook_thread(bar: HWND) {
    BAR_HWND.store(bar as isize, Relaxed);
    thread::spawn(|| unsafe {
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), GetModuleHandleW(null()), 0);
        log(&format!("mouse hook: {}", if hook.is_null() { "failed" } else { "on" }));
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {}
    });
}

/// The previews popup, so the hook thread can find it (0 = none).
pub fn set_popup(popup: HWND) {
    POPUP.store(popup as isize, Relaxed);
}

fn inside(r: RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

unsafe fn place_of(p: POINT) -> u8 {
    let mut r: RECT = zeroed();
    let popup = POPUP.load(Relaxed) as HWND;
    if !popup.is_null() && GetWindowRect(popup, &mut r) != 0 && inside(r, p) {
        return 2;
    }
    let bar = BAR_HWND.load(Relaxed) as HWND;
    if !bar.is_null() && IsWindowVisible(bar) != 0 && GetWindowRect(bar, &mut r) != 0 && inside(r, p) { 1 } else { 0 }
}

/// Moving or sizing a window by its frame is not a drag of files.
unsafe fn moving_a_window() -> bool {
    let mut gi: GUITHREADINFO = zeroed();
    gi.cbSize = size_of::<GUITHREADINFO>() as u32;
    GetGUIThreadInfo(0, &mut gi) != 0 && gi.flags & (GUI_INMOVESIZE | GUI_INMENUMODE) != 0
}

unsafe fn report(place: u8, p: POINT) {
    let bar = BAR_HWND.load(Relaxed) as HWND;
    PostMessageW(bar, DRAG_MSG, place as usize, ((p.y as u16 as isize) << 16) | p.x as u16 as isize);
}

unsafe extern "system" fn on_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let p = (*(lp as *const MSLLHOOKSTRUCT)).pt;
        match wp as u32 {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                DOWN.store(true, Relaxed);
                FROM_OUTSIDE.store(place_of(p) == 0, Relaxed);
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                DOWN.store(false, Relaxed);
                if PLACE.swap(0, Relaxed) != 0 { report(0, p); }
            }
            WM_MOUSEMOVE if DOWN.load(Relaxed) && FROM_OUTSIDE.load(Relaxed) => {
                let now = place_of(p);
                let was = PLACE.load(Relaxed);
                if now != 0 && (was != 0 || !moving_a_window()) {
                    PLACE.store(now, Relaxed);
                    report(now, p);
                } else if was != 0 {
                    PLACE.store(0, Relaxed);
                    report(0, p);
                }
            }
            _ => {}
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

/// DRAG_MSG on the bar's thread.
pub unsafe fn on_drag_msg(bar: HWND, wp: WPARAM, lp: LPARAM) {
    let p = POINT { x: (lp & 0xffff) as i16 as i32, y: ((lp >> 16) & 0xffff) as i16 as i32 };
    match wp {
        1 => {
            previews::drag_leave();
            drag_over(bar, p);
        }
        2 => {
            drag_leave(bar);
            previews::drag_over(p);
        }
        _ => {
            drag_leave(bar);
            previews::drag_leave();
        }
    }
}
