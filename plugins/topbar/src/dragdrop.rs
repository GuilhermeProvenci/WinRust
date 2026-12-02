//! Drags from other apps over the bar, like the Windows taskbar: held over a window button they open its previews and then
//! bring the window forward so the files can be dropped into it; held over a preview card they bring that window.
//!
//! The bar normally runs elevated, and Windows does not deliver OLE drags (IDropTarget) from normal-rights apps to an elevated
//! window, so the drag is followed instead: a WinEvent hook reports when another process takes the mouse capture (DoDragDrop
//! does), and only for as long as that capture lasts a low-level mouse hook reports where the pointer is. Nothing runs between
//! drags. Dropping files on the bar itself still arrives as WM_DROPFILES (pin / add to Start).
use super::*;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};

const EVENT_SYSTEM_CAPTURESTART: u32 = 0x0008;
const EVENT_SYSTEM_CAPTUREEND: u32 = 0x0009;
const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;

thread_local! {
    static MOUSE: Cell<HHOOK> = const { Cell::new(null_mut()) };
    // where the pointer was at the last move: 0 elsewhere, 1 over the bar, 2 over the previews
    static WHERE: Cell<u8> = const { Cell::new(0) };
}

/// Starts watching for drags from other apps (once, on the bar's thread: both hooks call back through its message loop).
pub unsafe fn init() {
    SetWinEventHook(EVENT_SYSTEM_CAPTURESTART, EVENT_SYSTEM_CAPTUREEND, null_mut(), Some(on_capture), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
}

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
        1 => drag_over(bar, p),
        2 => previews::drag_over(p),
        _ => {}
    }
}
