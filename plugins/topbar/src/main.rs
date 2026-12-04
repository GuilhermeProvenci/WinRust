// topbar: replaces the Windows taskbar with a panel at the bottom of the screen (the name stayed from when it sat on top),
// drawn in the Windows 11 taskbar palette: Start, pinned apps and open windows in the center; tray apps, language, wifi,
// volume, battery and date/time on the right. `--restore` brings the normal taskbar back (used by uninstall).
#![windows_subsystem = "windows"]
#![allow(unsafe_op_in_unsafe_fn)]
use std::{
    cell::{Cell, RefCell},
    mem::{size_of, zeroed},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    ptr::{null, null_mut},
    thread,
    sync::Mutex,
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed},
};
#[macro_use]
extern crate winrust_common;
use winrust_common as i18n;
use winrust_common::style::{Style, card, on_accent, pal, rgb, style, ui_face};
mod clip;
mod dragdrop;
mod kbhook;
mod monitors;
mod fly;
mod quick;
mod secondary;
mod previews;
mod render;
use windows::{
    Win32::{
        Media::Audio::{Endpoints::IAudioEndpointVolume, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender},
        System::Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile, STGM},
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{Interface, PCWSTR},
};
use windows_sys::Win32::{
    Foundation::*,
    Globalization::{GetDateFormatW, GetLocaleInfoW, GetTimeFormatW},
    Graphics::{
        Dwm::*,
        Gdi::*,
        GdiPlus::{
            FillModeAlternate, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC, GdipCreatePath, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics, GdipDeletePath, GdipFillPath, GdipSetPixelOffsetMode,
            GdipSetSmoothingMode, GdiplusStartup, GdiplusStartupInput, GpBrush, GpGraphics, GpPath, GpSolidFill, PixelOffsetModeHalf, SmoothingModeAntiAlias,
            GdipCreatePen1, GdipDeletePen, GdipDrawArc, GdipDrawLine, GdipFillEllipse, GdipSetPenEndCap, GdipSetPenStartCap, GpPen, LineCapRound, UnitPixel,
        },
    },
    NetworkManagement::WiFi::*,
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW},
        Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
        SystemInformation::{GetLocalTime, GetTickCount64},
        Threading::{AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, TerminateProcess},
    },
    UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};

/// A corner radius in logical px, 0 in the square styles.
fn rr(v: i32) -> i32 {
    if style().square() { 0 } else { sc(v) }
}
/// The bar sits at the top of the screen (tiling) instead of the bottom.
fn at_top() -> bool {
    style() == Style::Tiling && !vert()
}
/// The bar stands on the left or right edge of the screen (its "width" is bar_h(), it spans the screen height).
fn vert() -> bool {
    i18n::style::side() != i18n::style::Side::Bottom
}
/// The floating dock (a pill in the middle of the bottom edge); a side bar is never a dock.
fn dock() -> bool {
    style() == Style::Dock && !vert()
}
/// Screen x of a side bar's current left edge, slid away by the show/hide animation.
unsafe fn bar_x() -> i32 {
    if i18n::style::side() == i18n::style::Side::Left { monitors::bounds().left - bar_off() } else { monitors::bounds().right - bar_h() + bar_off() }
}
/// Top-left of the bar window now.
unsafe fn bar_pos() -> (i32, i32) {
    if vert() { (bar_x(), monitors::bounds().top) } else { (bar_x_w().0, bar_y()) }
}
/// Screen x of a popup of width `w` next to a side bar.
unsafe fn side_x(w: i32) -> i32 {
    if i18n::style::side() == i18n::style::Side::Left { monitors::bounds().left + bar_h() + sc(8) } else { monitors::bounds().right - bar_h() - sc(8) - w }
}
/// Length of the bar's long axis: the screen height for a side bar, the width otherwise.
unsafe fn axis_len() -> i32 {
    if vert() { monitors::bounds().height() } else { monitors::bounds().width() }
}
/// Gap under the floating dock.
fn dock_gap() -> i32 {
    if dock() { sc(8) } else { 0 }
}
/// Screen x and width of the bar: the whole screen, or the dock in the middle.
unsafe fn bar_x_w() -> (i32, i32) {
    let cx = monitors::bounds().width();
    if dock() {
        let w = (cx * 3 / 5).max(sc(720)).min(cx);
        (monitors::bounds().left + (cx - w) / 2, w)
    } else {
        (monitors::bounds().left, cx)
    }
}
/// Screen y of the bar's current top edge, slid away by the show/hide animation.
unsafe fn bar_y() -> i32 {
    if at_top() { monitors::bounds().top - bar_off() } else { bar_top() + bar_off() }
}
/// Screen y of a popup of height `h` next to the bar: above it, or below it when the bar is at the top.
unsafe fn pop_y(h: i32) -> i32 {
    if vert() { monitors::bounds().bottom - sc(8) - h } else if at_top() { monitors::bounds().top + bar_h() + sc(8) } else { bar_top() - sc(8) - h }
}
const GOOD: u32 = winrust_common::style::GOOD;
const BAD: u32 = winrust_common::style::BAD;
const WARN: u32 = winrust_common::style::WARN;
const CALLBACK: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3; // not exported under the enabled features
const NO_WINDOW: u32 = 0x0800_0000;
const BAR_H: i32 = 40;
// hit-test results. Buttons (Start, pins, windows) are >= 0 in left-to-right order; tray apps are TAPP + index.
const NONE: i32 = -1;
const SEARCH: i32 = -10;
const CLOCK: i32 = -4;
const LANG: i32 = -6;
const WIFI_I: i32 = -7;
const VOL_I: i32 = -8;
const BAT_I: i32 = -9;
const TAPP: i32 = -1000;
const GEAR: i32 = -12; // the gear at the left end: the Style menu
const GEAR_X: (i32, i32) = (6, 36); // its left edge and width, before scaling (sc() is applied where used)
const SYS_GRP: i32 = -11; // hover key of the one pill around wifi + volume + battery (they open the same panel)
const WIN_START: u32 = WM_APP + 10; // posted by the keyboard hook: Win key pressed alone
const ALT_TAB: u32 = WM_APP + 11; // posted by the keyboard hook: Alt+Tab (wp 1 = Shift held: backwards)
const ALT_UP: u32 = WM_APP + 12; // posted by the keyboard hook: Alt released while switching (wp 1 = Esc: cancel)
static SWITCHING: AtomicBool = AtomicBool::new(false); // Alt+Tab switcher open (the hook thread reads it)
static FULLSCREEN: AtomicBool = AtomicBool::new(false);
static DESK_HIDE: AtomicBool = AtomicBool::new(false); // the desktop in front and the pointer away from the bar for 2 s
static WIN_ALONE: AtomicBool = AtomicBool::new(false);
static BAR: AtomicIsize = AtomicIsize::new(0); // the bar window, for the hook thread
const WIN_NUM: u32 = WM_APP + 15; // posted by the keyboard hook: Win+1..9 (wp 0..8) = the n-th button of the bar
const WIN_X: u32 = WM_APP + 17; // posted by the keyboard hook: Win+X = our power-user menu (start_menu)
const NEXT_LANG: u32 = WM_APP + 16; // posted by the keyboard hook: Win+Space with no explorer (wp 1 = Shift held: previous layout)
const VOLKEY: u32 = WM_APP + 14; // posted by the keyboard hook: a volume key (wp 0 up, 1 down, 2 mute)
const SNIP: u32 = WM_APP + 13; // posted by the keyboard hook: PrtSc / Win+Shift+S with no explorer to handle them
static EXPLORER_UP: AtomicBool = AtomicBool::new(true); // explorer's taskbar exists (it handles PrtSc itself then); refreshed by the bar

struct Pin {
    lnk: Vec<u16>,
    target: String, // lower-case exe path, "" if unknown
    squirrel: Option<(String, String)>, // updater directory and requested executable
    icon: HICON,
}
struct Btn {
    pin: Option<usize>,
    wins: Vec<HWND>,
    icon: HICON, // the window's icon for unpinned buttons, looked up on refresh, not every animation frame
}

/// One notification-area icon, as an app registered it through Shell_NotifyIcon (we own the "Shell_TrayWnd" they talk to).
struct TIcon {
    hwnd: HWND, // the app's callback window
    uid: u32,
    guid: [u8; 16], // zero unless the app identifies the icon by GUID
    icon: HICON,    // our own copy
    cb: u32,        // uCallbackMessage
    ver: u32,       // NIM_SETVERSION value; >= 4 means the NOTIFYICON_VERSION_4 message format
    hidden: bool,
    tip: String,
    key: String, // owner exe file name, lower-case: what the "keep on the bar" choice is stored under
}
const WM_COPYDATA: u32 = 0x4A;
#[repr(C)]
struct Cds {
    dw: usize,
    cb: u32,
    p: *const u8,
}
static USAGE: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None); // launches per shortcut name, lower-case
#[cfg(test)]
static NATIVE_TEST: Mutex<()> = Mutex::new(());

fn appdata_file(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(name)
}
fn uses(name: &str) -> u32 {
    USAGE
        .lock()
        .unwrap()
        .get_or_insert_with(|| std::fs::read_to_string(appdata_file("topbar-usage.txt")).unwrap_or_default().lines().filter_map(|l| l.rsplit_once('\t')).filter_map(|(k, n)| Some((k.to_string(), n.parse().ok()?))).collect())
        .get(name)
        .copied()
        .unwrap_or(0)
}
/// Counts one launch of the shortcut at `path` (by file name, so the same app pinned and in Start counts together).
fn bump(path: &str) {
    bump_name(&std::path::Path::new(path).file_stem().unwrap_or_default().to_string_lossy());
}
/// Counts one launch of the app called `name` (Start search ranks by it).
fn bump_name(name: &str) {
    let name = name.to_lowercase();
    uses(&name); // loads the file first
    let mut g = USAGE.lock().unwrap();
    let m = g.as_mut().unwrap();
    *m.entry(name).or_insert(0) += 1;
    let _ = std::fs::write(appdata_file("topbar-usage.txt"), m.iter().map(|(k, n)| format!("{k}\t{n}\n")).collect::<String>());
}
fn lnk_uses(lnk: &std::path::Path) -> u32 {
    uses(&lnk.file_stem().unwrap_or_default().to_string_lossy().to_lowercase())
}

thread_local! {
    static HOST: Cell<HWND> = const { Cell::new(null_mut()) };
    static WIDGET_ANCHOR: Cell<HWND> = const { Cell::new(null_mut()) };
    static BUTTON_BOUNDS: Cell<HWND> = const { Cell::new(null_mut()) };
    static TIPWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static SWWND: Cell<HWND> = const { Cell::new(null_mut()) }; // the Alt+Tab switcher
    static SW_THUMB: Cell<isize> = const { Cell::new(0) };
    static SW_START_POINTER: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static SW_ICONS: RefCell<Vec<(HICON, bool)>> = const { RefCell::new(Vec::new()) };
    static ATTENTION: RefCell<std::collections::HashSet<isize>> = RefCell::new(std::collections::HashSet::new());
    static SW: RefCell<(Vec<HWND>, usize)> = const { RefCell::new((Vec::new(), 0)) }; // its windows (z-order) and selection
    static TIP: RefCell<String> = const { RefCell::new(String::new()) };
    static PINS: RefCell<Vec<Pin>> = const { RefCell::new(Vec::new()) };
    static BTNS: RefCell<Vec<Btn>> = const { RefCell::new(Vec::new()) }; // [0] is always Start (pin None, no wins)
    static BUTTON_ORDER: RefCell<Vec<DragButton>> = const { RefCell::new(Vec::new()) };
    static TAPPS: RefCell<Vec<TIcon>> = const { RefCell::new(Vec::new()) };
    static SHOWN: RefCell<Option<Vec<String>>> = const { RefCell::new(None) }; // tray icons kept on the bar (by exe); None = none: every tray icon lives in the chevron flyout
    static TRAYFLY: Cell<HWND> = const { Cell::new(null_mut()) };
    static TF_ANIM: Cell<(u64, i32, i32)> = const { Cell::new((0, 0, 0)) }; // tray flyout: when it opened, its final x, y
    static FHOT: Cell<i32> = const { Cell::new(-1) };
    static TRAY_MENU_OWNER: Cell<HWND> = const { Cell::new(null_mut()) };
    static TRAY_MOUSE_DOWN: Cell<bool> = const { Cell::new(false) };
    static HOT: Cell<i32> = const { Cell::new(NONE) };
    static ORDER: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) }; // unpinned windows in the order their buttons were added
    static HV: RefCell<HashMap<i32, (f32, u64)>> = RefCell::new(HashMap::new()); // hover fade per element: (0..1, last update ms)
    static BUSY: Cell<bool> = const { Cell::new(false) }; // a fade is still running: the painter asks for another frame
    static BAR_P: Cell<f32> = const { Cell::new(0.0) }; // bar slide: 0 = off screen, 1 = in place
    static BAR_T: Cell<u64> = const { Cell::new(0) };
    static DESK_T: Cell<u64> = const { Cell::new(0) }; // last moment the bar had a reason to stay on the desktop
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
    static OLD_STATE: Cell<usize> = const { Cell::new(ABS_ALWAYSONTOP as usize) };
    static BAT: Cell<(i32, bool)> = const { Cell::new((-1, false)) }; // (percent or -1 = no battery, on AC)
    static VOL: Cell<(i32, bool)> = const { Cell::new((-1, false)) }; // (percent or -1 = unknown, muted)
    static WIFI: Cell<i32> = const { Cell::new(-1) }; // signal quality 0..100, -1 = not on wifi
    static INET: Cell<bool> = const { Cell::new(true) }; // Windows sees a way to the internet (any adapter)
    static TICK: Cell<u32> = const { Cell::new(0) };
    static EP: RefCell<Option<IAudioEndpointVolume>> = const { RefCell::new(None) };
    static TB_MSG: Cell<u32> = const { Cell::new(0) }; // "TaskbarCreated"
    static SH_MSG: Cell<u32> = const { Cell::new(0) }; // "SHELLHOOK": window events for the shell (we are the shell hook window without explorer)
    static EXP_TRAY: Cell<HWND> = const { Cell::new(null_mut()) }; // explorer's taskbar we registered with
    static APP_FG: Cell<HWND> = const { Cell::new(null_mut()) }; // last foreground window that is not ours: the language button acts on it
    static LANG_TRY: Cell<(u32, usize, usize)> = const { Cell::new((0, 0, 0)) }; // (thread, layout before, layout asked for) of the last switch, checked by timer 7
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn sc(v: i32) -> i32 {
    (v as f32 * SCALE.get()) as i32
}
fn bar_h() -> i32 {
    let d = [-6, 0, 8][i18n::style::bar_size() as usize % 3]; // small / normal / large
    if vert() { sc(60 + d) } else { sc(BAR_H + d) }
}
/// Screen y of the bar's top edge when it is in place (bottom of the primary monitor, or its top in the tiling style).
unsafe fn bar_top() -> i32 {
    if at_top() { monitors::bounds().top } else { monitors::bounds().bottom - bar_h() - dock_gap() }
}

// ---------- taskbar / appbar ----------

/// First top-level window of the class that is not our own tray host (explorer's real taskbar).
unsafe fn find_other(class: &str) -> HWND {
    let (c, mut h) = (wide(class), null_mut());
    loop {
        h = FindWindowExW(null_mut(), h, c.as_ptr(), null());
        if h.is_null() || (h != HOST.get() && exe_of(h) != std::env::current_exe().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default()) {
            return h;
        }
    }
}

unsafe fn tray() -> [HWND; 2] {
    [find_other("Shell_TrayWnd"), find_other("Shell_SecondaryTrayWnd")]
}

/// Tells every app to re-register its tray icon with whichever Shell_TrayWnd is found first.
unsafe fn announce() {
    if monitors::secondary() { return; }
    PostMessageW(HWND_BROADCAST, RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), 0, 0);
}

fn hide_onedrive() -> bool {
    // topbar.cfg sits next to the exe (the launcher writes it); no file or no line = OneDrive hidden
    std::env::current_exe().ok().and_then(|e| std::fs::read_to_string(e.with_file_name("topbar.cfg")).ok()).is_none_or(|c| !c.contains("hide_onedrive=0"))
}

/// WM_COPYDATA (dwData 1) from Shell_NotifyIcon: u32 magic, u32 NIM_*, then the platform-neutral NOTIFYICONDATA
/// (32-bit handles): hWnd@12 uID@16 uFlags@20 callback@24 hIcon@28 dwState@288 mask@292 version@808 guid@944.
unsafe fn tray_msg(d: &[u8]) {
    let u = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
    let (op, flags, uid) = (u(4), u(20), u(16));
    let h = u(12) as i32 as isize as HWND;
    let guid: [u8; 16] = if flags & 0x20 != 0 { d[944..960].try_into().unwrap() } else { [0; 16] };
    TAPPS.with_borrow_mut(|t| {
        let pos = t.iter().position(|x| x.hwnd == h && x.uid == uid && x.guid == guid);
        match (op, pos) {
            (2, Some(i)) => {
                DestroyIcon(t.remove(i).icon);
            }
            (4, Some(i)) => t[i].ver = u(808),
            (0 | 1, _) => {
                let i = match pos {
                    Some(i) => i,
                    None if op == 1 => return, // modify of an icon we never saw
                    None => {
                        let exe = exe_of(h);
                        let n = exe.rsplit('\\').next().unwrap_or("");
                        if n == "explorer.exe" || n == "topbar.exe" || (n == "onedrive.exe" && hide_onedrive()) {
                            return; // the system's own icons are drawn by the bar itself
                        }
                        t.push(TIcon { hwnd: h, uid, guid, icon: null_mut(), cb: 0, ver: 0, hidden: false, tip: String::new(), key: n.to_string() });
                        t.len() - 1
                    }
                };
                let x = &mut t[i];
                if flags & 1 != 0 {
                    x.cb = u(24);
                }
                if flags & 2 != 0 {
                    let ic = CopyIcon(u(28) as i32 as isize as HICON);
                    if !ic.is_null() {
                        if !x.icon.is_null() {
                            DestroyIcon(x.icon);
                        }
                        x.icon = ic;
                    }
                }
                if flags & 4 != 0 {
                    let w: Vec<u16> = d[32..288].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
                    x.tip = String::from_utf16_lossy(&w);
                }
                if flags & 8 != 0 && u(292) & 1 != 0 {
                    x.hidden = u(288) & 1 != 0; // NIS_HIDDEN
                }
            }
            _ => {}
        }
    });
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        let c = &*(lp as *const Cds);
        if c.dw == 1 && c.cb >= 964 {
            tray_msg(std::slice::from_raw_parts(c.p, c.cb as usize));
            return 1;
        }
        // SHAppBarMessage (our own bar's work-area reservation, ABM_SETSTATE...) also goes to "Shell_TrayWnd": hand it to explorer's
        // with a timeout: a hung explorer must not freeze the bar
        let mut r = 0usize;
        SendMessageTimeoutW(find_other("Shell_TrayWnd"), msg, wp, lp, SMTO_ABORTIFHUNG, 2000, &mut r);
        return r as LRESULT;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

thread_local! {
    static TRAY_LAST_CLICK: Cell<(usize, u32, u32)> = const { Cell::new((0, 0, 0)) };
}

/// Posts the same messages explorer would for a click on the icon; the app shows its own window or menu.
unsafe fn tray_click(t: (HWND, u32, u32, u32), left: bool) {
    let (hwnd, uid, cb, ver) = t;
    if cb == 0 {
        return;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    AllowSetForegroundWindow(pid); // so the app can bring its popup menu to the front
    let mut pt: POINT = zeroed();
    GetCursorPos(&mut pt);
    let post = |ev: u32| {
        if ver >= 4 {
            PostMessageW(hwnd, cb, ((pt.x as u32 & 0xffff) | (pt.y as u32) << 16) as usize, (ev | (uid & 0xffff) << 16) as isize);
        } else {
            PostMessageW(hwnd, cb, uid as usize, ev as isize);
        }
    };
    let now = GetTickCount64() as u32;
    let prev = if left { TRAY_LAST_CLICK.replace((hwnd as usize, uid, now)) } else { (0, 0, 0) };
    let double = left && (prev.0, prev.1) == (hwnd as usize, uid) && now.wrapping_sub(prev.2) <= GetDoubleClickTime();
    if double { TRAY_LAST_CLICK.set((0, 0, 0)); }
    match (left, ver >= 4) {
        (true, v4) => {
            [WM_LBUTTONDOWN, WM_LBUTTONUP].into_iter().for_each(post);
            if v4 { post(0x400); } // NIN_SELECT
            if double { post(WM_LBUTTONDBLCLK); }
        }
        (false, v4) => {
            [WM_RBUTTONDOWN, WM_RBUTTONUP].into_iter().for_each(post);
            if v4 { post(WM_CONTEXTMENU); }
        }
    }
}

/// Indices into TAPPS of the icons kept on the bar; the rest live in the chevron flyout.
fn bar_idx() -> Vec<usize> {
    let shown = SHOWN.with_borrow(|s| s.clone());
    TAPPS.with_borrow(|t| t.iter().enumerate().filter(|(_, x)| !x.hidden && shown.as_ref().is_some_and(|s| s.contains(&x.key))).map(|(i, _)| i).collect())
}
/// Bar slots of the tray: the chevron plus the icons kept on the bar.
fn tray_count() -> usize {
    if monitors::secondary() { 0 } else { bar_idx().len() + 1 }
}

/// Indices into TAPPS of the icons only the flyout shows (everything not kept on the bar).
fn over_idx() -> Vec<usize> {
    let bar = bar_idx();
    TAPPS.with_borrow(|t| (0..t.len()).filter(|i| !t[*i].hidden && !bar.contains(i)).collect())
}

fn toggle_shown(key: &str) {
    let mut cur = SHOWN.with_borrow(|s| s.clone()).unwrap_or_else(|| TAPPS.with_borrow(|t| bar_idx().into_iter().map(|i| t[i].key.clone()).collect()));
    match cur.iter().position(|k| k == key) {
        Some(p) => drop(cur.remove(p)),
        None => cur.push(key.to_string()),
    }
    let _ = std::fs::write(appdata_file("topbar-tray.txt"), cur.join("\n"));
    SHOWN.set(Some(cur));
}

// ---------- tray overflow flyout (the chevron): every icon, click / right click work as in the real tray ----------

const FCELL: i32 = 38;

/// (columns, window width, window height) for the current number of icons.
fn fly_size() -> (usize, i32, i32) {
    let n = over_idx().len().max(1);
    let cols = n.min(6);
    (cols, sc(FCELL) * cols as i32 + sc(16), sc(FCELL) * n.div_ceil(cols) as i32 + sc(16) + sc(26))
}

unsafe fn fly_toggle() {
    let w = TRAYFLY.get();
    TRAY_MENU_OWNER.set(null_mut());
    KillTimer(w, 2);
    if IsWindowVisible(w) != 0 {
        ShowWindow(w, SW_HIDE);
        InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0); // the bar's chevron turns with it
        return;
    }
    let (_, fw, fh) = fly_size();
    FHOT.set(-1);
    let scr = monitors::bounds().right;
    let (bx, bw) = bar_x_w();
    let cx = bx + layout(if vert() { axis_len() } else { bw }).apps.0 + sc(12); // above the chevron
    SetWindowRgn(w, CreateRoundRectRgn(0, 0, fw + 1, fh + 1, rr(12), rr(12)), 1);
    let (x, y) = if vert() { (side_x(fw), (cx - fh / 2).clamp(monitors::bounds().top + sc(8), (monitors::bounds().bottom - fh - sc(8)).max(monitors::bounds().top + sc(8)))) } else { ((cx - fw / 2).clamp(monitors::bounds().left + sc(8), (scr - fw - sc(8)).max(monitors::bounds().left + sc(8))), pop_y(fh)) };
    TF_ANIM.set((now_ms(), x, y));
    SetLayeredWindowAttributes(w, 0, 0, LWA_ALPHA); // tf_step fades it in
    SetWindowPos(w, HWND_TOPMOST, x, y + tf_slide(0.0), fw, fh, SWP_SHOWWINDOW);
    InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0); // the bar's chevron turns with it
    SetTimer(w, 1, 15, None);
    SetForegroundWindow(w); // so that WM_ACTIVATE tells us when the user clicks elsewhere
}

/// A tray context menu belongs to another process. Losing activation to it is
/// expected; keep the overflow visible until a click outside both surfaces.
unsafe fn tray_context_tick(hwnd: HWND) {
    if IsWindowVisible(hwnd) == 0 {
        TRAY_MENU_OWNER.set(null_mut());
        KillTimer(hwnd, 2);
        return;
    }
    let buttons = GetAsyncKeyState(VK_LBUTTON as i32) as u16 | GetAsyncKeyState(VK_RBUTTON as i32) as u16;
    let down = buttons & 0x8000 != 0;
    let click = buttons & 1 != 0 || (down && !TRAY_MOUSE_DOWN.get());
    TRAY_MOUSE_DOWN.set(down);
    if !click { return; }
    let mut p: POINT = zeroed(); GetCursorPos(&mut p);
    let mut r: RECT = zeroed(); GetWindowRect(hwnd, &mut r);
    if p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom { return; }
    let under = GetAncestor(WindowFromPoint(p), GA_ROOT);
    let mut class = [0u16; 80];
    let n = GetClassNameW(under, class.as_mut_ptr(), 80).max(0) as usize;
    let mut owner_pid = 0;
    GetWindowThreadProcessId(TRAY_MENU_OWNER.get(), &mut owner_pid);
    let mut under_pid = 0;
    GetWindowThreadProcessId(under, &mut under_pid);
    let native_menu = String::from_utf16_lossy(&class[..n]) == "#32768";
    let app_popup = owner_pid != 0 && owner_pid == under_pid && GetWindowLongW(under, GWL_STYLE) as u32 & WS_POPUP != 0;
    if !native_menu && !app_popup {
        TRAY_MENU_OWNER.set(null_mut());
        KillTimer(hwnd, 2);
        ShowWindow(hwnd, SW_HIDE);
        InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0);
    }
}

/// How far the tray flyout still is from its place at opening progress `e` (0..1): it rises toward the bar's far side.
unsafe fn tf_slide(e: f32) -> i32 {
    let d = ((1.0 - e) * sc(14) as f32) as i32;
    if at_top() { -d } else { d }
}

/// Opening progress 0..1 of the tray flyout, eased, and of its icon `n` (each one starts 25 ms after the previous).
unsafe fn tf_progress(n: i32) -> f32 {
    let age = now_ms().saturating_sub(TF_ANIM.get().0) as f32;
    ease(((age - 25.0 * n as f32) / 200.0).clamp(0.0, 1.0))
}

unsafe extern "system" fn fly_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let cell_at = |lp: LPARAM| -> i32 {
        let (x, y) = ((lp & 0xffff) as i16 as i32 - sc(8), ((lp >> 16) & 0xffff) as i16 as i32 - sc(8));
        let (cols, _, _) = fly_size();
        let n = over_idx().len() as i32;
        if x < 0 || y < 0 || x >= sc(FCELL) * cols as i32 {
            return -1;
        }
        let i = (y / sc(FCELL)) * cols as i32 + x / sc(FCELL);
        if i < n { i } else { -1 }
    };
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut r: RECT = zeroed();
            GetClientRect(hwnd, &mut r);
            fill(dc, r, pal().line, sc(12));
            fill(dc, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, sc(12));
            let (cols, _, _) = fly_size();
            let f = tip_font();
            let of = SelectObject(dc, f);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, pal().dim);
            let mut tip = String::new();
            let over = over_idx();
            TAPPS.with_borrow(|t| {
                for (n, ti) in over.iter().map(|&i| &t[i]).enumerate() {
                    let (x, y) = (sc(8) + (n % cols) as i32 * sc(FCELL), sc(8) + (n / cols) as i32 * sc(FCELL));
                    if FHOT.get() == n as i32 {
                        fill(dc, RECT { left: x, top: y, right: x + sc(FCELL), bottom: y + sc(FCELL) }, pal().hover, sc(6));
                        tip = ti.tip.clone();
                    }
                    if !ti.icon.is_null() {
                        let sz = (sc(20) as f32 * (0.4 + 0.6 * tf_progress(n as i32))) as i32; // pops in
                        DrawIconEx(dc, x + sc(19) - sz / 2, y + sc(18) - sz / 2, ti.icon, sz, sz, 0, null_mut(), DI_NORMAL);
                    }
                }
            });
            if tip.is_empty() {
                tip = if over.is_empty() { "No more icons".into() } else { "Middle click: move to the bar".into() };
            }
            let mut tr = RECT { left: sc(10), top: r.bottom - sc(26), right: r.right - sc(10), bottom: r.bottom - sc(4) };
            DrawTextW(dc, wide(&tip).as_ptr(), -1, &mut tr, DT_LEFT | DT_NOPREFIX | DT_SINGLELINE | DT_END_ELLIPSIS | DT_VCENTER);
            SelectObject(dc, of);
            DeleteObject(f);
            EndPaint(hwnd, &ps);
            0
        }
        WM_MOUSEMOVE => {
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            if FHOT.replace(cell_at(lp)) != cell_at(lp) {
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_MOUSELEAVE => {
            FHOT.set(-1);
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let i = cell_at(lp);
            let ti = over_idx().get(i.max(0) as usize).and_then(|&k| TAPPS.with_borrow(|t| t.get(k).map(|x| ((x.hwnd, x.uid, x.cb, x.ver), x.key.clone()))));
            if let (true, Some((t, key))) = (i >= 0, ti) {
                if msg == WM_MBUTTONDOWN {
                    toggle_shown(&key);
                    InvalidateRect(hwnd, null(), 0);
                } else {
                    if msg == WM_LBUTTONDOWN {
                        TRAY_MENU_OWNER.set(null_mut());
                        KillTimer(hwnd, 2);
                        ShowWindow(hwnd, SW_HIDE);
                    } else {
                        TRAY_MENU_OWNER.set(t.0);
                        let _ = GetAsyncKeyState(VK_LBUTTON as i32);
                        let _ = GetAsyncKeyState(VK_RBUTTON as i32);
                        TRAY_MOUSE_DOWN.set(true);
                        SetTimer(hwnd, 2, 40, None);
                    }
                    InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0); // the bar's chevron turns with it
                    tray_click(t, msg == WM_LBUTTONDOWN);
                }
            }
            0
        }
        WM_ACTIVATE if wp & 0xffff == 0 => {
            if !TRAY_MENU_OWNER.get().is_null() { return 0; }
            ShowWindow(hwnd, SW_HIDE);
            InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0); // the bar's chevron turns with it
            0
        }
        WM_TIMER if wp == 2 => { tray_context_tick(hwnd); 0 }
        WM_KEYDOWN if wp == VK_ESCAPE as usize => {
            TRAY_MENU_OWNER.set(null_mut());
            KillTimer(hwnd, 2);
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_TIMER => {
            let (_, x, y) = TF_ANIM.get();
            let e = tf_progress(0);
            SetLayeredWindowAttributes(hwnd, 0, (255.0 * e) as u8, LWA_ALPHA);
            SetWindowPos(hwnd, null_mut(), x, y + tf_slide(e), 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            InvalidateRect(hwnd, null(), 0);
            if tf_progress(over_idx().len() as i32) >= 1.0 {
                KillTimer(hwnd, 1);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------- tray tooltip: a small popup under the icon after the mouse rests on it ----------

unsafe fn tip_font() -> HFONT {
    CreateFontW(-sc(12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(ui_face()).as_ptr())
}

unsafe extern "system" fn tip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    fill(dc, r, pal().line, sc(8));
    fill(dc, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, sc(8));
    let f = tip_font();
    let of = SelectObject(dc, f);
    SetBkMode(dc, TRANSPARENT as i32);
    SetTextColor(dc, pal().text);
    let mut tr = RECT { left: sc(8), top: sc(5), right: r.right - sc(8), bottom: r.bottom - sc(5) };
    TIP.with_borrow(|s| DrawTextW(dc, wide(s).as_ptr(), -1, &mut tr, DT_LEFT | DT_NOPREFIX | DT_WORDBREAK));
    SelectObject(dc, of);
    DeleteObject(f);
    EndPaint(hwnd, &ps);
    0
}

/// Tooltip text of a bar element ("" = none).
unsafe fn tip_text(h: i32) -> String {
    match h {
        SEARCH => "Search".into(),
        0 => "Start".into(),
        TAPP => "Hidden icons".into(),
        GEAR => pt!("Стиль", "Style", "Estilo").into(),
        CLOCK => {
            let mut t: SYSTEMTIME = zeroed();
            GetLocalTime(&mut t);
            let mut b = [0u16; 80];
            let n = GetDateFormatW(0x0400, 2, &t, null(), b.as_mut_ptr(), 80).max(1) as usize - 1; // DATE_LONGDATE
            String::from_utf16_lossy(&b[..n])
        }
        LANG => ptf!("Язык ввода: {}", "Input language: {}", "Idioma de entrada: {}", layout_names(layouts().1).0),
        WIFI_I => match net() {
            Link::Wifi(q) => ptf!("Wi‑Fi · сигнал {q}%", "Wi‑Fi · signal {q}%", "Wi‑Fi · sinal {q}%"),
            Link::NoInternet(_) => pt!("Wi‑Fi подключён, но интернета нет", "Wi‑Fi connected, no internet", "Wi-Fi conectado, sem internet").into(),
            Link::Cable => pt!("Интернет по кабелю", "Internet over a cable", "Internet por cabo").into(),
            Link::Offline => pt!("Нет подключения к сети", "Not connected", "Não conectado").into(),
        },
        VOL_I => vol_tip(),
        BAT_I => match BAT.get() {
            (p, ac) if p >= 0 => format!("Battery {p}%{}", if ac { " · plugged in" } else { "" }),
            _ => String::new(),
        },
        t if t > TAPP && t < TAPP + 100 => bar_idx().get((t - TAPP - 1) as usize).and_then(|&i| TAPPS.with_borrow(|t| t.get(i).map(|i| i.tip.clone()))).unwrap_or_default(),
        i if i >= 1 => {
            let (wins, lnk) = BTNS.with_borrow(|b| b.get(i as usize).map(|b| (b.wins.clone(), b.pin.and_then(|p| PINS.with_borrow(|p2| p2.get(p).map(|x| wstr_of(&x.lnk))))))).unwrap_or_default();
            let title = |w: HWND| {
                let mut b = [0u16; 256];
                let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
                String::from_utf16_lossy(&b[..n])
            };
            match (wins.first(), lnk) {
                (Some(&w), _) if wins.len() > 1 => format!("{}  (+{})", title(w), wins.len() - 1),
                (Some(&w), _) => title(w),
                (None, Some(l)) => std::path::Path::new(&l).file_stem().unwrap_or_default().to_string_lossy().into(),
                _ => String::new(),
            }
        }
        _ => String::new(),
    }
}

fn vol_tip() -> String {
    match VOL.get() {
        (v, false) if v >= 0 => format!("Volume {v}%"),
        (_, true) => "Muted".into(),
        _ => "Volume".into(),
    }
}

/// Shows `s` in a small rounded popup above the bar, centered on screen x `cx`.
unsafe fn show_tip(s: String, cx: i32) {
    let tw = TIPWND.get();
    if s.is_empty() || tw.is_null() {
        return;
    }
    let (dc, f) = (GetDC(tw), tip_font());
    let of = SelectObject(dc, f);
    let mut r = RECT { left: 0, top: 0, right: sc(280), bottom: 0 };
    DrawTextW(dc, wide(&s).as_ptr(), -1, &mut r, DT_CALCRECT | DT_NOPREFIX | DT_WORDBREAK);
    SelectObject(dc, of);
    DeleteObject(f);
    ReleaseDC(tw, dc);
    let (w, h) = (r.right + sc(16), r.bottom + sc(10));
    TIP.set(s);
    SetWindowRgn(tw, CreateRoundRectRgn(0, 0, w + 1, h + 1, rr(8), rr(8)), 1);
    if vert() {
        let y = (cx - h / 2).clamp(monitors::bounds().top + sc(4), (monitors::bounds().bottom - h - sc(4)).max(monitors::bounds().top + sc(4)));
        SetWindowPos(tw, HWND_TOPMOST, side_x(w), y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        InvalidateRect(tw, null(), 1);
        return;
    }
    let x = (cx - w / 2).clamp(monitors::bounds().left + sc(4), (monitors::bounds().right - w - sc(4)).max(monitors::bounds().left + sc(4)));
    SetWindowPos(tw, HWND_TOPMOST, x, if at_top() { monitors::bounds().top + bar_h() - bar_off() + sc(6) } else { bar_top() + bar_off() - h - sc(6) }, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    InvalidateRect(tw, null(), 1);
}

// ---------- Alt+Tab switcher: the open windows' icons, most recently used first, the selected one's title below ----------

const SW_CELL: i32 = 76;
const SW_PAD: i32 = 14;
const SW_TITLE: i32 = 30;
const SW_PREVIEW: i32 = 280;

unsafe fn clear_switcher_preview() {
    let old = SW_THUMB.replace(0);
    if old != 0 { DwmUnregisterThumbnail(old); }
}

unsafe fn update_switcher_preview() {
    clear_switcher_preview();
    let sw = SWWND.get();
    let source = SW.with_borrow(|(wins, selected)| wins.get(*selected).copied());
    let Some(source) = source.filter(|&w| IsWindow(w) != 0) else { return; };
    let mut handle = 0;
    if DwmRegisterThumbnail(sw, source, &mut handle) < 0 { return; }
    let mut size: SIZE = zeroed();
    let mut r: RECT = zeroed();
    GetClientRect(sw, &mut r);
    DwmQueryThumbnailSourceSize(handle, &mut size);
    let bounds = RECT { left: sc(SW_PAD), top: sc(SW_PAD + SW_CELL), right: r.right - sc(SW_PAD), bottom: r.bottom - sc(SW_TITLE + SW_PAD) };
    let props = DWM_THUMBNAIL_PROPERTIES {
        dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
        rcDestination: previews::fit(bounds, size.cx, size.cy), opacity: 255, fVisible: 1, fSourceClientAreaOnly: 0, ..zeroed()
    };
    if DwmUpdateThumbnailProperties(handle, &props) < 0 { DwmUnregisterThumbnail(handle); } else { SW_THUMB.set(handle); }
}

unsafe fn alt_tab(back: bool) {
    let sw = SWWND.get();
    if IsWindowVisible(sw) == 0 {
        let mut v: Vec<HWND> = Vec::new();
        EnumWindows(Some(collect), &mut v as *mut _ as LPARAM); // z-order: the active window first, then the one before it
        // per monitor: only the windows on the active window's monitor (when there is another one to switch to), shown on that monitor
        if i18n::style::alttab_per_monitor() && !v.is_empty() {
            let of = |w: HWND| MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST);
            let m0 = of(v[0]);
            let mut mi: MONITORINFO = zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(m0, &mut mi) != 0 {
                let same: Vec<HWND> = v.iter().copied().filter(|&w| of(w) == m0).collect();
                if same.len() > 1 {
                    v = same;
                }
            }
        }
        let n = v.len();
        if n == 0 {
            return SWITCHING.store(false, Relaxed);
        }
        // Resolve once per session at the actual switcher size; icons returned by the shell are owned.
        let icons = v.iter().map(|&window| {
            let exe = exe_of(window);
            let path = known_packaged_app(&exe).map(|id| format!(r"shell:AppsFolder\{id}")).unwrap_or(exe);
            let icon = if path.is_empty() { null_mut() } else { item_icon(&path, sc(36)) };
            if icon.is_null() { (icon_of(window), false) } else { (icon, true) }
        }).collect();
        SW_ICONS.set(icons);
        SW.set((v, if n == 1 { 0 } else if back { n - 1 } else { 1 }));
        // Showing a popup under a stationary pointer can synthesize WM_MOUSEMOVE.
        let mut pointer: POINT = zeroed();
        SW_START_POINTER.set((GetCursorPos(&mut pointer) != 0).then_some((pointer.x, pointer.y)));
        let monitor=winrust_common::screens::for_window(GetForegroundWindow()).work;
        let scr = monitor.width();
        let w = (n as i32 * sc(SW_CELL) + 2 * sc(SW_PAD)).max(sc(560)).min(scr - sc(40));
        let h = sc(SW_PAD * 2 + SW_CELL + SW_PREVIEW + SW_TITLE).min(monitor.height() - sc(40));
        SetWindowRgn(sw, CreateRoundRectRgn(0, 0, w + 1, h + 1, rr(18), rr(18)), 1);
        SetWindowPos(sw, HWND_TOPMOST, monitor.left+(scr-w)/2, monitor.top+(monitor.height()-h)/2, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    } else {
        SW.with_borrow_mut(|(v, i)| *i = if back { (*i + v.len() - 1) % v.len() } else { (*i + 1) % v.len() });
    }
    update_switcher_preview();
    InvalidateRect(sw, null(), 0);
}

/// Alt released: switch to the selected window (restored if minimized). Esc: just close.
unsafe fn alt_done(cancel: bool) {
    clear_switcher_preview();
    SW_START_POINTER.set(None);
    ShowWindow(SWWND.get(), SW_HIDE);
    for (icon, owned) in SW_ICONS.take() { if owned && !icon.is_null() { DestroyIcon(icon); } }
    let (v, i) = SW.take();
    if let Some(&w) = v.get(i).filter(|&&w| !cancel && IsWindow(w) != 0) {
        if IsIconic(w) != 0 {
            ShowWindow(w, SW_RESTORE);
        }
        force_fg(w);
    }
}

fn switcher_hit(x: i32, y: i32, width: i32, pad: i32, height: i32, count: usize) -> Option<usize> {
    if count == 0 || x < pad || y < pad || y >= pad + height { return None; }
    let cell = (width - 2 * pad) / count as i32;
    if cell <= 0 { return None; }
    let index = ((x - pad) / cell) as usize;
    (index < count).then_some(index)
}

unsafe extern "system" fn sw_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE { return MA_NOACTIVATE as isize; }
    if msg == WM_MOUSEMOVE || msg == WM_LBUTTONUP {
        let mut r: RECT = zeroed();
        GetClientRect(hwnd, &mut r);
        let x = (lp as u16 as i16) as i32;
        let y = ((lp >> 16) as u16 as i16) as i32;
        if msg == WM_MOUSEMOVE {
            let mut screen = POINT { x, y };
            if ClientToScreen(hwnd, &mut screen) != 0 {
                if SW_START_POINTER.get() == Some((screen.x, screen.y)) { return 0; }
                SW_START_POINTER.set(None);
            }
        }
        let hit = SW.with_borrow(|(v, _)| switcher_hit(x, y, r.right, sc(SW_PAD), sc(SW_CELL), v.len()));
        if let Some(index) = hit {
            let changed = SW.with_borrow_mut(|(_, selected)| { let changed = *selected != index; *selected = index; changed });
            if changed { update_switcher_preview(); InvalidateRect(hwnd, null(), 0); }
            if msg == WM_LBUTTONUP { SWITCHING.store(false, Relaxed); alt_done(false); }
        }
        return 0;
    }
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    let (mem, bmp) = (CreateCompatibleDC(dc), CreateCompatibleBitmap(dc, r.right, r.bottom));
    let ob = SelectObject(mem, bmp);
    fill(mem, r, pal().line, sc(18));
    fill(mem, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, sc(18));
    let pad = sc(SW_PAD);
    SW.with_borrow(|(v, sel)| {
        let cell = (r.right - 2 * pad) / v.len().max(1) as i32;
        let isz = sc(36).min(cell - sc(14)).max(sc(12));
        for (k, _) in v.iter().enumerate() {
            let x = pad + k as i32 * cell;
            if k == *sel {
                let c = RECT { left: x + sc(3), top: pad, right: x + cell - sc(3), bottom: pad + sc(SW_CELL) - sc(6) };
                fill(mem, c, pal().accent, sc(12)); // accent ring around the selected window
                fill(mem, RECT { left: c.left + sc(2), top: c.top + sc(2), right: c.right - sc(2), bottom: c.bottom - sc(2) }, pal().active, sc(10));
            }
            let ic = SW_ICONS.with_borrow(|icons| icons.get(k).map_or(null_mut(), |entry| entry.0));
            if !ic.is_null() {
                DrawIconEx(mem, x + (cell - isz) / 2, pad + (sc(SW_CELL) - sc(6) - isz) / 2, ic, isz, isz, 0, null_mut(), DI_NORMAL);
            }
        }
        if let Some(&w) = v.get(*sel) {
            let mut b = [0u16; 256];
            let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
            let f = CreateFontW(-sc(14), 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, 5, 0, wide(ui_face()).as_ptr());
            let of = SelectObject(mem, f);
            SetBkMode(mem, TRANSPARENT as i32);
            text(mem, &String::from_utf16_lossy(&b[..n]), RECT { left: pad, top: r.bottom - sc(SW_TITLE + SW_PAD), right: r.right - pad, bottom: r.bottom - pad }, pal().text, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
            if SW_THUMB.get() == 0 {
                text(mem, pt!("Предпросмотр недоступен", "Preview unavailable", "Prévia indisponível"), RECT { left: pad, top: pad + sc(SW_CELL), right: r.right - pad, bottom: r.bottom - sc(SW_TITLE + SW_PAD) }, pal().dim, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            SelectObject(mem, of);
            DeleteObject(f);
        }
    });
    BitBlt(dc, 0, 0, r.right, r.bottom, mem, 0, 0, SRCCOPY);
    SelectObject(mem, ob);
    DeleteObject(bmp);
    DeleteDC(mem);
    EndPaint(hwnd, &ps);
    0
}

unsafe fn hide_tip(bar: HWND) {
    KillTimer(bar, 2);
    ShowWindow(TIPWND.get(), SW_HIDE);
}

unsafe fn set_state(hwnd: HWND, state: usize) {
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = hwnd;
    ab.lParam = state as isize;
    SHAppBarMessage(ABM_SETSTATE, &mut ab);
}

/// Hide Explorer's bars while the WinRust panels are active.
unsafe fn hide_taskbar() {
    if monitors::secondary() { return; }
    set_state(tray()[0], ABS_AUTOHIDE as usize);
    for t in tray().into_iter().filter(|t| !t.is_null()) {
        ShowWindow(t, SW_HIDE);
    }
    for screen in secondary::screens() { ShowWindow(screen.hwnd(), SW_HIDE); }
}

fn taskbar_state_file() -> PathBuf {
    appdata_file("topbar-taskbar-state.txt")
}

/// The taskbar mode (always on top / auto-hide bits) the user had before the bar hid it. It lives in a file so that
/// `--restore` (reshell's watchdog after a crash) puts back the user's own mode, not the Windows default.
fn saved_taskbar_state() -> Option<usize> {
    std::fs::read_to_string(taskbar_state_file()).ok()?.trim().parse().ok()
}

fn forget_taskbar_state() {
    let _ = std::fs::remove_file(taskbar_state_file());
}

/// At start: the mode to give back later. A file left by a crashed run wins (explorer's current mode is then our own
/// auto-hide); otherwise the current mode is the user's and is written down. Without explorer's taskbar: the default.
unsafe fn remember_taskbar_state() -> usize {
    if let Some(s) = saved_taskbar_state() {
        return s;
    }
    let tb = tray()[0];
    if tb.is_null() {
        return ABS_ALWAYSONTOP as usize;
    }
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = tb;
    let s = SHAppBarMessage(ABM_GETSTATE, &mut ab);
    let _ = std::fs::write(taskbar_state_file(), s.to_string());
    s
}

unsafe fn show_taskbar(state: usize) {
    set_state(tray()[0], state);
    for t in tray().into_iter().filter(|t| !t.is_null()) {
        ShowWindow(t, SW_SHOWNA);
    }
    for screen in secondary::screens() { ShowWindow(screen.hwnd(), SW_SHOWNA); }
}

// Explorer may re-show its taskbars on hover or restart.
unsafe fn hide_taskbar_if_shown() {
    if monitors::secondary() { return; }
    let primary = tray()[0];
    if (!primary.is_null() && IsWindowVisible(primary) != 0) || secondary::screens().iter().any(|s| IsWindowVisible(s.hwnd()) != 0) {
        hide_taskbar();
    }
}

/// Reserves the taskbar strip of this monitor (maximized windows stay above it).
// The widget is a separate topmost window. Re-raising the bar must not cover it.
unsafe fn keep_widget_above_bar() {
    let bar = BAR.load(Relaxed) as HWND;
    if FULLSCREEN.load(Relaxed) || fullscreen_now(bar) { return; }
    let widget = FindWindowW(null(), wide("WinRustClaudeUsageWidget").as_ptr());
    if !widget.is_null() && IsWindowVisible(widget) != 0 {
        SetWindowPos(widget, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

unsafe fn place(hwnd: HWND) {
    apply_opacity(hwnd);
    let b = monitors::bounds();
    let strip = if dock() || monitors::autohide() { 0 } else { bar_h() };
    let mut ab: APPBARDATA = zeroed(); ab.cbSize = size_of::<APPBARDATA>() as u32; ab.hWnd = hwnd; ab.rc = b.rect();
    ab.uEdge = if vert() { if i18n::style::side() == i18n::style::Side::Left { ABE_LEFT } else { ABE_RIGHT } } else if at_top() { ABE_TOP } else { ABE_BOTTOM };
    SHAppBarMessage(ABM_QUERYPOS, &mut ab);
    match ab.uEdge { ABE_LEFT => ab.rc.right = ab.rc.left + strip, ABE_RIGHT => ab.rc.left = ab.rc.right - strip, ABE_TOP => ab.rc.bottom = ab.rc.top + strip, _ => ab.rc.top = ab.rc.bottom - strip }
    SHAppBarMessage(ABM_SETPOS, &mut ab);
    if find_other("Shell_TrayWnd").is_null() {
        let mut work = b.rect();
        match ab.uEdge { ABE_LEFT => work.left += strip, ABE_RIGHT => work.right -= strip, ABE_TOP => work.top += strip, _ => work.bottom -= strip }
        set_work_area(work);
    }
    let (x,w) = bar_x_w();
    SetWindowRgn(hwnd, if dock() { CreateRoundRectRgn(0, 0, w + 1, bar_h() + 1, bar_h(), bar_h()) } else { null_mut() }, 1);
    // Repositioning during a game's display-mode switch must not raise the bar over it.
    let z = if FULLSCREEN.load(Relaxed) || fullscreen_now(hwnd) { SWP_NOZORDER } else { 0 };
    if vert() { SetWindowPos(hwnd, HWND_TOPMOST, bar_x(), b.top, bar_h(), b.height(), SWP_NOACTIVATE | z); }
    else { SetWindowPos(hwnd, HWND_TOPMOST, x, bar_y(), w, bar_h(), SWP_NOACTIVATE | z); }
    keep_widget_above_bar();
    InvalidateRect(hwnd, null(), 0);
}
unsafe fn set_work_area(mut want: RECT) {
    let mut info: MONITORINFO = zeroed(); info.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(MonitorFromRect(&want, MONITOR_DEFAULTTONEAREST), &mut info);
    let cur = info.rcWork;
    if (cur.left, cur.top, cur.right, cur.bottom) != (want.left, want.top, want.right, want.bottom) {
        SystemParametersInfoW(SPI_SETWORKAREA, 0, &mut want as *mut _ as *mut _, SPIF_SENDCHANGE);
    }
}

// ---------- data: windows, pins, tray apps, volume, wifi, battery ----------

thread_local! {
    static EXE_CACHE: RefCell<HashMap<usize, (u32, String)>> = RefCell::new(HashMap::new()); // hwnd -> (pid, exe): refresh runs twice a second
}

unsafe fn exe_of(h: HWND) -> String {
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, &mut pid);
    if let Some(e) = EXE_CACHE.with_borrow(|c| c.get(&(h as usize)).filter(|(p, e)| *p == pid && !e.is_empty()).map(|(_, e)| e.clone())) {
        return e;
    }
    let p = OpenProcess(0x1000, 0, pid); // PROCESS_QUERY_LIMITED_INFORMATION
    if p.is_null() {
        return String::new();
    }
    let (mut b, mut n) = ([0u16; 520], 520u32);
    let ok = QueryFullProcessImageNameW(p, 0, b.as_mut_ptr(), &mut n);
    CloseHandle(p);
    let exe = if ok == 0 { String::new() } else { String::from_utf16_lossy(&b[..n as usize]).to_lowercase() };
    EXE_CACHE.with_borrow_mut(|c| {
        if c.len() > 512 {
            c.clear(); // closed windows never leave on their own
        }
        c.insert(h as usize, (pid, exe.clone()));
    });
    exe
}

unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> i32 {
    let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    let mut cloaked = 0u32; // UWP windows that are suspended / on another desktop are visible but cloaked
    DwmGetWindowAttribute(h, 14, &mut cloaked as *mut _ as *mut _, 4);
    let mut cls = [0u16; 32];
    let n = GetClassNameW(h, cls.as_mut_ptr(), 32) as usize;
    let ours = String::from_utf16_lossy(&cls[..n]) == "topbar";
    if IsWindowVisible(h) != 0 && GetWindow(h, GW_OWNER).is_null() && cloaked == 0 && !ours && GetWindowTextLengthW(h) > 0 && (ex & WS_EX_TOOLWINDOW == 0 || ex & WS_EX_APPWINDOW != 0) {
        (*(lp as *mut Vec<HWND>)).push(h);
    }
    1
}

/// "%windir%\explorer.exe" -> "C:\Windows\explorer.exe" (unknown variables stay as they are).
fn expand_env(s: &str) -> String {
    let parts: Vec<&str> = s.split('%').collect();
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        match std::env::var(p) {
            // odd pieces sit between two '%': a variable name
            Ok(v) if i % 2 == 1 && i + 1 < parts.len() => out.push_str(&v),
            _ if i % 2 == 1 && i + 1 < parts.len() => out.push_str(&format!("%{p}%")),
            _ if i % 2 == 1 => out.push_str(&format!("%{p}")), // a lone '%' with nothing to close it
            _ => out.push_str(p),
        }
    }
    out
}

/// Target exe of a shortcut (lower-case), "" if it has none (e.g. Store apps).
unsafe fn lnk_target(lnk: &[u16]) -> String {
    (|| -> Option<String> {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
        let mut b = [0u16; 520];
        sl.GetPath(&mut b, null_mut(), 0).ok()?;
        let path = String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0)?]);
        if !path.is_empty() {
            return Some(path.to_lowercase());
        }
        // shell links without a file target (the File Explorer pin) usually take their icon from the app's exe:
        // "%windir%\explorer.exe,0" -> match the app's windows by that exe
        let mut idx = 0;
        sl.GetIconLocation(&mut b, &mut idx).ok()?;
        let icon = String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0)?]);
        let icon = expand_env(&icon).to_lowercase();
        icon.ends_with(".exe").then_some(icon)
    })()
    .unwrap_or_default()
}

/// The target's own icon: SHGetFileInfo on the .lnk adds the shortcut arrow, so that is only the fallback.
unsafe fn lnk_icon(lnk: &[u16], target: &str) -> HICON {
    let ic = item_icon(&wstr_of(lnk), icon_px());
    if !ic.is_null() {
        return ic;
    }
    let mut icon: HICON = null_mut();
    if !target.is_empty() {
        ExtractIconExW(wide(target).as_ptr(), 0, null_mut(), &mut icon, 1);
    }
    if icon.is_null() {
        let mut sfi: SHFILEINFOW = zeroed();
        SHGetFileInfoW(lnk.as_ptr(), 0, &mut sfi, size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_SMALLICON);
        icon = sfi.hIcon;
    }
    icon
}

/// Size app icons are drawn at (24 logical px, like the Windows 11 taskbar). Icons are loaded at exactly this size:
/// a 32 px icon stretched by DrawIconEx comes out jagged.
fn icon_px() -> i32 {
    sc(24)
}

/// Icon of a file, shortcut (its target's icon, no arrow) or shell item ("shell:AppsFolder\<app id>") rendered by the
/// shell at exactly `px` pixels, the way Explorer gets its icons. Null if the shell has none.
unsafe fn item_icon(path: &str, px: i32) -> HICON {
    use windows::Win32::{
        Foundation::SIZE,
        UI::Shell::{IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY},
    };
    let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide(path).as_ptr()), None) else { return null_mut() };
    let Ok(f) = item.cast::<IShellItemImageFactory>() else { return null_mut() };
    let Ok(bmp) = f.GetImage(SIZE { cx: px, cy: px }, SIIGBF_ICONONLY) else { return null_mut() };
    let color = bmp.0 as HBITMAP;
    let mask = CreateBitmap(px, px, 1, 1, null()); // ignored: the 32-bit colour bitmap carries the alpha
    let mut ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let ic = CreateIconIndirect(&mut ii);
    DeleteObject(mask);
    DeleteObject(color);
    ic
}

thread_local! {
    static EXE_ICONS: RefCell<HashMap<String, HICON>> = RefCell::new(HashMap::new()); // crisp icons of running apps, by exe
}

/// Icon of a running window for its bar button: its exe's icon at the exact size (cached), else what the window reports.
/// Apps run by a generic host (Store apps in ApplicationFrameHost, Java games in javaw, scripts in python...) would all
/// get the host's icon: those keep the window's own icon.
unsafe fn win_icon(w: HWND) -> HICON {
    let exe = exe_of(w);
    const HOSTS: [&str; 8] = ["applicationframehost.exe", "javaw.exe", "java.exe", "pythonw.exe", "python.exe", "mmc.exe", "rundll32.exe", "dllhost.exe"];
    if exe.rsplit('\\').next() == Some("applicationframehost.exe") {
        let mut child_icon: HICON = null_mut();
        EnumChildWindows(w, Some(hosted_icon), &mut child_icon as *mut _ as LPARAM);
        if !child_icon.is_null() { return child_icon; }
    }
    if exe.is_empty() || HOSTS.iter().any(|h| exe.rsplit('\\').next() == Some(*h)) {
        return icon_of(w);
    }
    let ic = EXE_ICONS.with_borrow_mut(|m| *m.entry(exe.clone()).or_insert_with(|| {
        let packaged = known_packaged_app(&exe).map(|id| item_icon(&format!(r"shell:AppsFolder\{id}"), icon_px())).unwrap_or(null_mut());
        if packaged.is_null() { item_icon(&exe, icon_px()) } else { packaged }
    }));
    if ic.is_null() { icon_of(w) } else { ic }
}

unsafe extern "system" fn hosted_icon(child: HWND, data: LPARAM) -> i32 {
    let path = exe_of(child);
    let Some(id) = known_packaged_app(&path) else { return 1 };
    let icon = EXE_ICONS.with_borrow_mut(|m| *m.entry(path).or_insert_with(||
        item_icon(&format!(r"shell:AppsFolder\{id}"), icon_px())));
    if icon.is_null() { 1 } else { *(data as *mut HICON) = icon; 0 }
}

/// "c:\program files\windowsapps\claude_5.1.0.0_x64__pzs8\app\claude.exe" -> ("claude_pzs8", "app\claude.exe"):
/// the package family (name + publisher id, the same across versions) and the path inside the package folder.
fn msix_family(target: &str) -> Option<(String, String)> {
    let l = target.to_lowercase();
    let (_, tail) = l.split_once(r"\windowsapps\")?;
    let (folder, rest) = tail.split_once('\\')?;
    let parts: Vec<&str> = folder.split('_').collect(); // name_version_arch_resourceid_publisherid
    (parts.len() == 5).then(|| (format!("{}_{}", parts[0], parts[4]), rest.to_string()))
}

/// App IDs confirmed from the Windows AppsFolder; never guess arbitrary package IDs.
fn known_packaged_app(target: &str) -> Option<&'static str> {
    let lower = target.to_ascii_lowercase();
    if lower.ends_with(r"\systemapps\microsoft.windows.sechealthui_cw5n1h2txyewy\sechealthui.exe") {
        return Some("Microsoft.Windows.SecHealthUI_cw5n1h2txyewy!SecHealthUI");
    }
    match msix_family(target)?.0.as_str() {
        "microsoft.windowsterminal_8wekyb3d8bbwe" => Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
        "5319275a.whatsappdesktop_cv1g1gvanyjgm" => Some("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"),
        "openai.codex_2p2nqsd0c76g0" => Some("OpenAI.Codex_2p2nqsd0c76g0!App"),
        _ => None,
    }
}

/// A pin of a Store (MSIX) app points into its versioned package folder, which is gone after every app update
/// ("Windows cannot find ...\Claude_5.11492.5.0_x64__...\claude.exe"). Re-points the .lnk to the installed version.
/// Returns the new target (lower-case), None if the target exists or is not in a package.
unsafe fn fix_msix_pin(lnk: &[u16], target: &str) -> Option<String> {
    use windows_sys::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};
    if target.is_empty() || std::path::Path::new(target).exists() {
        return None;
    }
    let (family, rest) = msix_family(target)?;
    let fam = wide(&family);
    let (mut count, mut len) = (0u32, 0u32);
    GetPackagesByPackageFamily(fam.as_ptr(), &mut count, null_mut(), &mut len, null_mut()); // sizes only
    if count == 0 {
        return None; // the app was uninstalled
    }
    let (mut names, mut buf) = (vec![null_mut::<u16>(); count as usize], vec![0u16; len as usize]);
    if GetPackagesByPackageFamily(fam.as_ptr(), &mut count, names.as_mut_ptr(), &mut len, buf.as_mut_ptr()) != 0 {
        return None;
    }
    let mut path = [0u16; 520];
    let mut plen = path.len() as u32;
    if GetPackagePathByFullName(names[0], &mut plen, path.as_mut_ptr()) != 0 {
        return None;
    }
    let new = std::path::Path::new(&wstr_of(&path)).join(&rest);
    if !new.exists() {
        return None;
    }
    let new = new.to_string_lossy().to_lowercase();
    let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
    let pf = sl.cast::<IPersistFile>().ok()?;
    pf.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
    sl.SetPath(PCWSTR(wide(&new).as_ptr())).ok()?;
    pf.Save(PCWSTR(lnk.as_ptr()), true).ok()?;
    Some(new)
}

fn pin_order_file() -> PathBuf {
    appdata_file("topbar-pin-order.txt")
}

/// The pins' current order, as the .lnk file names, one per line.
unsafe fn save_pin_order() {
    let text: String = PINS.with_borrow(|p| p.iter().map(|x| format!("{}
", std::path::Path::new(&wstr_of(&x.lnk)).file_name().unwrap_or_default().to_string_lossy())).collect());
    let _ = std::fs::write(pin_order_file(), text);
}

/// Squirrel shortcuts point to Update.exe, while their windows run from app-<version>.
unsafe fn squirrel_shortcut(lnk: &[u16], target: &str) -> Option<(String, String)> {
    let root = target.strip_suffix(r"\update.exe")?;
    let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
    sl.cast::<IPersistFile>().ok()?.Load(PCWSTR(lnk.as_ptr()), STGM(0)).ok()?;
    let mut buffer = [0u16; 1024];
    sl.GetArguments(&mut buffer).ok()?;
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    let args = String::from_utf16_lossy(&buffer[..end]).to_lowercase();
    let mut words = args.split_whitespace();
    let exe = loop { match words.next()? { "--processstart" | "--processstartandwait" => break words.next()?.trim_matches('"').to_string(), _ => {} } };
    if exe.is_empty() || exe.contains(['\\', '/', ':']) || !exe.ends_with(".exe") { return None; }
    Some((root.to_string(), exe))
}

fn squirrel_matches(identity: &(String, String), executable: &str) -> bool {
    let Some(rest) = executable.strip_prefix(&identity.0).and_then(|s| s.strip_prefix('\\')) else { return false };
    let Some((version, name)) = rest.split_once('\\') else { return false };
    version.starts_with("app-") && name == identity.1
}

/// Suppress only the shortcut created together with our marker; never delete either pin.
fn redundant_auto_explorer_pin(target: &str, name: &str, explorer_pin: bool, marker_created: Option<std::time::SystemTime>, link_created: Option<std::time::SystemTime>) -> bool {
    if !explorer_pin || !target.ends_with(r"\rust-explorer\rust-explorer.exe") || !name.eq_ignore_ascii_case("rust-explorer.lnk") { return false; }
    match (marker_created, link_created) {
        (Some(a), Some(b)) => a.duration_since(b).or_else(|_| b.duration_since(a)).is_ok_and(|d| d <= std::time::Duration::from_secs(2)),
        _ => false,
    }
}

/// Pinned apps (the .lnk files Windows keeps for the taskbar) with their icons and target exe.
unsafe fn load_pins() {
    let Some(appdata) = std::env::var_os("APPDATA") else { return };
    let dir = PathBuf::from(appdata).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
    let mut files: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk"))).collect();
    files.sort();
    files.sort_by_key(|f| std::cmp::Reverse(lnk_uses(f))); // most used first (stable: ties stay alphabetical)
    if let Ok(saved) = std::fs::read_to_string(appdata_file("topbar-pin-order.txt")) {
        let order: HashMap<String, usize> = saved.lines().enumerate().map(|(i, p)| (std::path::Path::new(p).file_name().unwrap_or_default().to_string_lossy().to_lowercase(), i)).collect();
        files.sort_by_key(|p| order.get(&p.file_name().unwrap_or_default().to_string_lossy().to_lowercase()).copied().unwrap_or(usize::MAX));
    }
    let marker = appdata_file("topbar-explorer-pin.txt");
    let marker_created = std::fs::metadata(&marker).and_then(|m| m.created()).ok();
    let explorer = file_explorer_exe();
    let explorer_pinned = files.iter().any(|f| lnk_target(&wide(&f.to_string_lossy())) == explorer);
    for f in files {
        let lnk = wide(&f.to_string_lossy());
        let target = lnk_target(&lnk);
        let target = fix_msix_pin(&lnk, &target).unwrap_or(target);
        let created = std::fs::metadata(&f).and_then(|m| m.created()).ok();
        if redundant_auto_explorer_pin(&target, &f.file_name().unwrap_or_default().to_string_lossy(), explorer_pinned, marker_created, created) { continue; }
        let icon = lnk_icon(&lnk, &target);
        let squirrel = squirrel_shortcut(&lnk, &target);
        PINS.with_borrow_mut(|p| p.push(Pin { lnk, target, squirrel, icon }));
    }
    // once: a File Explorer button for the installed file manager (the marker keeps an unpinned one gone)
    let rx = std::env::var_os("ProgramFiles").map(|pf| PathBuf::from(pf).join(r"rust-explorer\rust-explorer.exe"));
    if let Some(rx) = rx.filter(|rx| rx.is_file() && !marker.exists()) {
        if !explorer_pinned { pin_exe(&rx.to_string_lossy()); }
        let _ = std::fs::write(marker, "1");
    }
}

/// The exe the File Explorer pin stands for (lower-case): its icon location, "%windir%\explorer.exe".
fn file_explorer_exe() -> String {
    expand_env(r"%windir%\explorer.exe").to_lowercase()
}

/// The windows of WinRust's file manager belong to the File Explorer pin when there is one: that pin is what the user clicks
/// to open "Explorer" here, and only windows of explorer.exe matched it, so its button never showed them (a minimized
/// window looked gone and the click started a second one). Without such a pin they keep their own exe's button.
fn as_pinned_exe(exe: &str, explorer: &str, explorer_pinned: bool) -> String {
    if explorer_pinned && exe.ends_with(r"\rust-explorer\rust-explorer.exe") { explorer.to_string() } else { exe.to_string() }
}

fn refresh_buttons() {
    let mut wins: Vec<HWND> = Vec::new();
    unsafe { EnumWindows(Some(collect), &mut wins as *mut _ as LPARAM) };
    let mut btns = vec![Btn { pin: None, wins: vec![], icon: null_mut() }];
    PINS.with_borrow(|pins| btns.extend((0..pins.len()).map(|i| Btn { pin: Some(i), wins: vec![], icon: null_mut() })));
    let mut loose: Vec<HWND> = Vec::new();
    let explorer = file_explorer_exe();
    let explorer_pinned = PINS.with_borrow(|p| p.iter().any(|p| p.target == explorer));
    for w in wins {
        let exe = unsafe { exe_of(w) };
        let exe = as_pinned_exe(&exe, &explorer, explorer_pinned);
        let pin = PINS.with_borrow(|p| p.iter().position(|p| (!p.target.is_empty() && p.target == exe) || p.squirrel.as_ref().is_some_and(|id| squirrel_matches(id, &exe))));
        match pin {
            Some(i) => btns[1 + i].wins.push(w),
            None => loose.push(w),
        }
    }
    // EnumWindows lists by z-order, so clicking a window would jump its button to the front: keep the order they first appeared in
    ORDER.with_borrow_mut(|o| {
        o.retain(|w| loose.contains(w));
        o.extend(loose.iter().filter(|w| !o.contains(w)).copied().collect::<Vec<_>>());
        // Unpinned apps get the same window grouping and preview picker as pins.
        let mut groups: HashMap<String, usize> = HashMap::new();
        for &w in o.iter() {
            let exe = unsafe { exe_of(w) };
            if let Some(&i) = groups.get(&exe).filter(|_| !exe.is_empty()) {
                btns[i].wins.push(w);
            } else {
                if !exe.is_empty() { groups.insert(exe, btns.len()); }
                btns.push(Btn { pin: None, wins: vec![w], icon: unsafe { win_icon(w) } });
            }
        }
    });
    let keys: Vec<DragButton> = btns.iter().skip(1).filter_map(key_for_button).collect();
    BUTTON_ORDER.with_borrow_mut(|order| {
        order.retain(|key| keys.contains(key));
        for key in &keys { if !order.contains(key) { order.push(key.clone()); } }
        btns[1..].sort_by_key(|b| key_for_button(b).and_then(|key| order.iter().position(|x| *x == key)).unwrap_or(usize::MAX));
    });
    BTNS.set(btns);
}

unsafe fn endpoint() -> Option<IAudioEndpointVolume> {
    EP.with_borrow_mut(|e| {
        if e.is_none() {
            *e = (|| -> windows::core::Result<IAudioEndpointVolume> {
                let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                en.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)
            })()
            .ok();
        }
        e.clone()
    })
}

unsafe fn read_volume() {
    let v = endpoint().and_then(|e| Some(((e.GetMasterVolumeLevelScalar().ok()? * 100.0).round() as i32, e.GetMute().ok()?.as_bool())));
    if v.is_none() {
        EP.set(None); // device changed: look the endpoint up again next time
    }
    VOL.set(v.unwrap_or((-1, false)));
}

unsafe fn set_volume(v: i32) {
    if let Some(e) = endpoint() {
        let _ = e.SetMasterVolumeLevelScalar(v.clamp(0, 100) as f32 / 100.0, null());
        let _ = e.SetMute(false, null());
        read_volume();
    }
}

unsafe fn add_volume(delta: i32) {
    if let Some(e) = endpoint() {
        let v = (VOL.get().0.max(0) + delta).clamp(0, 100);
        let _ = e.SetMasterVolumeLevelScalar(v as f32 / 100.0, null());
        let _ = e.SetMute(false, null());
        read_volume();
    }
}

unsafe fn toggle_mute() {
    if let Some(e) = endpoint() {
        let _ = e.SetMute(!VOL.get().1, null());
        read_volume();
    }
}

thread_local! {
    static WLAN: Cell<usize> = const { Cell::new(0) }; // WLAN client handle, opened once (opening it talks to wlansvc every time)
}

unsafe fn read_wifi() {
    let mut h: HANDLE = WLAN.get() as HANDLE;
    let mut q = -1;
    if h.is_null() {
        let mut ver = 0u32;
        if WlanOpenHandle(2, null(), &mut ver, &mut h) != 0 {
            h = null_mut();
        }
        WLAN.set(h as usize);
    }
    if !h.is_null() {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = null_mut();
        if WlanEnumInterfaces(h, null(), &mut list) != 0 {
            WlanCloseHandle(h, null()); // stale handle (service restarted): reopen next time
            WLAN.set(0);
        } else {
            let l = &*list;
            for i in 0..l.dwNumberOfItems as usize {
                let ifc = &*l.InterfaceInfo.as_ptr().add(i);
                let (mut size, mut data) = (0u32, null_mut());
                if ifc.isState == wlan_interface_state_connected && WlanQueryInterface(h, &ifc.InterfaceGuid, wlan_intf_opcode_current_connection, null(), &mut size, &mut data, null_mut()) == 0 {
                    q = (*(data as *const WLAN_CONNECTION_ATTRIBUTES)).wlanAssociationAttributes.wlanSignalQuality as i32;
                    WlanFreeMemory(data);
                }
            }
            WlanFreeMemory(list as *const _);
        }
    }
    WIFI.set(q);
    // Windows' own verdict (the same one its tray icon shows): a connection without internet is not "online"
    use windows_sys::Win32::{NetworkManagement::IpHelper::GetNetworkConnectivityHint, Networking::WinSock::{NL_NETWORK_CONNECTIVITY_HINT, NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintInternetAccess}};
    let mut hint: NL_NETWORK_CONNECTIVITY_HINT = zeroed();
    // a failed call (old Windows) counts as online: never show "no internet" on a guess
    INET.set(GetNetworkConnectivityHint(&mut hint) != 0 || {
        let lvl = hint.ConnectivityLevel;
        lvl == NetworkConnectivityLevelHintInternetAccess || lvl == NetworkConnectivityLevelHintConstrainedInternetAccess
    });
}

/// What the network icon shows.
#[derive(Clone, Copy, PartialEq)]
enum Link {
    Wifi(i32),      // on wifi with internet, signal 0..100
    NoInternet(i32), // on wifi, but no way out
    Cable,          // internet over ethernet
    Offline,        // no connection at all
}

fn net() -> Link {
    match (WIFI.get(), INET.get()) {
        (q, true) if q >= 0 => Link::Wifi(q),
        (q, false) if q >= 0 => Link::NoInternet(q),
        (_, true) => Link::Cable,
        _ => Link::Offline,
    }
}

/// Wi-Fi arcs lit for a signal of `q` percent: 1..3.
fn arcs_lit(q: i32) -> i32 {
    if q >= 67 { 3 } else if q >= 34 { 2 } else { 1 }
}

/// The Wi-Fi symbol drawn with anti-aliased arcs: `lit` of the 3 arcs in `on`, the rest in `off`, centered on (cx, cy),
/// `s` px tall. `mark`: 0 none, 1 a cross (not connected), 2 an exclamation mark (connected, no internet).
unsafe fn wifi_glyph(dc: HDC, cx: i32, cy: i32, s: i32, lit: i32, on: u32, off: u32, mark: u8) {
    let mut g: *mut GpGraphics = null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    let argb = |c: u32| 0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255);
    let pen = |c: u32, w: f32| {
        let mut p: *mut GpPen = null_mut();
        GdipCreatePen1(argb(c), w, UnitPixel, &mut p);
        GdipSetPenStartCap(p, LineCapRound);
        GdipSetPenEndCap(p, LineCapRound);
        p
    };
    let (sf, w) = (s as f32, (s as f32 * 0.12).max(1.6));
    let (bx, by) = (cx as f32, cy as f32 + sf * 0.36); // the point the arcs radiate from
    for i in 0..3 {
        let r = sf * (0.30 + 0.25 * i as f32);
        let p = pen(if i < lit { on } else { off }, w);
        GdipDrawArc(g, p, bx - r, by - r, 2.0 * r, 2.0 * r, 225.0, 90.0);
        GdipDeletePen(p);
    }
    let mut br: *mut GpSolidFill = null_mut();
    GdipCreateSolidFill(argb(if lit > 0 { on } else { off }), &mut br);
    GdipFillEllipse(g, br as *mut GpBrush, bx - w * 0.9, by - w * 0.9, w * 1.8, w * 1.8);
    GdipDeleteBrush(br as *mut GpBrush);
    // the mark sits at the lower right, on a cut-out of the background so it stays readable over the arcs
    let (mx, my, mr) = (bx + sf * 0.42, by - sf * 0.08, sf * 0.26);
    if mark > 0 {
        let mut bg: *mut GpSolidFill = null_mut();
        GdipCreateSolidFill(argb(pal().bg), &mut bg);
        GdipFillEllipse(g, bg as *mut GpBrush, mx - mr, my - mr, 2.0 * mr, 2.0 * mr);
        GdipDeleteBrush(bg as *mut GpBrush);
        let c = if mark == 1 { on } else { WARN };
        let p = pen(c, (w * 0.8).max(1.4));
        let d = mr * 0.5;
        if mark == 1 {
            GdipDrawLine(g, p, mx - d, my - d, mx + d, my + d);
            GdipDrawLine(g, p, mx + d, my - d, mx - d, my + d);
        } else {
            GdipDrawLine(g, p, mx, my - d * 1.2, mx, my + d * 0.2);
            GdipDrawLine(g, p, mx, my + d * 0.95, mx, my + d * 1.0);
        }
        GdipDeletePen(p);
    }
    GdipDeleteGraphics(g);
}

/// Hover key of the tray chevron's turn.
const TF_KEY: i32 = -13;

/// A chevron of half-width `s` around (cx, cy), drawn with round line ends; `deg` 0 points up, 180 down.
unsafe fn chevron(dc: HDC, cx: i32, cy: i32, s: i32, deg: f32, c: u32) {
    let mut g: *mut GpGraphics = null_mut();
    if GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    let mut p: *mut GpPen = null_mut();
    GdipCreatePen1(0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255), (s as f32 * 0.32).max(1.4), UnitPixel, &mut p);
    GdipSetPenStartCap(p, LineCapRound);
    GdipSetPenEndCap(p, LineCapRound);
    let (sn, cs) = deg.to_radians().sin_cos();
    let pt = |x: f32, y: f32| (cx as f32 + x * cs - y * sn, cy as f32 + x * sn + y * cs);
    let (sf, h) = (s as f32, s as f32 * 0.5);
    let (a, b, d) = (pt(-sf, h), pt(0.0, -h), pt(sf, h));
    GdipDrawLine(g, p, a.0, a.1, b.0, b.1);
    GdipDrawLine(g, p, b.0, b.1, d.0, d.1);
    GdipDeletePen(p);
    GdipDeleteGraphics(g);
}

/// The network icon of the bar and the panels, for the current state.
unsafe fn net_icon(dc: HDC, cx: i32, cy: i32, s: i32, f_glyph: HFONT) {
    let (on, off) = (pal().text, mix(pal().dim, pal().bg, 0.45));
    match net() {
        Link::Wifi(q) => wifi_glyph(dc, cx, cy, s, arcs_lit(q), on, off, 0),
        Link::NoInternet(q) => wifi_glyph(dc, cx, cy, s, arcs_lit(q), mix(on, pal().bg, 0.3), off, 2),
        Link::Offline => wifi_glyph(dc, cx, cy, s, 0, on, mix(pal().dim, pal().bg, 0.2), 1),
        Link::Cable => {
            SelectObject(dc, f_glyph);
            text(dc, "\u{E839}", RECT { left: cx - s, top: cy - s, right: cx + s, bottom: cy + s }, on, DT_CENTER);
        }
    }
}

/// A minimized window that Windows left as a caption stub on the desktop (it sits at the bottom left with its restore /
/// maximize / close buttons) goes off screen, as explorer's taskbar would have done. Restoring it is unaffected.
unsafe fn hide_stub(w: HWND) {
    // Do not change a minimized window's monitor association when Explorer
    // manages the native desktop in a multi-monitor session.
    if GetSystemMetrics(SM_CMONITORS) > 1 { return; }
    let mut r: RECT = zeroed();
    if IsIconic(w) != 0 && GetWindowRect(w, &mut r) != 0 && r.left > -30000 {
        SetWindowPos(w, null_mut(), -32000, -32000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn refresh() {
    refresh_buttons();
    BTNS.with_borrow(|b| b.iter().flat_map(|b| &b.wins).for_each(|&w| unsafe { hide_stub(w) }));
    let n = TICK.get();
    if n % 4 == 0 { unsafe { monitors::reconcile(); } }
    TICK.set(n + 1);
    unsafe {
        let mut p: SYSTEM_POWER_STATUS = zeroed();
        let ok = GetSystemPowerStatus(&mut p) != 0 && p.BatteryFlag & 128 == 0 && p.BatteryLifePercent <= 100;
        BAT.set(if ok { (p.BatteryLifePercent as i32, p.ACLineStatus == 1) } else { (-1, false) });
        read_volume();
        let up = !find_other("Shell_TrayWnd").is_null();
        if EXPLORER_UP.swap(up, Relaxed) && !up {
            place(BAR.load(Relaxed) as HWND); // Explorer (started for Settings) is gone and took the reserved strip with it
            // icons that apps put into Explorer's (hidden) tray went with it: ask every app to register again, now with us.
            // The empty-tray check below misses this when some icons already reached the bar.
            if !monitors::secondary() { announce(); }
        }
        if !monitors::secondary() && TAPPS.with_borrow(|t| t.is_empty()) && n % 8 == 4 {
            announce(); // no icons yet (apps started before us, or explorer restarted): ask them to register again
        }
        if n % 6 == 0 {
            read_wifi();
        }
    }
    unsafe {
        // icons of apps that died without NIM_DELETE
        TAPPS.with_borrow_mut(|t| {
            t.retain(|x| {
                let alive = IsWindow(x.hwnd) != 0;
                if !alive {
                    DestroyIcon(x.icon);
                }
                alive
            })
        });
        // explorer re-raises its own Shell_TrayWnd now and then; ours must stay in front so apps keep finding it first
        if !HOST.get().is_null() { SetWindowPos(HOST.get(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE); }
    }
}

// ---------- layout / hit-testing ----------

struct Layout {
    x0: i32, // first slot: the search button; Start and the rest follow
    bw: i32,
    gap: i32,
    apps: (i32, i32),
    sys: (i32, i32),
    clock: (i32, i32),
}

#[derive(Clone, PartialEq, Eq)]
enum DragButton { Pin(Vec<u16>), Window(isize) }
struct ButtonDrag { button: DragButton, start_x: i32, start_y: i32, moved: bool }
thread_local! { static BUTTON_DRAG: RefCell<Option<ButtonDrag>> = const { RefCell::new(None) }; }

fn move_item<T>(items: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from >= items.len() || to >= items.len() || from == to { return false; }
    let item = items.remove(from);
    items.insert(to, item);
    true
}

fn button_key(index: i32) -> Option<DragButton> {
    if index < 1 { return None; }
    BTNS.with_borrow(|b| b.get(index as usize).and_then(key_for_button))
}

fn key_for_button(button: &Btn) -> Option<DragButton> {
    match button.pin {
        Some(i) => PINS.with_borrow(|pins| pins.get(i).map(|p| DragButton::Pin(p.lnk.clone()))),
        None => button.wins.first().map(|w| DragButton::Window(*w as isize)),
    }
}

fn save_button_order() {
    BUTTON_ORDER.with_borrow(|order| {
        let pins = order.iter().filter_map(|key| match key { DragButton::Pin(path) => Some(std::path::Path::new(&wstr_of(path)).file_name().unwrap_or_default().to_string_lossy().into_owned()), _ => None }).collect::<Vec<_>>().join("\n");
        let _ = std::fs::write(appdata_file("topbar-pin-order.txt"), pins);
    });
}

fn reorder_buttons(from: DragButton, to: DragButton) {
    let changed = BUTTON_ORDER.with_borrow_mut(|order| {
        if let (Some(from), Some(to)) = (order.iter().position(|x| *x == from), order.iter().position(|x| *x == to)) {
            move_item(order, from, to)
        } else {
            false
        }
    });
    if changed {
        let pins: Vec<Vec<u16>> = BUTTON_ORDER.with_borrow(|order| order.iter().filter_map(|key| match key { DragButton::Pin(path) => Some(path.clone()), _ => None }).collect());
        PINS.with_borrow_mut(|items| items.sort_by_key(|item| pins.iter().position(|p| *p == item.lnk).unwrap_or(usize::MAX)));
        refresh_buttons();
    }
}

unsafe fn drag_target(hwnd: HWND, x: i32, y: i32) -> Option<DragButton> {
    let mut rect: RECT = zeroed();
    GetClientRect(hwnd, &mut rect);
    let (axis, length) = if vert() { (y, rect.bottom) } else { (x, rect.right) };
    let layout = layout(length);
    let count = BTNS.with_borrow(|b| b.len()) as i32;
    drag_slot(axis, layout.x0, layout.bw, layout.gap, count, layout.apps.0).and_then(button_key)
}

fn drag_slot(axis: i32, x0: i32, bw: i32, gap: i32, count: i32, apps_left: i32) -> Option<i32> {
    if count <= 1 || bw <= 0 || gap < 0 || axis < x0 || axis >= apps_left { return None; }
    Some(((axis - x0 + gap / 2) / (bw + gap) - 1).clamp(1, count - 1))
}

fn layout(w: i32) -> Layout {
    let gap = sc(4);
    let clock = (w - sc(96), w - sc(6));
    let sys = (clock.0 - sc(4) - sc(150 + if BAT.get().0 >= 0 { 66 } else { 0 }), clock.0 - sc(4));
    let apps = (sys.0 - sc(24) * tray_count() as i32, sys.0);
    let (widget_width, widget_left) = unsafe { widget_geometry(apps.0) };
    // The widget can move freely: reserve its original slot, but do not shrink
    // the app buttons merely because it is dragged toward the left.
    let margin = (w - apps.0) + sc(8) + widget_width;
    let n = BTNS.with_borrow(|b| b.len()) as i32 + 1; // + the search slot
    let available = apps.0 - sc(GEAR_X.0 + GEAR_X.1 + 6) - widget_width - sc(16);
    let bw = button_width(available, n, gap, sc(16), sc(44 + [-6, 0, 8][i18n::style::bar_size() as usize % 3]));
    // centered on search + Start + pins only: opening an unpinned window adds a button on the right instead of shifting Start left
    let fixed = (PINS.with_borrow(|p| p.len()) as i32 + 2).min(n);
    // ...but never so far right that the windows' buttons run into the tray: then the whole row shifts left
    let right_limit = w - margin - (n * (bw + gap) - gap);
    let centered = (w - (fixed * (bw + gap) - gap)) / 2;
    let base = (if i18n::style::align_left() { 0 } else { centered }).min(right_limit).max(sc(GEAR_X.0 + GEAR_X.1 + 6));
    let x0 = row_origin(base, widget_left, widget_width, n * (bw + gap) - gap, apps.0, sc(8));
    Layout { x0, bw, gap, apps, sys, clock }
}

fn button_width(available: i32, count: i32, gap: i32, min: i32, max: i32) -> i32 {
    (((available + gap) / count.max(1)) - gap).clamp(min, max)
}

fn row_origin(base: i32, widget_left: i32, widget_width: i32, group_width: i32, apps_left: i32, spacing: i32) -> i32 {
    if widget_width <= 0 || widget_left >= apps_left - widget_width { return base; }
    let after_widget = widget_left + widget_width + spacing;
    if after_widget + group_width <= apps_left - spacing { base.max(after_widget) } else { base }
}

unsafe fn widget_geometry(apps_left: i32) -> (i32, i32) {
    if vert() || monitors::secondary() { return (0, apps_left); }
    let widget = FindWindowW(null(), wide("WinRustClaudeUsageWidget").as_ptr());
    if widget.is_null() { return (0, apps_left); }
    let (mut wr, mut br): (RECT, RECT) = (zeroed(), zeroed());
    let bar = BAR.load(Relaxed) as HWND;
    if GetWindowRect(widget, &mut wr) == 0 { return (300, apps_left - 300); }
    let width = (wr.right - wr.left).clamp(200, 300);
    let left = if IsWindowVisible(widget) != 0 && GetWindowRect(bar, &mut br) != 0 { wr.left - br.left } else { apps_left - width };
    (width, left.max(0))
}

unsafe fn place_widget_anchor(hwnd: HWND) {
    let anchor = WIDGET_ANCHOR.get();
    if anchor.is_null() { return; }
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    let l = layout(r.right);
    let apps_left = l.apps.0;
    let count = BTNS.with_borrow(|buttons| buttons.len()) as i32 + 1;
    let bounds = BUTTON_BOUNDS.get();
    if !bounds.is_null() {
        SetWindowPos(bounds, null_mut(), l.x0, 0, (count * (l.bw + l.gap) - l.gap).max(0), r.bottom, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    let width = widget_geometry(apps_left).0;
    let x = (apps_left - width).max(0);
    SetWindowPos(anchor, null_mut(), x, (r.bottom - 46) / 2, width, 46, SWP_NOZORDER | SWP_NOACTIVATE);
}

unsafe fn hit(hwnd: HWND, x: i32, y: i32) -> i32 {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    // a side bar runs the same layout along its height
    let (x, l) = if vert() { (y, layout(r.bottom)) } else { (x, layout(r.right)) };
    if x < sc(GEAR_X.0 + GEAR_X.1) {
        return GEAR;
    }
    if x >= l.clock.0 {
        return CLOCK;
    }
    if x >= l.sys.0 {
        let d = x - l.sys.0;
        return if d < sc(42) { LANG } else if d < sc(74) { WIFI_I } else if d < sc(106) { VOL_I } else { BAT_I };
    }
    if x >= l.apps.0 {
        return TAPP + (x - l.apps.0) / sc(24);
    }
    let n = BTNS.with_borrow(|b| b.len()) as i32 + 1;
    let (d, i) = (x - l.x0, (x - l.x0) / (l.bw + l.gap));
    if d < 0 || d % (l.bw + l.gap) >= l.bw || i >= n { NONE } else if i == 0 { SEARCH } else { i - 1 }
}

// ---------- animation ----------

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = (((a >> s) & 255) as f32, ((b >> s) & 255) as f32);
        (x + (y - x) * t) as u32
    };
    ch(0) | ch(8) << 8 | ch(16) << 16
}

fn ease(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

unsafe fn now_ms() -> u64 {
    GetTickCount64()
}

/// Eased 0..1 hover value of one element: glides toward `on` (1) / off (0) instead of jumping. Sets BUSY while it moves,
/// the painter then schedules another frame.
unsafe fn hv(key: i32, on: bool) -> f32 {
    let now = now_ms();
    let target = if on { 1.0 } else { 0.0 };
    let v = HV.with_borrow_mut(|m| {
        let e = m.entry(key).or_insert((0.0, now));
        let dt = now.saturating_sub(e.1).min(50) as f32; // a long pause must not make the first frame jump
        e.1 = now;
        e.0 = if e.0 < target { (e.0 + dt / 130.0).min(target) } else { (e.0 - dt / 180.0).max(target) };
        e.0
    });
    if v != target {
        BUSY.set(true);
    }
    ease(v)
}

/// Rounded highlight that fades in and out; `from` is the colour it sits on. A click also flashes it in the accent colour.
unsafe fn glow(dc: HDC, key: i32, on: bool, r: RECT, from: u32, to: u32, rad: i32) {
    let t = hv(key, on);
    let p = press_t(key);
    if t > 0.01 || p > 0.0 {
        fill(dc, r, mix(mix(from, to, t), pal().accent, 0.5 * p), rad);
    }
}

thread_local! {
    static PRESS: Cell<(i32, u64)> = const { Cell::new((i32::MIN, 0)) }; // last clicked element and when
    static SEEN: RefCell<HashMap<isize, u64>> = RefCell::new(HashMap::new()); // when each taskbar button first showed
}

/// Marks `key` as just clicked / dropped on: its highlight flashes and its icon squeezes for a moment.
unsafe fn press(key: i32) {
    PRESS.set((key, now_ms()));
}

/// 1.0 right after the click, easing to 0 over 320 ms (keeps the painter running meanwhile).
unsafe fn press_t(key: i32) -> f32 {
    let (k, t0) = PRESS.get();
    let t = now_ms().saturating_sub(t0) as f32 / 320.0;
    if k != key || t >= 1.0 {
        return 0.0;
    }
    BUSY.set(true);
    (1.0 - t) * (1.0 - t)
}

/// 0..1 over 260 ms after a taskbar button first appears: new windows pop in instead of snapping into place.
unsafe fn appear(key: isize) -> f32 {
    let now = now_ms();
    let t0 = SEEN.with_borrow_mut(|m| {
        if m.len() > 512 {
            m.clear(); // shortcut: closed windows are never pruned one by one; a clear only replays the pop-in
        }
        *m.entry(key).or_insert(now)
    });
    let t = now.saturating_sub(t0) as f32 / 260.0;
    if t >= 1.0 {
        return 1.0;
    }
    BUSY.set(true);
    ease(t)
}

/// How far the bar sits below its place: it rises in at start and drops out of the way (and back) when a fullscreen
/// window takes the screen.
fn bar_off() -> i32 {
    ((1.0 - ease(BAR_P.get())) * (bar_h() + dock_gap()) as f32) as i32
}

unsafe fn bar_anim(hwnd: HWND) {
    BAR_T.set(now_ms());
    SetTimer(hwnd, 5, 15, None);
}

unsafe fn bar_step(hwnd: HWND) {
    // hides for a fullscreen game or video, and with "auto-hide" on while the pointer is away (never otherwise: not over the desktop, not in any style)
    let target = if FULLSCREEN.load(Relaxed) || (monitors::autohide() && DESK_HIDE.load(Relaxed)) { 0.0 } else { 1.0 };
    let now = now_ms();
    let dt = now.saturating_sub(BAR_T.replace(now)).min(50) as f32;
    let p = BAR_P.get();
    let p = if p < target { (p + dt / 380.0).min(target) } else { (p - dt / 240.0).max(target) };
    BAR_P.set(p);
    if p > 0.0 && IsWindowVisible(hwnd) == 0 {
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    let (px, py) = bar_pos();
    // Sliding away must not put the topmost bar back over a fullscreen game.
    let z = if target == 0.0 { SWP_NOZORDER } else { 0 };
    SetWindowPos(hwnd, HWND_TOPMOST, px, py, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE | z);
    if target > 0.0 { keep_widget_above_bar(); }
    if p == target {
        KillTimer(hwnd, 5);
        if p == 0.0 {
            ShowWindow(hwnd, SW_HIDE); // not just moved away: a hidden bar cannot cover a game
        }
    }
}

/// True when the foreground window covers the whole primary monitor (game, F11 video, presentation).
/// A maximized window does not: the bar's reserved strip keeps it below the bar.
unsafe fn fullscreen_now(bar: HWND) -> bool {
    fullscreen_window(GetForegroundWindow(),bar)
}

/// Whether `window` is fullscreen content of `monitor`. A window that still has its title bar (a game in "borderless window"
/// mode such as Dota 2 keeps the caption style) counts only when it is sized exactly to the monitor: a framed window that
/// merely overhangs it is an ordinary one (#88). Maximized captioned windows are rejected before this is asked.
fn covers_bar_monitor(window:RECT,monitor:RECT,same_monitor:bool,caption:bool)->bool {
    if !same_monitor { return false; }
    if caption {
        // Some games cover the display with a one-pixel overscan; keep ordinary
        // framed windows with a full border out of fullscreen mode.
        return window.left <= monitor.left && window.top <= monitor.top && window.right >= monitor.right && window.bottom >= monitor.bottom
            && i64::from(monitor.left) - i64::from(window.left) <= 1
            && i64::from(monitor.top) - i64::from(window.top) <= 1
            && i64::from(window.right) - i64::from(monitor.right) <= 1
            && i64::from(window.bottom) - i64::from(monitor.bottom) <= 1;
    }
    window.left<=monitor.left && window.top<=monitor.top && window.right>=monitor.right && window.bottom>=monitor.bottom
}

unsafe fn fullscreen_window(fg:HWND,bar:HWND)->bool {
    if fg.is_null() || fg == bar || IsWindowVisible(fg) == 0 || IsIconic(fg) != 0 {
        return false;
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(fg, cls.as_mut_ptr(), 64).max(0) as usize;
    let class = String::from_utf16_lossy(&cls[..n]);
    if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "RustExplorer") {
        return false; // the desktop itself is full size (rs-shell's desktop is a rust-explorer window; a file manager is never "fullscreen")
    }
    // Maximized framed windows may cover the monitor when an appbar failed to
    // reserve space. Treat them as ordinary windows, not games or F11 mode.
    let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
    if !protected_game_class(&class) && ordinary_maximized(IsZoomed(fg) != 0, style) { return false; }
    let mut r: RECT = zeroed();
    if GetWindowRect(fg, &mut r)==0{return false;}
    let caption=style&WS_CAPTION==WS_CAPTION;
    if IsZoomed(fg)!=0 && caption{return false;}
    let monitor=MonitorFromWindow(fg,MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut mi)==0{return false;}
    let m = mi.rcMonitor;
    let same=monitor==MonitorFromWindow(bar,MONITOR_DEFAULTTONEAREST);
    // The window rect first: it is what a game sets with SetWindowPos. The visible frame (without the invisible resize
    // borders DWM leaves out) second, for windows that overhang their own border.
    if covers_bar_monitor(r,m,same,caption){return true;}
    let mut frame:RECT=zeroed();
    DwmGetWindowAttribute(fg,DWMWA_EXTENDED_FRAME_BOUNDS as u32,&mut frame as *mut _ as _,size_of::<RECT>()as u32)>=0
        && frame.right>frame.left && frame.bottom>frame.top && covers_bar_monitor(frame,m,same,caption)
}

fn protected_game_class(class: &str) -> bool { class == "RiotWindowClass" }
fn protected_candidate(riot: bool, exclusive_d3d: bool, framed_maximized: bool) -> bool {
    riot || (exclusive_d3d && !framed_maximized)
}

unsafe fn foreground_protected_game() -> bool {
    let mut state: QUERY_USER_NOTIFICATION_STATE = 0;
    let exclusive_d3d = SHQueryUserNotificationState(&mut state) >= 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN;
    let fg = GetForegroundWindow();
    if fg.is_null() || IsIconic(fg) != 0 || IsWindowVisible(fg) == 0 { return false; }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(fg, cls.as_mut_ptr(), cls.len() as i32).max(0) as usize;
    let riot = protected_game_class(&String::from_utf16_lossy(&cls[..n]));
    if !protected_candidate(riot, exclusive_d3d, ordinary_maximized(IsZoomed(fg) != 0, GetWindowLongPtrW(fg, GWL_STYLE) as u32)) { return false; }
    let mut rect: RECT = zeroed();
    let mut info: MONITORINFO = zeroed();
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if GetWindowRect(fg, &mut rect) == 0 || GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut info) == 0 { return false; }
    let m = info.rcMonitor;
    rect.left <= m.left && rect.top <= m.top && rect.right >= m.right && rect.bottom >= m.bottom
}

fn ordinary_maximized(maximized: bool, style: u32) -> bool {
    maximized && (style & (WS_CAPTION | WS_THICKFRAME)) != 0
}

/// True when no app window is on screen (none open, or all minimized: Win+D): the user is looking at the desktop.
unsafe fn desktop_now() -> bool {
    BTNS.with_borrow(|b| b.iter().flat_map(|b| &b.wins).all(|&w| IsIconic(w) != 0))
}

unsafe fn fs_update(hwnd: HWND) {
    // Fullscreen video/games own their monitor even with ordinary auto-hide off.
    // Maximized windows still leave the bar's reserved strip visible.
    let fs = fullscreen_now(hwnd);
    let protect_game = foreground_protected_game() && MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST) == MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // desktop in front: the bar leaves 2 s after the pointer does and comes back at the bottom edge (an open flyout keeps it)
    let now = now_ms();
    let b = monitors::bounds();
    let sh = b.bottom;
    let sw = b.right;
    let over = b.contains(pt.x, pt.y) && if vert() {
        if i18n::style::side() == i18n::style::Side::Left { pt.x <= b.left || (pt.x < b.left + bar_h() && BAR_P.get() > 0.0) } else { pt.x >= sw - 1 || (pt.x >= sw - bar_h() && BAR_P.get() > 0.0) }
    } else if at_top() { pt.y <= b.top || (pt.y < b.top + bar_h() && BAR_P.get() > 0.0) } else { pt.y >= sh - 1 || (pt.y >= sh - bar_h() - dock_gap() && BAR_P.get() > 0.0) };
    if fs || !(monitors::autohide() || desktop_now() || dock_covered()) || fly::any_open() || previews::is_open() || over {
        DESK_T.set(now);
    }
    let desk = !fs && now.saturating_sub(DESK_T.get()) >= 2000;
    if DESK_HIDE.swap(desk, Relaxed) != desk {
        bar_anim(hwnd);
    }
    let hide_fullscreen = protect_game || (fs && !over && !fly::any_open());
    if protect_game {
        KillTimer(hwnd, 5);
        BAR_P.set(0.0);
        if IsWindowVisible(hwnd) != 0 { ShowWindow(hwnd, SW_HIDE); }
    }
    if FULLSCREEN.swap(hide_fullscreen, Relaxed) != hide_fullscreen {
        if hide_fullscreen {
            fly::close_now();
            previews::close();
            hide_tip(hwnd);
        }
        if protect_game {
            KillTimer(hwnd, 5);
            BAR_P.set(0.0);
            ShowWindow(hwnd, SW_HIDE);
        } else { bar_anim(hwnd); }
    }
}

/// The dock is in the way of the window in front (one dragged down under it): it hides like over the
/// desktop and comes back when the pointer touches the bottom edge.
unsafe fn dock_covered() -> bool {
    if !dock() {
        return false;
    }
    let fg = GetForegroundWindow();
    // a maximized window never hides the dock (it could stay gone until the window was restored)
    if fg.is_null() || IsIconic(fg) != 0 || IsZoomed(fg) != 0 || fg == BAR.load(Relaxed) as HWND || fly::any_open() {
        return false;
    }
    let mut r: RECT = zeroed();
    GetWindowRect(fg, &mut r);
    let (x, w) = bar_x_w();
    let top = bar_top();
    r.bottom > top && r.right > x && r.left < x + w
}

/// SetForegroundWindow that also works when the request comes from a keyboard hook (we have not "received input" then):
/// attaching to the foreground thread's input queue lifts the restriction for the moment.
unsafe fn force_fg(hw: HWND) {
    // a mouse click on the bar gives us the right to take the foreground: attaching to another thread's input queue while its
    // button is still down hands the activation back to that window on button-up, and the just-opened flyout closed at once
    if SetForegroundWindow(hw) != 0 && GetForegroundWindow() == hw {
        SetFocus(hw);
        return;
    }
    let me = GetCurrentThreadId();
    let ft = GetWindowThreadProcessId(GetForegroundWindow(), null_mut());
    let attach = ft != 0 && ft != me && AttachThreadInput(me, ft, 1) != 0;
    SetForegroundWindow(hw);
    if attach {
        AttachThreadInput(me, ft, 0);
    }
    SetFocus(hw); // detaching drops our thread's keyboard focus; without it the Start search box gets no typing
}

/// The Windows "Run" box. `rundll32 shell32.dll,#61` cannot do it: ordinal 61 is RunFileDlg(hwnd, icon, dir, title,
/// prompt, flags) and rundll32 passes other arguments. Its own thread: the box runs a modal loop until closed.
fn run_dialog() {
    std::thread::spawn(|| unsafe {
        let sh = LoadLibraryW(wide("shell32.dll").as_ptr());
        if let Some(f) = GetProcAddress(sh, 61 as *const u8) {
            type RunFileDlg = unsafe extern "system" fn(HWND, HICON, *const u16, *const u16, *const u16, u32);
            std::mem::transmute::<_, RunFileDlg>(f)(null_mut(), null_mut(), null(), null(), null(), 0);
        }
    });
}

/// Win+R and the Start menu's "Run": rs-launcher's own Run mode when it runs (history, folder completion, the WinRust
/// look), else the Windows box.
unsafe fn run_box() {
    let mut h: HWND = null_mut();
    EnumWindows(Some(find_launcher), &mut h as *mut _ as LPARAM);
    if h.is_null() {
        return run_dialog();
    }
    let mut pid = 0;
    GetWindowThreadProcessId(h, &mut pid);
    AllowSetForegroundWindow(pid); // the card must take the keyboard, or the typing goes to the window below
    PostMessageW(h, WM_HOTKEY, 2, 0); // id 2: Run mode (1 is its Alt+Space)
}

/// Win key on its own opens our Start. Runs on its own thread so a busy bar can never stall the system keyboard.
unsafe extern "system" fn kb_hook(n: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    kbhook::timed(n, w, l, kb_hook_inner)
}

unsafe fn kb_hook_inner(n: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if n >= 0 {
        let k = &*(l as *const KBDLLHOOKSTRUCT);
        let down0 = w == WM_KEYDOWN as usize || w == WM_SYSKEYDOWN as usize;
        // without explorer nobody handles the volume keys, and Surface's power + volume-up arrives as an injected Win+PrtSc
        // (the injected events are skipped below, so these two are taken before that check)
        if !EXPLORER_UP.load(Relaxed) {
            let vol = [(VK_VOLUME_UP, 0), (VK_VOLUME_DOWN, 1), (VK_VOLUME_MUTE, 2)].into_iter().find(|&(vk, _)| k.vkCode == vk as u32);
            if let Some((_, v)) = vol {
                if down0 {
                    PostMessageW(BAR.load(Relaxed) as HWND, VOLKEY, v, 0);
                }
                return 1;
            }
            if k.vkCode == VK_SNAPSHOT as u32 && k.flags & LLKHF_INJECTED != 0 {
                if down0 {
                    PostMessageW(BAR.load(Relaxed) as HWND, SNIP, 1, 0);
                }
                return 1;
            }
        }
        if k.flags & LLKHF_INJECTED == 0 {
            // Win+Shift+S is our own region clipper (also under Explorer); without explorer nobody opens the screen
            // capture either: PrtSc (when Windows is set to snip with it; otherwise it copies the screen by itself) does it here
            let held = |vk: u16| GetAsyncKeyState(vk as i32) < 0;
            let snip_key = !EXPLORER_UP.load(Relaxed) && k.vkCode == VK_SNAPSHOT as u32;
            let win_shift_s = k.vkCode == b'S' as u32 && down0 && (held(VK_LWIN) || held(VK_RWIN)) && held(VK_SHIFT);
            if snip_key || win_shift_s {
                if down0 {
                    WIN_ALONE.store(false, Relaxed);
                    if win_shift_s {
                        // a key between Win down and up, so Windows does not open its Start menu on the release
                        keybd_event(0xE8, 0, 0, 0);
                        keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                    }
                    PostMessageW(BAR.load(Relaxed) as HWND, SNIP, snip_key as usize, 0); // wp 1: PrtSc, 0: Win+Shift+S
                }
                return 1;
            }
            // Win+1..9: the n-th app button of the bar (Windows 11 taskbar behaviour)
            if (0x31..=0x39).contains(&k.vkCode) && (held(VK_LWIN) || held(VK_RWIN)) && !held(VK_CONTROL) && !held(VK_MENU) && !held(VK_SHIFT) {
                if down0 {
                    WIN_ALONE.store(false, Relaxed);
                    keybd_event(0xE8, 0, 0, 0); // a key between Win down and up: no Start menu on release
                    keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                    PostMessageW(BAR.load(Relaxed) as HWND, WIN_NUM, k.vkCode as usize - 0x31, 0);
                }
                return 1;
            }
            // Win+Space / Win+Shift+Space: without explorer nobody switches the keyboard layout (Alt+Shift still works, the
            // system handles that one itself)
            if !EXPLORER_UP.load(Relaxed) && k.vkCode == VK_SPACE as u32 && (held(VK_LWIN) || held(VK_RWIN)) && !held(VK_CONTROL) && !held(VK_MENU) {
                if down0 {
                    WIN_ALONE.store(false, Relaxed);
                    keybd_event(0xE8, 0, 0, 0); // a key between Win down and up: no Start menu on release
                    keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                    PostMessageW(BAR.load(Relaxed) as HWND, NEXT_LANG, held(VK_SHIFT) as usize, 0);
                }
                return 1;
            }
            // Win+X: our power-user menu (the one Start's right click opens); Explorer's needs its own taskbar, which is hidden
            if k.vkCode == b'X' as u32 && (held(VK_LWIN) || held(VK_RWIN)) && !held(VK_CONTROL) && !held(VK_MENU) && !held(VK_SHIFT) {
                if down0 {
                    WIN_ALONE.store(false, Relaxed);
                    keybd_event(0xE8, 0, 0, 0); // a key between Win down and up: no Start menu on release
                    keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                    PostMessageW(BAR.load(Relaxed) as HWND, WIN_X, 0, 0);
                }
                return 1;
            }
            // Win+R: always our Run box, also while Explorer runs (lent to Settings, or not replaced): its own box is the plain one
            if k.vkCode == b'R' as u32 && (held(VK_LWIN) || held(VK_RWIN)) && !held(VK_CONTROL) && !held(VK_MENU) && !held(VK_SHIFT) {
                if down0 {
                    WIN_ALONE.store(false, Relaxed);
                    keybd_event(0xE8, 0, 0, 0); // a key between Win down and up: no Start menu on release
                    keybd_event(0xE8, 0, KEYEVENTF_KEYUP, 0);
                    run_box();
                }
                return 1;
            }
            let down = w == WM_KEYDOWN as usize || w == WM_SYSKEYDOWN as usize;
            let bar = BAR.load(Relaxed) as HWND;
            // Alt+Tab: our own switcher. Without explorer Windows only flips to the next window blindly, and a fullscreen
            // game often takes the focus straight back.
            if k.vkCode == VK_TAB as u32 && k.flags & LLKHF_ALTDOWN != 0 && GetAsyncKeyState(VK_CONTROL as i32) >= 0 {
                if down {
                    SWITCHING.store(true, Relaxed);
                    PostMessageW(bar, ALT_TAB, (GetAsyncKeyState(VK_SHIFT as i32) < 0) as usize, 0);
                }
                return 1;
            }
            if SWITCHING.load(Relaxed) {
                if k.vkCode == VK_ESCAPE as u32 && down {
                    SWITCHING.store(false, Relaxed);
                    PostMessageW(bar, ALT_UP, 1, 0);
                    return 1;
                }
                if matches!(k.vkCode as u16, VK_LMENU | VK_RMENU | VK_MENU) && !down {
                    SWITCHING.store(false, Relaxed);
                    keys(&[0xE8]); // the target app must not take the lone Alt release as "open the menu bar"
                    PostMessageW(bar, ALT_UP, 0, 0);
                }
            }
            if k.vkCode == VK_LWIN as u32 || k.vkCode == VK_RWIN as u32 {
                if down {
                    WIN_ALONE.store(true, Relaxed);
                } else if WIN_ALONE.swap(false, Relaxed) {
                    keys(&[0xE8]); // an unassigned key between press and release: Windows no longer opens its own Start
                    PostMessageW(BAR.load(Relaxed) as HWND, WIN_START, 0, 0);
                }
            } else if down {
                WIN_ALONE.store(false, Relaxed); // Win+something else: a shortcut, not a Start press
            }
        }
    }
    CallNextHookEx(null_mut(), n, w, l)
}

// ---------- drawing ----------

/// Fills `r` (right / bottom exclusive) in colour `c`; `rad` > 0 rounds the corners (rad = corner diameter), anti-aliased
/// through GDI+. Plain GDI for square boxes and when GDI+ is not available.
unsafe fn fill(dc: HDC, r: RECT, c: u32, rad: i32) {
    let rad = if style().square() { 0 } else { rad };
    let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let mut g: *mut GpGraphics = null_mut();
    if rad <= 0 || GdipCreateFromHDC(dc, &mut g) != 0 || g.is_null() {
        let b = CreateSolidBrush(c);
        if rad <= 0 {
            FillRect(dc, &r, b);
        } else {
            let (ob, op) = (SelectObject(dc, b), SelectObject(dc, GetStockObject(NULL_PEN)));
            RoundRect(dc, r.left, r.top, r.right + 1, r.bottom + 1, rad, rad);
            SelectObject(dc, ob);
            SelectObject(dc, op);
        }
        DeleteObject(b);
        return;
    }
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetPixelOffsetMode(g, PixelOffsetModeHalf); // pixel i spans [i, i+1): straight edges stay crisp
    let (x, y, d) = (r.left as f32, r.top as f32, (rad as f32).min(w).min(h));
    let mut path: *mut GpPath = null_mut();
    GdipCreatePath(FillModeAlternate, &mut path);
    GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    GdipClosePathFigure(path);
    let mut br: *mut GpSolidFill = null_mut();
    GdipCreateSolidFill(0xFF00_0000 | (c & 255) << 16 | (c & 0xFF00) | (c >> 16 & 255), &mut br); // COLORREF -> ARGB
    GdipFillPath(g, br as *mut GpBrush, path);
    GdipDeleteBrush(br as *mut GpBrush);
    GdipDeletePath(path);
    GdipDeleteGraphics(g);
}

unsafe fn text(dc: HDC, s: &str, mut r: RECT, c: u32, flags: u32) {
    SetTextColor(dc, c);
    let w = wide(s);
    DrawTextW(dc, w.as_ptr(), -1, &mut r, flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS);
}

unsafe fn icon_of(h: HWND) -> HICON {
    for which in [1usize, 2] {
        // ICON_BIG, ICON_SMALL2
        let mut r = 0usize;
        SendMessageTimeoutW(h, WM_GETICON, which, 0, SMTO_ABORTIFHUNG, 40, &mut r);
        if r != 0 {
            return r as HICON;
        }
    }
    let c = GetClassLongPtrW(h, GCLP_HICON);
    (if c != 0 { c } else { GetClassLongPtrW(h, GCLP_HICONSM) }) as HICON
}

/// The app window the user is typing in: the foreground window, or, while our own bar / panel / menu holds the
/// foreground (after a right click, a closed Start...), the last app window that had it.
unsafe fn app_window() -> HWND {
    let fg = GetForegroundWindow();
    let mut pid = 0u32;
    GetWindowThreadProcessId(fg, &mut pid);
    if !fg.is_null() && pid != std::process::id() {
        APP_FG.set(fg);
        return fg;
    }
    let last = APP_FG.get();
    if IsWindow(last) != 0 { last } else { fg }
}

/// PrtSc without explorer: the whole desktop (all monitors) to the clipboard and to Pictures\Screenshots\<date time>.png.
/// The system's own capture overlay (ms-screenclip:) does not come up without explorer as the shell. Returns the file name.
/// `topbar --shot` does the same from a command line.
unsafe fn screenshot() -> Option<String> {
    let (x, y, w, h) = (GetSystemMetrics(76), GetSystemMetrics(77), GetSystemMetrics(78), GetSystemMetrics(79)); // virtual screen
    if w <= 0 || h <= 0 {
        return None;
    }
    let (scr, mem) = (GetDC(null_mut()), CreateCompatibleDC(GetDC(null_mut())));
    let bmp = CreateCompatibleBitmap(scr, w, h);
    let old = SelectObject(mem, bmp);
    BitBlt(mem, 0, 0, w, h, scr, x, y, SRCCOPY | 0x4000_0000); // CAPTUREBLT: layered windows (the wallpaper, overlays) too
    SelectObject(mem, old);
    DeleteDC(mem);
    ReleaseDC(null_mut(), scr);
    save_bitmap(bmp)
}

/// Saves a screen bitmap as Pictures\Screenshots\Screenshot <date time>.png and puts it on the clipboard (which then owns it).
/// Returns the file name when either worked.
unsafe fn save_bitmap(bmp: HBITMAP) -> Option<String> {
    use windows_sys::Win32::{
        Graphics::GdiPlus::{GdipCreateBitmapFromHBITMAP, GdipDisposeImage, GdipSaveImageToFile, GpBitmap, GpImage},
        System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
    };
    let mut t: SYSTEMTIME = zeroed();
    GetLocalTime(&mut t);
    let name = format!("Screenshot {:04}-{:02}-{:02} {:02}-{:02}-{:02}.png", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    let dir = PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join(r"Pictures\Screenshots");
    let _ = std::fs::create_dir_all(&dir);
    let mut gb: *mut GpBitmap = null_mut();
    let mut saved = false;
    if GdipCreateBitmapFromHBITMAP(bmp, null_mut(), &mut gb) == 0 && !gb.is_null() {
        let png = windows_sys::core::GUID { data1: 0x557c_f406, data2: 0x1a04, data3: 0x11d3, data4: [0x9a, 0x73, 0x00, 0x00, 0xf8, 0x1e, 0xf3, 0x2e] }; // PNG encoder
        saved = GdipSaveImageToFile(gb as *mut GpImage, wide(&dir.join(&name).to_string_lossy()).as_ptr(), &png, null()) == 0;
        GdipDisposeImage(gb as *mut GpImage);
    }
    let mut clip = false;
    if OpenClipboard(null_mut()) != 0 {
        EmptyClipboard();
        clip = !SetClipboardData(2, bmp as _).is_null(); // CF_BITMAP: the clipboard owns the bitmap from here on
        CloseClipboard();
    }
    if !clip {
        DeleteObject(bmp);
    }
    (saved || clip).then_some(name)
}

/// The clipper saved a region (its file name is left in `clip::DONE`): say so above the bar for a moment.
unsafe fn clip_notice(bar: HWND) {
    let name = clip::DONE.lock().ok().and_then(|mut d| d.take()).unwrap_or_default();
    KillTimer(bar, 2);
    show_tip(ptf!("Фрагмент сохранён: {name}\nи скопирован в буфер обмена", "Snip saved: {name}\nand copied to the clipboard", "Recorte salvo: {name}\ne copiei para a área de transferência"), monitors::bounds().width() / 2);
    SetTimer(bar, 6, 2500, None);
}

/// PrtSc pressed: take the screenshot, then say so above the bar for a moment.
unsafe fn screenshot_notice(bar: HWND) {
    let msg = match screenshot() {
        Some(n) => ptf!("Скриншот сохранён: {n}\nи скопирован в буфер обмена", "Screenshot saved: {n}\nand copied to the clipboard", "Captura de tela salva: {n}\ne copiei para a área de transferência"),
        None => pt!("Не удалось сделать скриншот", "Could not take a screenshot", "Não foi possível fazer uma captura de tela").to_string(),
    };
    KillTimer(bar, 2);
    show_tip(msg, monitors::bounds().width() / 2);
    SetTimer(bar, 6, 2500, None); // timer 6 hides the tip
}

/// Next keyboard layout for the app window. Posted to its focused control (that is where Chrome, Office... look for it);
/// timer 7 checks it took and otherwise presses Win+Space, the system switcher (games, terminals ignore the message).
/// The installed keyboard layouts and the one the app in front uses.
unsafe fn layouts() -> (Vec<HKL>, HKL) {
    let mut l: [HKL; 32] = [null_mut(); 32];
    let n = GetKeyboardLayoutList(32, l.as_mut_ptr()).clamp(0, 32) as usize;
    (l[..n].to_vec(), GetKeyboardLayout(GetWindowThreadProcessId(app_window(), null_mut())))
}

/// A layout's language as Windows names it in the user's language ("Русский (Россия)"), and its short code ("RUS").
unsafe fn layout_names(k: HKL) -> (String, String) {
    let id = k as usize as u32 & 0xffff;
    let get = |what: u32| {
        let mut b = [0u16; 96];
        let n = GetLocaleInfoW(id, what, b.as_mut_ptr(), 96).max(1) as usize - 1;
        String::from_utf16_lossy(&b[..n])
    };
    let short = get(3).to_uppercase(); // LOCALE_SABBREVLANGNAME
    (get(2), if short == "ENU" { "ENG".into() } else { short }) // LOCALE_SLOCALIZEDDISPLAYNAME
}

/// The input language picker above the language button.
unsafe fn lang_menu(bar: HWND) {
    let (list, cur) = layouts();
    let mut items: Vec<fly::MItem> = list.iter().map(|&k| {
        let (name, short) = layout_names(k);
        fly::MItem::new(name).on(k == cur).hint(Box::leak(short.into_boxed_str())) // a handful of short strings, kept for the bar's lifetime
    }).collect();
    items.push(fly::MItem::new(pt!("Языковые параметры", "Language settings", "Configurações de idioma")).sep());
    let head = (null_mut(), "\u{E775}", pt!("Язык ввода", "Input language", "Idioma de entrada").to_string(), pt!("Win+Пробел — следующий", "Win+Space — next one", "Win + Espaço – próximo").to_string());
    fly::menu(tip_cx(&bar_layout(bar), LANG), Some(head), items, move |i| match list.get(i) {
        Some(&k) => set_lang(bar, k),
        None => open(&wide("ms-settings:regionlanguage")),
    });
}

/// The next layout (or the previous one with `back`, Win+Shift+Space) for the app in front.
unsafe fn next_lang(bar: HWND, back: bool) {
    let mut pid = 0u32;
    GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
    let own = pid == std::process::id();
    let (l, cur) = if own { (layouts().0, GetKeyboardLayout(0)) } else { layouts() };
    if l.len() < 2 { return; }
    let i = l.iter().position(|&k| k == cur);
    let n = l.len();
    let next = l[match (i, back) { (Some(i), false) => (i + 1) % n, (Some(i), true) => (i + n - 1) % n, (None, _) => 0 }];
    if own { ActivateKeyboardLayout(next, 0); InvalidateRect(bar, null(), 0); }
    else { set_lang(bar, next); }
}

/// Asks the app in front to switch to layout `next` (the bar's own thread cannot change another app's language).
unsafe fn set_lang(bar: HWND, next: HKL) {
    let w = app_window();
    let tid = GetWindowThreadProcessId(w, null_mut());
    let cur = GetKeyboardLayout(tid);
    let mut gi: GUITHREADINFO = zeroed();
    gi.cbSize = size_of::<GUITHREADINFO>() as u32;
    let target = if GetGUIThreadInfo(tid, &mut gi) != 0 && !gi.hwndFocus.is_null() { gi.hwndFocus } else { w };
    PostMessageW(target, WM_INPUTLANGCHANGEREQUEST, 0, next as isize);
    LANG_TRY.set((tid, cur as usize, next as usize));
    SetTimer(bar, 7, 250, None);
}

unsafe fn lang_name() -> String {
    let tid = GetWindowThreadProcessId(app_window(), null_mut());
    let id = GetKeyboardLayout(tid) as usize as u32 & 0xffff;
    let mut b = [0u16; 16];
    let n = GetLocaleInfoW(id, 3, b.as_mut_ptr(), 16).max(1) as usize - 1; // LOCALE_SABBREVLANGNAME
    let s = String::from_utf16_lossy(&b[..n]).to_uppercase();
    if s == "ENU" { "ENG".into() } else { s }
}

thread_local! {
    static SIG: Cell<(u64, u32)> = const { Cell::new((0, 0)) }; // (hash of the last painted state, ticks since the last repaint)
}

/// Hash of everything the bar paints from polled state.
unsafe fn view_sig() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    BTNS.with_borrow(|b| b.iter().for_each(|b| (b.pin, b.icon as usize, b.wins.iter().map(|&w| (w as usize, IsIconic(w))).collect::<Vec<_>>()).hash(&mut h)));
    (GetForegroundWindow() as usize, BAT.get(), VOL.get(), WIFI.get(), INET.get(), EXPLORER_UP.load(Relaxed), clock_texts(), lang_name()).hash(&mut h);
    TAPPS.with_borrow(|t| t.iter().for_each(|x| (x.hwnd as usize, x.uid, x.icon as usize, x.hidden, &x.tip).hash(&mut h)));
    h.finish()
}

unsafe fn clock_texts() -> (String, String) {
    let mut t: SYSTEMTIME = zeroed();
    GetLocalTime(&mut t);
    let (mut a, mut b) = ([0u16; 40], [0u16; 40]);
    let n = GetTimeFormatW(0x0400, 2, &t, null(), a.as_mut_ptr(), 40).max(1) as usize - 1; // LOCALE_USER_DEFAULT, TIME_NOSECONDS
    let m = GetDateFormatW(0x0400, 1, &t, null(), b.as_mut_ptr(), 40).max(1) as usize - 1; // DATE_SHORTDATE
    (String::from_utf16_lossy(&a[..n]), String::from_utf16_lossy(&b[..m]))
}

/// The side bar: the same layout as the bottom one, run along the height (top to bottom: gear, search, Start, pins and windows,
/// tray, system, clock), icons only.
unsafe fn paint_vert(dc: HDC, cr: RECT, fonts: [HFONT; 4]) {
    let [f_txt, f_small, f_glyph, f_bold] = fonts;
    let l = layout(cr.bottom);
    let fg = GetForegroundWindow();
    let (lft, rgt) = (sc(6), cr.right - sc(6));
    let cx = (lft + rgt) / 2;
    let left = i18n::style::side() == i18n::style::Side::Left;
    let hot = HOT.get();
    let active_bg = mix(pal().active, pal().accent, 0.12);
    let cell = |y: i32, len: i32| RECT { left: lft, top: y, right: rgt, bottom: y + len };
    let dim = mix(pal().dim, pal().text, 0.5);

    let gr = cell(sc(GEAR_X.0), sc(GEAR_X.1));
    glow(dc, GEAR, hot == GEAR, gr, pal().bg, pal().hover, sc(8));
    SelectObject(dc, f_glyph);
    text(dc, "\u{E713}", gr, if hot == GEAR { pal().text } else { dim }, DT_CENTER);

    let sb = cell(l.x0, l.bw);
    glow(dc, SEARCH, hot == SEARCH, sb, pal().bg, pal().hover, sc(8));
    text(dc, "\u{E721}", sb, if hot == SEARCH { pal().text } else { dim }, DT_CENTER);

    BTNS.with_borrow(|btns| {
        for (i, b) in btns.iter().enumerate() {
            let y = l.x0 + (i as i32 + 1) * (l.bw + l.gap);
            let r = cell(y, l.bw);
            let mid = y + l.bw / 2;
            let act = b.wins.contains(&fg);
            let (th, ta, tp) = (hv(i as i32, hot == i as i32), hv(2000 + i as i32, act), press_t(i as i32));
            let attention = ATTENTION.with_borrow(|a| b.wins.iter().any(|w| a.contains(&(*w as isize)))) && !act;
            if attention { fill(dc, r, mix(pal().bg, rgb(255, 146, 47), 0.50), sc(8)); }
            else if th > 0.01 || ta > 0.01 || tp > 0.0 {
                fill(dc, r, mix(mix(mix(pal().bg, pal().hover, th), active_bg, ta), pal().accent, 0.5 * tp), sc(8));
            }
            if i == 0 {
                let t = ((sc(8) as f32) * (1.0 + 0.12 * th) * (1.0 - 0.2 * tp)) as i32;
                let g = sc(1).max(1);
                let tint = [mix(pal().accent, pal().text, 0.35), mix(pal().accent, pal().text, 0.15), mix(pal().accent, pal().text, 0.15), pal().accent];
                for (k, (dx, dy)) in [(-1, -1), (0, -1), (-1, 0), (0, 0)].into_iter().enumerate() {
                    let (px, py) = (cx + if dx < 0 { -t - g } else { g }, mid + if dy < 0 { -t - g } else { g });
                    fill(dc, RECT { left: px, top: py, right: px + t, bottom: py + t }, tint[k], sc(3));
                }
                continue;
            }
            let ic = match b.pin {
                Some(p) => PINS.with_borrow(|pins| pins.get(p).map_or(null_mut(), |p| p.icon)),
                None => b.icon,
            };
            let key = b.pin.map(|p| -(p as isize) - 1).or_else(|| b.wins.first().map(|&w| w as isize)).unwrap_or(0);
            let isz = (icon_px().min(l.bw - sc(6)) as f32 * (1.0 - 0.18 * tp) * (0.55 + 0.45 * appear(key))) as i32;
            if !ic.is_null() {
                DrawIconEx(dc, cx - isz / 2, mid - isz / 2, ic, isz, isz, 0, null_mut(), DI_NORMAL);
            }
            if !b.wins.is_empty() {
                // the running-app pill stands on the edge facing the screen's border
                let min = b.wins.iter().all(|&w| IsIconic(w) != 0);
                let pl = sc(6) + (sc(12) as f32 * ta) as i32;
                let col = if act { pal().accent } else if min { mix(pal().dim, pal().bg, 0.45) } else { pal().dim };
                let px = if left { sc(1) } else { cr.right - sc(4) };
                fill(dc, RECT { left: px, top: mid - pl / 2, right: px + sc(3), bottom: mid + pl / 2 }, col, sc(3));
            }
        }
    });

    fill(dc, RECT { left: cx - sc(9), top: l.apps.0 - sc(5), right: cx + sc(9), bottom: l.apps.0 - sc(5) + 1 }, pal().line, 0);

    if !monitors::secondary() {
    glow(dc, TAPP, hot == TAPP, cell(l.apps.0, sc(24)), pal().bg, pal().hover, sc(8));
    let turn = ease(hv(TF_KEY, IsWindowVisible(TRAYFLY.get()) != 0));
    chevron(dc, cx, l.apps.0 + sc(12), sc(5), if left { 90.0 } else { 270.0 } + 180.0 * turn, mix(pal().text, pal().accent, turn));
    }
    SelectObject(dc, f_txt);
    let bar = bar_idx();
    TAPPS.with_borrow(|t| {
        for (k, &ix) in bar.iter().enumerate() {
            let (i, ti) = (k + 1, &t[ix]);
            let y = l.apps.0 + i as i32 * sc(24);
            glow(dc, TAPP + i as i32, hot == TAPP + i as i32, cell(y, sc(24)), pal().bg, pal().hover, sc(8));
            if !ti.icon.is_null() {
                DrawIconEx(dc, cx - sc(8), y + sc(4), ti.icon, sc(16), sc(16), 0, null_mut(), DI_NORMAL);
            }
        }
    });

    glow(dc, LANG, hot == LANG, cell(l.sys.0, sc(42)), pal().bg, pal().hover, sc(8));
    let grp = cell(l.sys.0 + sc(44), l.sys.1 - l.sys.0 - sc(44));
    let (tg, pg) = (hv(SYS_GRP, matches!(hot, WIFI_I | VOL_I | BAT_I) || fly::is_open(fly::Kind::Quick)), press_t(WIFI_I).max(press_t(VOL_I)).max(press_t(BAT_I)));
    if tg > 0.01 || pg > 0.0 {
        fill(dc, grp, mix(mix(pal().bg, pal().hover, tg), pal().accent, 0.5 * pg), sc(8));
    }
    text(dc, &lang_name(), cell(l.sys.0, sc(42)), pal().text, DT_CENTER);
    net_icon(dc, cx, l.sys.0 + sc(58), sc(17), f_glyph);
    SelectObject(dc, f_glyph);
    let (vol, muted) = VOL.get();
    let vg = if muted || vol == 0 { "\u{E74F}" } else if vol < 34 { "\u{E993}" } else if vol < 67 { "\u{E994}" } else { "\u{E995}" };
    text(dc, vg, cell(l.sys.0 + sc(79), sc(22)), if muted { BAD } else { pal().text }, DT_CENTER);
    let (pct, ac) = BAT.get();
    if pct >= 0 {
        let col = if ac { GOOD } else if pct <= 15 { BAD } else { pal().text };
        let (bw, bh) = (sc(22), sc(11));
        let (bx, by) = (cx - bw / 2 - sc(1), l.sys.0 + sc(111));
        fill(dc, RECT { left: bx, top: by, right: bx + bw, bottom: by + bh }, col, sc(4));
        fill(dc, RECT { left: bx + sc(1), top: by + sc(1), right: bx + bw - sc(1), bottom: by + bh - sc(1) }, mix(pal().bg, pal().hover, tg), sc(3));
        let fw = ((bw - sc(4)) * pct / 100).max(sc(1));
        fill(dc, RECT { left: bx + sc(2), top: by + sc(2), right: bx + sc(2) + fw, bottom: by + bh - sc(2) }, col, sc(2));
        fill(dc, RECT { left: bx + bw + sc(1), top: by + sc(3), right: bx + bw + sc(3), bottom: by + bh - sc(3) }, col, sc(1));
        SelectObject(dc, f_small);
        text(dc, &format!("{pct}%"), cell(l.sys.0 + sc(126), sc(18)), pal().text, DT_CENTER);
    }

    let cb = cell(l.clock.0, l.clock.1 - l.clock.0);
    glow(dc, CLOCK, hot == CLOCK || fly::is_open(fly::Kind::Cal), cb, pal().bg, pal().hover, sc(8));
    let (tm, dt) = clock_texts();
    let mid = (cb.top + cb.bottom) / 2;
    SelectObject(dc, f_bold);
    text(dc, &tm, RECT { left: 0, top: cb.top, right: cr.right, bottom: mid + sc(1) }, pal().text, DT_CENTER);
    SelectObject(dc, f_small);
    text(dc, &dt, RECT { left: 0, top: mid - sc(1), right: cr.right, bottom: cb.bottom }, mix(pal().dim, pal().text, 0.35), DT_CENTER);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let wdc = BeginPaint(hwnd, &mut ps);
    let mut cr: RECT = zeroed();
    GetClientRect(hwnd, &mut cr);
    let h = cr.bottom;
    BUSY.set(false);
    let dc = render::surface(wdc, cr.right, h);
    if dc.is_null() { EndPaint(hwnd, &ps); return; }
    // frosted-glass look: a hairline on top, a faint light catch under it, then the panel colour fading in
    let lit = mix(pal().bg, pal().text, 0.045);
    if vert() {
        fill(dc, cr, pal().bg, 0);
    } else {
        for y in 0..h {
            fill(dc, RECT { left: 0, top: y, right: cr.right, bottom: y + 1 }, mix(lit, pal().bg, (y as f32 / sc(18) as f32).min(1.0)), 0);
        }
    }
    winrust_common::style::backdrop(dc, cr, sc(100) as f32 / 100.0);
    if vert() {
        // the hairline faces the windows
        let x = if i18n::style::side() == i18n::style::Side::Left { cr.right - 1 } else { 0 };
        fill(dc, RECT { left: x, top: 0, right: x + 1, bottom: h }, pal().line, 0);
    }
    let edge = if at_top() { h - 1 } else { 0 }; // the hairline faces the windows
    if !vert() {
        fill(dc, RECT { left: 0, top: edge, right: cr.right, bottom: edge + 1 }, pal().line, 0);
    }
    if !at_top() && !vert() {
        fill(dc, RECT { left: 0, top: 1, right: cr.right, bottom: 2 }, mix(pal().bg, pal().text, 0.08), 0);
    }
    SetBkMode(dc, TRANSPARENT as i32);
    let (f_txt, f_small, f_glyph, f_bold) = (render::font(13, 400, ui_face()), render::font(12, 400, ui_face()), render::font(16, 400, winrust_common::style::icon_face()), render::font(13, 600, ui_face()));
    let of = SelectObject(dc, f_txt);

    'horiz: {
    if vert() {
        paint_vert(dc, cr, [f_txt, f_small, f_glyph, f_bold]);
        break 'horiz;
    }
    let l = layout(cr.right);
    let fg = GetForegroundWindow();
    let (top, bot) = (sc(4), h - sc(4));
    let mid = (top + bot) / 2;
    let cell = |x: i32, w: i32| RECT { left: x, top, right: x + w, bottom: bot };
    let hot = HOT.get();
    let active_bg = mix(pal().active, pal().accent, 0.12); // the focused app's button: a hint of the accent, not plain grey

    // the gear at the left end: the Style menu
    let gr = RECT { left: sc(GEAR_X.0), top, right: sc(GEAR_X.0 + GEAR_X.1), bottom: bot };
    glow(dc, GEAR, hot == GEAR, gr, pal().bg, pal().hover, sc(8));
    SelectObject(dc, f_glyph);
    text(dc, "\u{E713}", gr, if hot == GEAR { pal().text } else { mix(pal().dim, pal().text, 0.5) }, DT_CENTER);

    // search button (left of Start)
    let sb = RECT { left: l.x0, top, right: l.x0 + l.bw, bottom: bot };
    glow(dc, SEARCH, hot == SEARCH, sb, pal().bg, pal().hover, sc(8));
    SelectObject(dc, f_glyph);
    text(dc, "\u{E721}", sb, if hot == SEARCH { pal().text } else { mix(pal().dim, pal().text, 0.5) }, DT_CENTER);

    // Start, pinned apps, open windows (center)
    BTNS.with_borrow(|btns| {
        for (i, b) in btns.iter().enumerate() {
            let x = l.x0 + (i as i32 + 1) * (l.bw + l.gap);
            let r = RECT { left: x, top, right: x + l.bw, bottom: bot };
            let act = b.wins.contains(&fg);
            let (th, ta, tp) = (hv(i as i32, hot == i as i32), hv(2000 + i as i32, act), press_t(i as i32));
            let attention = ATTENTION.with_borrow(|a| b.wins.iter().any(|w| a.contains(&(*w as isize)))) && !act;
            if attention { fill(dc, r, mix(pal().bg, rgb(255, 146, 47), 0.50), sc(8)); }
            else if th > 0.01 || ta > 0.01 || tp > 0.0 {
                fill(dc, r, mix(mix(mix(pal().bg, pal().hover, th), active_bg, ta), pal().accent, 0.5 * tp), sc(8));
            }
            if i == 0 {
                // Windows logo in four tiles, lit from the top left; grows a little on hover, squeezes on click
                let t = ((sc(8) as f32) * (1.0 + 0.12 * th) * (1.0 - 0.2 * tp)) as i32;
                let (g, cx) = (sc(1).max(1), (r.left + r.right) / 2);
                let tint = [mix(pal().accent, pal().text, 0.35), mix(pal().accent, pal().text, 0.15), mix(pal().accent, pal().text, 0.15), pal().accent];
                for (k, (dx, dy)) in [(-1, -1), (0, -1), (-1, 0), (0, 0)].into_iter().enumerate() {
                    let (px, py) = (cx + if dx < 0 { -t - g } else { g }, mid + if dy < 0 { -t - g } else { g });
                    fill(dc, RECT { left: px, top: py, right: px + t, bottom: py + t }, tint[k], sc(3));
                }
                continue;
            }
            let ic = match b.pin {
                Some(p) => PINS.with_borrow(|pins| pins.get(p).map_or(null_mut(), |p| p.icon)),
                None => b.icon,
            };
            let key = b.pin.map(|p| -(p as isize) - 1).or_else(|| b.wins.first().map(|&w| w as isize)).unwrap_or(0);
            // squeezes on click, grows in when new, lifts a pixel on hover
            let isz = (icon_px().min(l.bw - sc(6)) as f32 * (1.0 - 0.18 * tp) * (0.55 + 0.45 * appear(key))) as i32;
            if !ic.is_null() {
                DrawIconEx(dc, x + (l.bw - isz) / 2, mid - isz / 2 - sc(2) - (sc(1) as f32 * th) as i32, ic, isz, isz, 0, null_mut(), DI_NORMAL);
            }
            if !b.wins.is_empty() {
                let min = b.wins.iter().all(|&w| IsIconic(w) != 0);
                let pw = sc(6) + (sc(12) as f32 * ta) as i32; // the running-app pill stretches when its window is active
                let py = bot - sc(4);
                let col = if act { pal().accent } else if min { mix(pal().dim, pal().bg, 0.45) } else { pal().dim };
                fill(dc, RECT { left: x + (l.bw - pw) / 2, top: py, right: x + (l.bw + pw) / 2, bottom: py + sc(3) }, col, sc(3));
                if b.wins.len() > 1 {
                    // a second, shorter pill: more than one window behind this button
                    fill(dc, RECT { left: x + (l.bw + pw) / 2 + sc(2), top: py, right: x + (l.bw + pw) / 2 + sc(5), bottom: py + sc(3) }, col, sc(3));
                }
            }
        }
    });

    // a hairline between the app buttons and the tray side
    fill(dc, RECT { left: l.apps.0 - sc(5), top: mid - sc(9), right: l.apps.0 - sc(5) + 1, bottom: mid + sc(9) }, pal().line, 0);

    // tray apps
    if !monitors::secondary() {
    glow(dc, TAPP, hot == TAPP, cell(l.apps.0, sc(24)), pal().bg, pal().hover, sc(8));
    SelectObject(dc, f_glyph);
    let open_tf = IsWindowVisible(TRAYFLY.get()) != 0;
    let turn = ease(hv(TF_KEY, open_tf)); // the chevron turns over as the flyout opens, and back
    let cc = cell(l.apps.0, sc(24));
    chevron(dc, (cc.left + cc.right) / 2, mid, sc(5), if at_top() { 180.0 } else { 0.0 } + 180.0 * turn, mix(pal().text, pal().accent, turn));
    }
    SelectObject(dc, f_txt);
    let bar = bar_idx();
    TAPPS.with_borrow(|t| {
        for (k, &ix) in bar.iter().enumerate() {
            let (i, ti) = (k + 1, &t[ix]);
            let x = l.apps.0 + i as i32 * sc(24);
            glow(dc, TAPP + i as i32, hot == TAPP + i as i32, cell(x, sc(24)), pal().bg, pal().hover, sc(8));
            if !ti.icon.is_null() {
                DrawIconEx(dc, x + sc(4), mid - sc(8), ti.icon, sc(16), sc(16), 0, null_mut(), DI_NORMAL);
            }
        }
    });

    // system group: language on its own, then one pill for wifi + volume + battery (like Windows 11: they open one panel)
    let tb = RECT { left: l.sys.0, top, right: l.sys.1, bottom: bot };
    glow(dc, LANG, hot == LANG, RECT { left: tb.left, top, right: tb.left + sc(42), bottom: bot }, pal().bg, pal().hover, sc(8));
    let grp = RECT { left: tb.left + sc(44), top, right: tb.right, bottom: bot };
    let (tg, pg) = (hv(SYS_GRP, matches!(hot, WIFI_I | VOL_I | BAT_I) || fly::is_open(fly::Kind::Quick)), press_t(WIFI_I).max(press_t(VOL_I)).max(press_t(BAT_I)));
    if tg > 0.01 || pg > 0.0 {
        fill(dc, grp, mix(mix(pal().bg, pal().hover, tg), pal().accent, 0.5 * pg), sc(8));
    }
    let mut x = tb.left + sc(10);
    text(dc, &lang_name(), cell(x, sc(34)), pal().text, DT_LEFT);
    x += sc(42);
    net_icon(dc, x + sc(9), mid, sc(17), f_glyph);
    x += sc(32);
    SelectObject(dc, f_glyph);
    let (vol, muted) = VOL.get();
    let vg = if muted || vol == 0 { "\u{E74F}" } else if vol < 34 { "\u{E993}" } else if vol < 67 { "\u{E994}" } else { "\u{E995}" };
    text(dc, vg, cell(x, sc(22)), if muted { BAD } else { pal().text }, DT_CENTER);
    x += sc(32);
    let (pct, ac) = BAT.get();
    if pct >= 0 {
        let col = if ac { GOOD } else if pct <= 15 { BAD } else { pal().text };
        let (bw, bh, by) = (sc(22), sc(11), mid - sc(5));
        fill(dc, RECT { left: x, top: by, right: x + bw, bottom: by + bh }, col, sc(4)); // outline
        fill(dc, RECT { left: x + sc(1), top: by + sc(1), right: x + bw - sc(1), bottom: by + bh - sc(1) }, mix(pal().bg, pal().hover, tg), sc(3));
        let fw = ((bw - sc(4)) * pct / 100).max(sc(1));
        fill(dc, RECT { left: x + sc(2), top: by + sc(2), right: x + sc(2) + fw, bottom: by + bh - sc(2) }, col, sc(2));
        fill(dc, RECT { left: x + bw + sc(1), top: by + sc(3), right: x + bw + sc(3), bottom: by + bh - sc(3) }, col, sc(1)); // terminal nub
        SelectObject(dc, f_txt);
        text(dc, &format!("{pct}%"), cell(x + bw + sc(8), sc(40)), pal().text, DT_LEFT);
    }

    // time (semibold) over the date (dimmed)
    let cb = cell(l.clock.0, l.clock.1 - l.clock.0);
    glow(dc, CLOCK, hot == CLOCK || fly::is_open(fly::Kind::Cal), cb, pal().bg, pal().hover, sc(8));
    let (tm, dt) = clock_texts();
    SelectObject(dc, f_bold);
    text(dc, &tm, RECT { left: cb.left, top: cb.top, right: cb.right, bottom: mid + sc(1) }, pal().text, DT_CENTER);
    SelectObject(dc, f_small);
    text(dc, &dt, RECT { left: cb.left, top: mid - sc(1), right: cb.right, bottom: cb.bottom }, mix(pal().dim, pal().text, 0.35), DT_CENTER);
    }

    BitBlt(wdc, 0, 0, cr.right, h, dc, 0, 0, SRCCOPY);
    SelectObject(dc, of);
    render::schedule(hwnd, BUSY.get());
    EndPaint(hwnd, &ps);
}

// ---------- input ----------

/// Presses the keys in order, releases them in reverse (e.g. Win+A).
unsafe fn keys(vks: &[u16]) {
    let send = |vk: u16, up: bool| {
        let mut i: INPUT = zeroed();
        i.r#type = INPUT_KEYBOARD;
        i.Anonymous.ki.wVk = vk;
        i.Anonymous.ki.dwFlags = if up { KEYEVENTF_KEYUP } else { 0 };
        SendInput(1, &i, size_of::<INPUT>() as i32);
    };
    vks.iter().for_each(|&v| send(v, false));
    vks.iter().rev().for_each(|&v| send(v, true));
}

/// WM_CLOSE. A window of an elevated app ignores it from our normal-rights process (UIPI), so then
/// ask for admin once (UAC) and let an elevated taskkill send the close request.
unsafe fn close_window(w: HWND) {
    if PostMessageW(w, WM_CLOSE, 0, 0) == 0 {
        let mut pid = 0u32;
        GetWindowThreadProcessId(w, &mut pid);
        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide("taskkill.exe").as_ptr(), wide(&format!("/PID {pid}")).as_ptr(), null(), SW_HIDE);
    }
}

/// App id of the Store app a .lnk of a pin points into (its package folder), None for anything else.
unsafe fn msix_app_id(lnk: &str) -> Option<String> {
    let (family, _) = msix_family(&lnk_target(&wide(lnk)))?;
    let prefix = format!("{family}!").to_lowercase();
    fly::apps_folder().into_iter().map(|a| a.1).find(|id| id.to_lowercase().starts_with(&prefix))
}

/// Starts a Store app by its app id. false = it did not start (the caller falls back to explorer).
unsafe fn activate_app(aumid: &str) -> bool {
    use windows::Win32::UI::Shell::{ACTIVATEOPTIONS, ApplicationActivationManager, IApplicationActivationManager};
    CoCreateInstance::<_, IApplicationActivationManager>(&ApplicationActivationManager, None, CLSCTX_ALL)
        .and_then(|m| m.ActivateApplication(PCWSTR(wide(aumid).as_ptr()), PCWSTR::null(), ACTIVATEOPTIONS(0)))
        .is_ok()
}

/// Opens a file, shortcut, URI or program with the desktop user's normal token: the bar itself may run elevated (see the
/// launcher), and everything started from it must not inherit that.
unsafe fn open(path: &[u16]) {
    let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    let p = String::from_utf16_lossy(&path[..n]);
    if p.to_lowercase().ends_with(".lnk") {
        bump(&p);
        if let Some(id) = known_packaged_app(&lnk_target(path)) {
            if activate_app(id) { return; }
        }
    }
    if p.to_lowercase().starts_with("ms-settings:") {
        return winrust_common::settings::open(&p); // needs Explorer as shell: it is started for the time Settings is open
    }
    // Store (MSIX) apps: by app id through the activation manager. A path into the protected package folder ("no app
    // associated") and shell:AppsFolder via explorer ("class not registered" when Explorer is not the shell) both fail.
    let aumid = if p.to_lowercase().starts_with(r"shell:appsfolder\") { Some(p[r"shell:appsfolder\".len()..].to_string()) } else { msix_app_id(&p) };
    if aumid.is_some_and(|id| activate_app(&id)) {
        return;
    }
    // A program is a path to Explorer, and Explorer is not the shell on a WinRust machine: `explorer.exe wt.exe` only
    // opens a folder window, so the Win+X "Terminal" item showed the file manager and a task manager never started.
    if winrust_common::launch::is_program(&p) {
        winrust_common::launch::program(&p);
        return;
    }
    // Everything else through explorer.exe: it hands paths, shortcuts, shell addresses and URIs to the shell with the
    // desktop user's normal token. ShellExecuteW from here would inherit this bar's admin rights, and an elevated app
    // cannot receive files dragged in from normal windows (UIPI), and PrtSc / Win+Shift+S (ms-screenclip:) do not work
    // when started elevated. With an argument and no explorer shell running, explorer.exe hands the target to its COM
    // host and does not become a shell or raise a taskbar.
    if Command::new("explorer.exe").arg(&p).spawn().is_err() {
        ShellExecuteW(null_mut(), wide("open").as_ptr(), wide(&p).as_ptr(), null(), null(), SW_SHOWNORMAL);
    }
}

/// Starts the disk cleaner (rs-du, installed next to the task manager) elevated: it reads the raw volume.
/// Right-click menu of an app button, like the Windows taskbar's jump list: pin / unpin, close, end process.
fn wstr_of(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
}

/// "1 окно", "3 окна", "5 окон".
fn windows_ru(n: usize) -> String {
    if !cfg!(test) && i18n::language() != "ru" {
        return format!("{n} {}", if n == 1 { t!("окно", "window") } else { t!("окна", "windows") });
    }
    let w = match (n % 10, n % 100) {
        (1, x) if x != 11 => t!("окно", "window"),
        (2..=4, x) if !(12..=14).contains(&x) => t!("окна", "windows"),
        _ => t!("окон", "windows"),
    };
    format!("{n} {w}")
}

/// Right-click menu of an app button, like the Windows 11 jump list: the app on top, its windows (when there are several),
/// open / pin / Start, then close and end process in red.
unsafe fn app_menu(hwnd: HWND, h: i32) {
    #[derive(Clone, Copy)]
    enum A {
        Win(HWND),
        Open,
        Pin,
        Left,
        Right,
        Start,
        Close,
        Kill,
    }
    let (wins, pin, bicon) = BTNS.with_borrow(|b| b.get(h as usize).map(|b| (b.wins.clone(), b.pin, b.icon)).unwrap_or((vec![], None, null_mut())));
    let exe = wins.first().map(|&w| exe_of(w)).unwrap_or_default();
    let (lnk, picon) = pin.and_then(|p| PINS.with_borrow(|p2| p2.get(p).map(|x| (wstr_of(&x.lnk), x.icon)))).unwrap_or_default();
    let launch = if lnk.is_empty() { exe.clone() } else { lnk.clone() };
    let stem = std::path::Path::new(&launch).file_stem().unwrap_or_default().to_string_lossy().to_string();
    let name: String = stem.chars().take(1).flat_map(char::to_uppercase).chain(stem.chars().skip(1)).collect();
    let sub = match (wins.len(), pin.is_some()) {
        (0, _) => pt!("Закреплено · не запущено", "Pinned · not running", "Fixado · não está em execução").to_string(),
        (n, true) => ptf!("Закреплено · {}", "Pinned · {}", "Fixado · {}", windows_ru(n)),
        (n, false) => ptf!("Запущено · {}", "Running · {}", "Correndo · {}", windows_ru(n)),
    };
    let icon = if picon.is_null() { bicon } else { picon };
    let mut items: Vec<(fly::MItem, A)> = Vec::new();
    if wins.len() > 1 {
        for &w in wins.iter().take(6) {
            let mut b = [0u16; 256];
            let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
            items.push((fly::MItem { icon: icon_of(w), ..fly::MItem::new(String::from_utf16_lossy(&b[..n])) }, A::Win(w)));
        }
    }
    if !launch.is_empty() {
        let it = fly::MItem::new(if wins.is_empty() { pt!("Открыть", "Open", "Abrir") } else { pt!("Новое окно", "New window", "Nova janela") });
        items.push((if items.is_empty() { it } else { it.sep() }, A::Open));
    }
    if pin.is_some() {
        items.push((fly::MItem::new(pt!("Открепить от панели", "Unpin from the bar", "Soltar da barra")), A::Pin));
    } else if !exe.is_empty() {
        items.push((fly::MItem::new(pt!("Закрепить на панели", "Pin to the bar", "Fixar na barra")), A::Pin));
    }
    if let Some(p) = pin.filter(|_| !lnk.is_empty()) {
        let n = PINS.with_borrow(|p| p.len());
        if p > 0 {
            items.push((fly::MItem::new(if vert() { pt!("Выше", "Move up", "Subir") } else { pt!("Сдвинуть влево", "Move left", "Mover para a esquerda") }), A::Left));
        }
        if p + 1 < n {
            items.push((fly::MItem::new(if vert() { pt!("Ниже", "Move down", "Mover para baixo") } else { pt!("Сдвинуть вправо", "Move right", "Mover para a direita") }), A::Right));
        }
    }
    if !launch.is_empty() {
        let s = fly::start_pinned(&launch);
        items.push((fly::MItem::new(if s { pt!("Убрать из Пуска", "Remove from Start", "Remover do início") } else { pt!("Добавить в Пуск", "Add to Start", "Adicionar ao início") }), A::Start));
    }
    if !wins.is_empty() {
        items.push((fly::MItem::new(if wins.len() > 1 { pt!("Закрыть все окна", "Close all windows", "Feche todas as janelas") } else { pt!("Закрыть окно", "Close window", "Fechar janela") }).hint("Alt+F4").sep(), A::Close));
        items.push((fly::MItem::new(pt!("Завершить процесс", "End process", "Finalizar processo")).danger(), A::Kill));
    }
    let acts: Vec<A> = items.iter().map(|x| x.1).collect();
    let items = items.into_iter().map(|x| x.0).collect();
    fly::menu(tip_cx(&bar_layout(hwnd), h), Some((icon, "", name, sub)), items, move |i| {
        match acts.get(i).copied() {
            Some(A::Win(w)) => {
                if IsIconic(w) != 0 {
                    ShowWindow(w, SW_RESTORE);
                }
                force_fg(w);
            }
            Some(A::Open) => open(&wide(&launch)),
            Some(A::Pin) => {
                // by path, not by the index seen when the menu opened: PINS may have changed meanwhile
                match PINS.with_borrow(|p| p.iter().position(|x| !lnk.is_empty() && wstr_of(&x.lnk) == lnk)) {
                    Some(p) => unpin(p),
                    None if lnk.is_empty() => pin_exe(&exe),
                    None => {}
                }
                refresh_buttons(); // the buttons hold indices into PINS: a stale one would index past the end on the next paint
            }
            Some(a @ (A::Left | A::Right)) => {
                // by path again; the new order is saved and load_pins takes it
                if let Some(p) = PINS.with_borrow(|p| p.iter().position(|x| wstr_of(&x.lnk) == lnk)) {
                    let to = if matches!(a, A::Left) { p.wrapping_sub(1) } else { p + 1 };
                    if PINS.with_borrow_mut(|v| (to < v.len()).then(|| v.swap(p, to))).is_some() {
                        let pins: Vec<DragButton> = PINS.with_borrow(|v| v.iter().map(|p| DragButton::Pin(p.lnk.clone())).collect());
                        BUTTON_ORDER.with_borrow_mut(|order| {
                            let mut pins = pins.into_iter();
                            for entry in order.iter_mut() { if matches!(entry, DragButton::Pin(_)) { if let Some(pin) = pins.next() { *entry = pin; } } }
                        });
                        save_pin_order();
                        refresh_buttons();
                    }
                }
            }
            Some(A::Start) => fly::start_toggle(&launch),
            Some(A::Close) => wins.iter().for_each(|&w| close_window(w)),
            Some(A::Kill) => {
                let mut pids: Vec<u32> = wins
                    .iter()
                    .map(|&w| {
                        let mut pid = 0u32;
                        GetWindowThreadProcessId(w, &mut pid);
                        pid
                    })
                    .collect();
                pids.sort_unstable();
                pids.dedup(); // several windows of one app: one kill (and at most one UAC prompt), not one per window
                for pid in pids {
                    let p = OpenProcess(1, 0, pid); // PROCESS_TERMINATE; works on elevated apps when the bar itself runs elevated
                    if p.is_null() || TerminateProcess(p, 1) == 0 {
                        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide("taskkill.exe").as_ptr(), wide(&format!("/F /T /PID {pid}")).as_ptr(), null(), SW_HIDE);
                    }
                    if !p.is_null() {
                        CloseHandle(p);
                    }
                }
            }
            None => {}
        }
        InvalidateRect(BAR.load(Relaxed) as HWND, null(), 0);
    });
}

fn pin_dir() -> PathBuf {
    appdata_file(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar")
}

unsafe fn unpin(i: usize) {
    let Some(p) = PINS.with_borrow_mut(|p| (i < p.len()).then(|| p.remove(i))) else { return };
    let n = p.lnk.iter().position(|&c| c == 0).unwrap_or(p.lnk.len());
    let _ = std::fs::remove_file(String::from_utf16_lossy(&p.lnk[..n]));
    DestroyIcon(p.icon);
}

/// Pins a running app: a shortcut to its exe in the folder where Windows keeps taskbar pins.
/// A dropped .lnk pins its target. Already pinned (same target) = nothing.
unsafe fn pin_exe(path: &str) {
    // targets are compared with exe_of(), which is lower-case
    let exe = if path.to_lowercase().ends_with(".lnk") { lnk_target(&wide(path)) } else { path.to_lowercase() };
    let exe = exe.as_str();
    if exe.is_empty() || PINS.with_borrow(|p| p.iter().any(|p| p.target == exe)) {
        return;
    }
    let stem = std::path::Path::new(exe).file_stem().unwrap_or_default().to_string_lossy().to_string();
    let name: String = stem.chars().enumerate().map(|(i, c)| if i == 0 { c.to_ascii_uppercase() } else { c }).collect();
    let _ = std::fs::create_dir_all(pin_dir());
    let lnk = wide(&pin_dir().join(format!("{name}.lnk")).to_string_lossy());
    let ok = (|| -> Option<()> {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.SetPath(PCWSTR(wide(exe).as_ptr())).ok()?;
        sl.cast::<IPersistFile>().ok()?.Save(PCWSTR(lnk.as_ptr()), true).ok()
    })();
    if ok.is_some() {
        let icon = lnk_icon(&lnk, exe);
        PINS.with_borrow_mut(|p| p.push(Pin { lnk, target: exe.to_string(), squirrel: None, icon }));
    }
}

/// Files dropped on the bar: on the Start button they are added to Start (the panel opens and the new row pulses),
/// anywhere else they are pinned to the bar.
unsafe fn on_drop(hwnd: HWND, hd: HDROP) {
    let mut pt: POINT = zeroed();
    DragQueryPoint(hd, &mut pt);
    let n = DragQueryFileW(hd, u32::MAX, null_mut(), 0);
    let files: Vec<String> = (0..n)
        .map(|i| {
            let len = DragQueryFileW(hd, i, null_mut(), 0) as usize;
            let mut b = vec![0u16; len + 1];
            DragQueryFileW(hd, i, b.as_mut_ptr(), b.len() as u32);
            String::from_utf16_lossy(&b[..len])
        })
        .collect();
    DragFinish(hd);
    let h = hit(hwnd, pt.x, pt.y);
    if window_button(h) {
        InvalidateRect(hwnd, null(), 0);
        return; // like the Windows taskbar: an open app's button takes no files (they go into its window)
    }
    pin_dropped(hwnd, h, files);
}

/// The OLE drop on the bar (`dragdrop`), at a screen point.
pub(crate) unsafe fn drop_files(hwnd: HWND, screen: POINT, files: Vec<String>) {
    let mut pt = screen;
    ScreenToClient(hwnd, &mut pt);
    pin_dropped(hwnd, hit(hwnd, pt.x, pt.y), files);
}

unsafe fn pin_dropped(hwnd: HWND, h: i32, files: Vec<String>) {
    press(if h == NONE { 0 } else { h });
    if h == 0 {
        let added: Vec<&String> = files.iter().filter(|f| fly::start_pin(f)).collect();
        let name = |p: &str| std::path::Path::new(p).file_stem().unwrap_or_default().to_string_lossy().to_string();
        if !fly::is_open(fly::Kind::Start) {
            fly::toggle(fly::Kind::Start);
        }
        fly::note(&match added.len() {
            0 => "Already in Start".to_string(),
            1 => format!("Added to Start: {}", name(added[0])),
            n => format!("Added {n} items to Start"),
        });
    } else {
        files.iter().for_each(|f| pin_exe(f));
        refresh_buttons();
    }
    InvalidateRect(hwnd, null(), 0);
}

/// A button of an app with open windows.
fn window_button(h: i32) -> bool {
    h >= 1 && BTNS.with_borrow(|b| b.get(h as usize).is_some_and(|b| !b.wins.is_empty()))
}

/// Restores a window if minimized and puts it in front.
unsafe fn bring(w: HWND) {
    if IsWindow(w) == 0 { return; }
    if IsIconic(w) != 0 {
        ShowWindow(w, SW_RESTORE);
    }
    force_fg(w);
}

const DRAG_DWELL: usize = 8; // timer: an outside drag held over a window button
const AIM: usize = 9; // timer: the pointer settled on a neighbour while heading for the open previews

thread_local! {
    // the button under a drag from another app, and how far its dwell got (0 = nothing yet, 1 = previews shown)
    static DRAG_IN: Cell<(i32, u8)> = const { Cell::new((NONE, 0)) };
    // last screen point over the button whose previews are open: the apex of the triangle of intent
    static AIM_FROM: Cell<POINT> = const { Cell::new(POINT { x: 0, y: 0 }) };
}

/// A drag from another app moves over the bar (screen point, from `dragdrop`): a window button opens its previews and then
/// brings its window forward while the drag is held over it, like the Windows taskbar. True when a drop here pins the files.
pub(crate) unsafe fn drag_over(hwnd: HWND, screen: POINT) -> bool {
    let mut p = screen;
    ScreenToClient(hwnd, &mut p);
    let h = hit(hwnd, p.x, p.y);
    if DRAG_IN.get().0 != h {
        DRAG_IN.set((h, 0));
        HOT.set(h);
        hide_tip(hwnd);
        KillTimer(hwnd, DRAG_DWELL);
        let open = previews::button();
        if open == h {
            AIM_FROM.set(screen);
        } else if open != NONE && !aiming(screen) {
            previews::close();
        }
        if window_button(h) && open != h {
            SetTimer(hwnd, DRAG_DWELL, 400, None);
        } else if window_button(h) {
            DRAG_IN.set((h, 1));
            SetTimer(hwnd, DRAG_DWELL, 600, None);
        }
        InvalidateRect(hwnd, null(), 0);
    } else if previews::button() == h {
        AIM_FROM.set(screen);
    }
    !window_button(h)
}

/// The drag left the bar or was dropped.
pub(crate) unsafe fn drag_leave(hwnd: HWND) {
    DRAG_IN.set((NONE, 0));
    KillTimer(hwnd, DRAG_DWELL);
    HOT.set(NONE);
    InvalidateRect(hwnd, null(), 0);
}

/// The drag stayed on one window button: first its previews (pick a window there), then, with a single window, that window.
unsafe fn drag_dwell(hwnd: HWND) {
    KillTimer(hwnd, DRAG_DWELL);
    let (h, stage) = DRAG_IN.get();
    if !window_button(h) { return; }
    let wins: Vec<HWND> = BTNS.with_borrow(|b| b.get(h as usize).map(|b| b.wins.iter().copied().filter(|&w| IsWindow(w) != 0).collect()).unwrap_or_default());
    if stage == 0 {
        previews::show(h);
        DRAG_IN.set((h, 1));
        if wins.len() == 1 { SetTimer(hwnd, DRAG_DWELL, 600, None); }
    } else if let [w] = wins[..] {
        previews::close();
        bring(w);
    }
}

/// True while the pointer, now off the button whose previews are open, still moves toward them: inside the triangle from the
/// last point on that button to the previews' near edge (the "triangle of intent" of menus), so crossing a neighbouring
/// button on the way does not swap the previews.
unsafe fn aiming(now: POINT) -> bool {
    let (Some(popup), bar) = (previews::rect(), BAR.load(Relaxed) as HWND) else { return false };
    let mut b: RECT = zeroed();
    GetWindowRect(bar, &mut b);
    in_aim(AIM_FROM.get(), now, popup, b, sc(12))
}

fn in_aim(from: POINT, now: POINT, popup: RECT, bar: RECT, slack: i32) -> bool {
    let (a, c) = if popup.bottom <= bar.top + 1 {
        (POINT { x: popup.left - slack, y: popup.bottom }, POINT { x: popup.right + slack, y: popup.bottom })
    } else if popup.top >= bar.bottom - 1 {
        (POINT { x: popup.left - slack, y: popup.top }, POINT { x: popup.right + slack, y: popup.top })
    } else if popup.right <= bar.left + 1 {
        (POINT { x: popup.right, y: popup.top - slack }, POINT { x: popup.right, y: popup.bottom + slack })
    } else {
        (POINT { x: popup.left, y: popup.top - slack }, POINT { x: popup.left, y: popup.bottom + slack })
    };
    let cross = |p: POINT, q: POINT, r: POINT| (q.x - p.x) as i64 * (r.y - p.y) as i64 - (q.y - p.y) as i64 * (r.x - p.x) as i64;
    let (d1, d2, d3) = (cross(from, a, now), cross(a, c, now), cross(c, from, now));
    let neg = d1 < 0 || d2 < 0 || d3 < 0;
    let pos = d1 > 0 || d2 > 0 || d3 > 0;
    (from.x != now.x || from.y != now.y) && !(neg && pos)
}

/// The pointer stopped on a neighbour instead of reaching the previews: they follow it now.
unsafe fn aim_settled(hwnd: HWND) {
    KillTimer(hwnd, AIM);
    let h = HOT.get();
    let mut p: POINT = zeroed();
    GetCursorPos(&mut p);
    // off the buttons (the gap up to the previews) the previews' own timer decides
    if h == NONE || previews::button() == h || previews::rect().is_some_and(|r| PtInRect(&r, p) != 0) { return; }
    previews::close();
    if !fly::any_open() && !previews::show(h) {
        show_tip(tip_text(h), tip_cx(&bar_layout(hwnd), h));
    }
}

/// The junk remover (purge, installed on request): lists what it would delete and asks for YES in its own elevated console.
pub(crate) fn purge_installed() -> bool {
    std::env::var_os("ProgramFiles").is_some_and(|pf| PathBuf::from(pf).join(r"purge\purge.exe").is_file())
}

unsafe fn open_purge() {
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        let exe = PathBuf::from(pf).join(r"purge\purge.exe");
        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide(&exe.to_string_lossy()).as_ptr(), wide("--ask").as_ptr(), null(), SW_SHOWNORMAL);
    }
}

unsafe fn open_cleaner() {
    let Some(pf) = std::env::var_os("ProgramFiles") else { return };
    let exe = PathBuf::from(pf).join(r"rtaskmgr\rs-du.exe");
    if exe.is_file() {
        ShellExecuteW(null_mut(), wide("runas").as_ptr(), wide(&exe.to_string_lossy()).as_ptr(), wide("C: --clean --ask").as_ptr(), null(), SW_SHOWNORMAL);
    }
}

unsafe extern "system" fn find_launcher(h: HWND, lp: LPARAM) -> i32 {
    let mut cls = [0u16; 32];
    let n = GetClassNameW(h, cls.as_mut_ptr(), 32).max(0) as usize;
    if String::from_utf16_lossy(&cls[..n]) == "rs_launcher" {
        *(lp as *mut HWND) = h;
        return 0;
    }
    1
}

/// Asks the running rs-launcher to show itself by sending the message its Alt+Space hotkey produces.
/// Faking the key presses did not reliably reach it from this (elevated) process. false = it is not running.
unsafe fn open_launcher() -> bool {
    let mut h: HWND = null_mut();
    EnumWindows(Some(find_launcher), &mut h as *mut _ as LPARAM);
    if h.is_null() {
        return false;
    }
    PostMessageW(h, WM_HOTKEY, 1, (MOD_ALT | MOD_NOREPEAT) as isize | ((VK_SPACE as isize) << 16));
    true
}

/// The gear's menu: a short main page that leads to pages for the theme, the colours, the templates and the bar itself
/// (the look is saved for the other WinRust programs too). Picking on a page keeps it open, so choices can be tried in a row.
unsafe fn style_menu() {
    let items = vec![
        fly::MItem::head(pt!("Внешний вид", "Look", "Aparência")),
        fly::MItem::new(pt!("Тема", "Theme", "Tema")).hint(style_name(style())).swatch(i18n::style::pal().accent),
        fly::MItem::new(pt!("Цвета и прозрачность", "Colors and transparency", "Cores e transparência")).hint("›"),
        fly::MItem::new(pt!("Шаблоны", "Templates", "Modelos")).hint("›"),
        fly::MItem::head(pt!("Панель", "Bar", "Barra")).sep(),
        fly::MItem::new(pt!("Положение, размер, поведение", "Position, size, behavior", "Posição, tamanho, comportamento")).hint("›"),
        fly::MItem::new(pt!("Разложить окна плиткой", "Tile the windows", "Azuleje as janelas")),
        fly::MItem::new(pt!("Язык", "Languages", "Idiomas")).hint("›").sep(),
        fly::MItem::new(pt!("Сбросить всё по умолчанию…", "Reset everything to defaults…", "Redefinir tudo para os padrões…")).danger().sep(),
    ];
    gear_page("\u{E713}", pt!("Настройки панели", "Bar settings", "Configurações da barra"), pt!("Вид панели и программ WinRust", "Look of the bar and the WinRust programs", "Aparência da barra e dos programas WinRust"), items, |i| match i {
        1 => theme_page(),
        2 => colors_page(),
        3 => templates_page(),
        5 => bar_page(),
        6 => tile_windows(),
        7 => language_page(),
        8 => reset_page(),
        _ => {}
    });
}

unsafe fn language_page() {
    let mut items = vec![back(), fly::MItem::new("English").on(i18n::language() == "en")];
    let mut languages = vec!["en"];
    for (id, name) in [("ru", "Русский"), ("pt-BR", "Português (Brasil)"), ("ja", "日本語")] {
        if i18n::locales::available(id) {
            items.push(fly::MItem::new(name).on(i18n::language() == id));
            languages.push(id);
        }
    }
    gear_page("\u{E774}", pt!("Языки", "Languages", "Idiomas"),
        pt!("Язык интерфейса WinRust", "WinRust display language", "Idioma da interface do WinRust"), items, move |i| {
            let Some(&language) = i.checked_sub(1).and_then(|n| languages.get(n)) else { return style_menu() };
            if let Err(e) = i18n::set_language(language) {
                let msg = format!("{}: {e}", pt!("Не удалось сохранить язык", "Could not save the language", "Não foi possível salvar o idioma"));
                MessageBoxW(BAR.load(Relaxed) as HWND, wide(&msg).as_ptr(), wide("WinRust").as_ptr(), MB_OK | MB_ICONERROR);
            }
            language_page();
        });
}

/// One page of the gear's menu, opened at the gear.
unsafe fn gear_page(glyph: &'static str, title: &str, sub: &str, items: Vec<fly::MItem>, pick: impl FnOnce(usize) + 'static) {
    let bar = BAR.load(Relaxed) as HWND;
    fly::menu(tip_cx(&bar_layout(bar), GEAR), Some((null_mut(), glyph, title.to_string(), sub.to_string())), items, pick);
}

fn back() -> fly::MItem {
    fly::MItem::new(pt!("‹   Назад", "‹   Back", "‹ Voltar"))
}

fn style_name(s: i18n::style::Style) -> &'static str {
    use i18n::style::Style::*;
    match s {
        Normal => pt!("Обычный", "Normal", "Normal"),
        Terminal => pt!("Терминал", "Terminal", "Terminais"),
        Dock => pt!("Плавающий док", "Floating dock", "Doca flutuante"),
        Tiling => pt!("Тайлинг", "Tiling", "Ladrilho"),
        Road => pt!("Белая дорога", "White road", "Estrada branca"),
        Ruby => pt!("Рубин", "Ruby", "Rubi"),
    }
}

/// Repaints the bar in the new look; `moved` = its place or size may have changed too.
unsafe fn relook(moved: bool) {
    let bar = BAR.load(Relaxed) as HWND;
    place(bar);
    if moved {
        bar_anim(bar);
    }
    apply_opacity(bar);
    InvalidateRect(bar, null(), 0);
}

unsafe fn theme_page() {
    let mut items = vec![back()];
    for (k, &s) in i18n::style::ALL.iter().enumerate() {
        let it = fly::MItem::new(style_name(s)).swatch(i18n::style::PALS[k].accent).on(s == style());
        items.push(if k == 0 { it.sep() } else { it });
    }
    gear_page("\u{E790}", pt!("Тема", "Theme", "Tema"), pt!("Готовый вид панели и окон", "A ready-made look for the bar and windows", "Um visual pronto para o bar e janelas"), items, |i| {
        let Some(&s) = i.checked_sub(1).and_then(|k| i18n::style::ALL.get(k)) else { return style_menu() };
        i18n::style::set_style(s);
        relook(false);
        theme_page();
    });
}

unsafe fn bar_page() {
    use i18n::style::{self as st, Side};
    let sides = [Side::Bottom, Side::Left, Side::Right];
    let mut items = vec![
        back(),
        fly::MItem::head(pt!("Положение", "Position", "Posição")).sep(),
        fly::MItem::new(pt!("Снизу", "Bottom", "Inferior")).on(st::side() == Side::Bottom),
        fly::MItem::new(pt!("Слева", "Left", "Esquerda")).on(st::side() == Side::Left),
        fly::MItem::new(pt!("Справа", "Right", "Direita")).on(st::side() == Side::Right),
        fly::MItem::head(pt!("Размер", "Size", "Tamanho")),
        fly::MItem::new(pt!("Маленькая", "Small", "Pequeno")).on(st::bar_size() == 0),
        fly::MItem::new(pt!("Обычная", "Normal", "Normal")).on(st::bar_size() == 1),
        fly::MItem::new(pt!("Большая", "Large", "Grande")).on(st::bar_size() == 2),
        fly::MItem::head(pt!("Поведение", "Behavior", "Comportamento")),
        fly::MItem::new(pt!("Скрывать автоматически", "Hide automatically", "Ocultar automaticamente")).on(monitors::autohide()),
        fly::MItem::new(pt!("Кнопки слева, как в Windows 10", "Buttons on the left, like Windows 10", "Botões à esquerda, como o Windows 10")).on(st::align_left()),
        fly::MItem::new(pt!("Alt+Tab: только этот монитор", "Alt+Tab: this monitor only", "Alt+Tab: apenas este monitor")).on(st::alttab_per_monitor()),
    ];
    let secondary_names: Vec<String> = secondary::screens().into_iter().map(|s| s.name).collect();
    for name in &secondary_names {
        items.push(fly::MItem::new(format!("{} ({})", pt!("Автоматически скрывать на мониторе", "Automatically hide on monitor", "Ocultar automaticamente no monitor"), name)).on(secondary::autohide(name)).sep());
    }
    gear_page("\u{E8A1}", pt!("Панель", "Bar", "Barra"), pt!("Где она, какого размера и как себя ведёт", "Where it sits, its size and behavior", "Onde fica, seu tamanho e comportamento"), items, move |i| {
        match i {
            2..=4 => st::set_side(sides[i - 2]),
            6..=8 => st::set_bar_size((i - 6) as u8),
            10 => monitors::toggle_autohide(), // the reserved strip comes or goes with it
            11 => st::set_align_left(!st::align_left()),
            12 => st::set_alttab_per_monitor(!st::alttab_per_monitor()),
            i if i >= 13 => if let Some(name) = secondary_names.get(i - 13) { secondary::toggle(name); },
            _ => return style_menu(),
        }
        relook(i != 12);
        bar_page();
    });
}

/// Bar transparency from the colours page (the window is layered; 100 % = opaque).
unsafe fn apply_opacity(hwnd: HWND) {
    SetLayeredWindowAttributes(hwnd, 0, (255 * i18n::style::bar_opacity() as u32 / 100) as u8, LWA_ALPHA);
}

/// The user's own look: every colour of the bar and the WinRust windows, and the bar's transparency. Each colour opens
/// the Windows colour dialog; the last row goes back to the chosen theme's colours.
unsafe fn colors_page() {
    use windows_sys::Win32::UI::Controls::Dialogs::{CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW};
    const PCT: [u8; 5] = [100, 85, 70, 55, 40];
    let colors = [
        pt!("Фон", "Background", "Plano de fundo"),
        pt!("Линии и рамки", "Lines and borders", "Linhas e bordas"),
        pt!("Наведение", "Hover", "Passe o mouse"),
        pt!("Нажатие и выбранное", "Pressed and selected", "Pressionado e selecionado"),
        pt!("Акцент", "Accent", "Destaque"),
        pt!("Текст", "Text", "Texto"),
        pt!("Второстепенный текст", "Secondary text", "Texto secundário"),
    ];
    let cur = i18n::style::custom_colors().unwrap_or([u32::MAX; 7]);
    let p = i18n::style::pal();
    let now = [p.bg, p.line, p.hover, p.active, p.accent, p.text, p.dim]; // what is shown now: the dialog starts there
    let mut items = vec![back(), fly::MItem::head(pt!("Цвета (точка справа: изменён вами)", "Colors (dot on the right: changed by you)", "Cores (ponto à direita: alteradas por você)")).sep()];
    items.extend(colors.iter().enumerate().map(|(i, n)| fly::MItem::new(*n).swatch(now[i]).on(cur[i] != u32::MAX)));
    items.push(fly::MItem::head(pt!("Непрозрачность панели", "Bar opacity", "Opacidade da barra")));
    items.extend(PCT.iter().map(|&v| fly::MItem::new(if v == 100 { pt!("100 %, без прозрачности", "100 %, solid", "100%, sólido").to_string() } else { format!("{v} %") }).on(i18n::style::bar_opacity() == v)));
    items.push(fly::MItem::new(pt!("Вернуть цвета темы", "Back to the theme's colors", "Voltar às cores do tema")).danger().sep());
    let (c0, o0) = (2, 3 + colors.len()); // first colour row, first opacity row
    gear_page("\u{E790}", pt!("Цвета и прозрачность", "Colors and transparency", "Cores e transparência"), pt!("Поверх выбранной темы", "On top of the chosen theme", "Em cima do tema escolhido"), items, move |i| {
        let bar = BAR.load(Relaxed) as HWND;
        if i == 0 {
            return style_menu();
        } else if (c0..c0 + colors.len()).contains(&i) {
            static CUST: std::sync::Mutex<[u32; 16]> = std::sync::Mutex::new([0xFFFFFF; 16]);
            let mut cust = CUST.lock().unwrap();
            let mut cc: CHOOSECOLORW = zeroed();
            cc.lStructSize = size_of::<CHOOSECOLORW>() as u32;
            cc.hwndOwner = bar;
            cc.rgbResult = now[i - c0];
            cc.lpCustColors = cust.as_mut_ptr();
            cc.Flags = CC_RGBINIT | CC_FULLOPEN;
            if ChooseColorW(&mut cc) != 0 {
                i18n::style::set_custom_color(i - c0, Some(cc.rgbResult));
            }
        } else if let Some(&v) = i.checked_sub(o0).and_then(|k| PCT.get(k)) {
            i18n::style::set_bar_opacity(v);
        } else {
            i18n::style::reset_custom();
        }
        apply_opacity(bar);
        InvalidateRect(bar, null(), 0);
        colors_page();
    });
}

/// Saved looks (theme + colours + opacity): apply one, save what is on screen, delete.
unsafe fn templates_page() {
    use i18n::style::{ALL, PALS, Theme};
    let list = i18n::style::themes();
    let now = Theme::current("");
    let mut items = vec![back(), fly::MItem::head(pt!("Мои шаблоны", "My templates", "Meus modelos")).sep()];
    if list.is_empty() {
        items.push(fly::MItem::head(pt!("Пока пусто: настройте вид и сохраните", "None yet: set up a look and save it", "Nenhum ainda: configure um visual e salve-o")));
    }
    let first = items.len(); // index of the first template row
    for th in &list {
        let accent = if th.colors[4] != u32::MAX { th.colors[4] } else { PALS[ALL.iter().position(|&s| s == th.style).unwrap_or(0)].accent };
        let same = (th.style, th.colors, th.opacity) == (now.style, now.colors, now.opacity);
        items.push(fly::MItem::new(th.name.clone()).hint(style_name(th.style)).swatch(accent).on(same));
    }
    let save = items.len();
    items.push(fly::MItem::new(pt!("Сохранить текущий вид как шаблон", "Save the current look as a template", "Salve a aparência atual como modelo")).sep());
    if !list.is_empty() {
        items.push(fly::MItem::new(pt!("Удалить шаблон…", "Delete a template…", "Excluir um modelo…")).danger());
    }
    gear_page("\u{E8F1}", pt!("Шаблоны", "Templates", "Modelos"), pt!("Свои наборы на любое настроение", "Your own looks for any mood", "Seus próprios looks para qualquer humor"), items, move |i| {
        let mut list = list;
        if i == 0 {
            return style_menu();
        } else if (first..save).contains(&i) {
            list[i - first].apply();
            relook(false);
        } else if i == save {
            let name = |n: usize| ptf!("Шаблон {}", "Template {}", "Modelo {}", n);
            let n = (1..).find(|&n| !list.iter().any(|t| t.name == name(n))).unwrap_or(1);
            list.push(Theme::current(&name(n)));
            i18n::style::save_themes(&list);
        } else {
            return delete_page();
        }
        templates_page();
    });
}

unsafe fn delete_page() {
    let list = i18n::style::themes();
    let mut items = vec![back()];
    for (k, th) in list.iter().enumerate() {
        let it = fly::MItem::new(th.name.clone()).hint(style_name(th.style)).danger();
        items.push(if k == 0 { it.sep() } else { it });
    }
    gear_page("\u{E74D}", pt!("Удалить шаблон", "Delete a template", "Excluir um modelo"), pt!("Нажмите на шаблон, чтобы удалить", "Click a template to delete it", "Clique em um modelo para excluí-lo"), items, move |i| {
        let mut list = list;
        if i == 0 || i > list.len() {
            return templates_page();
        }
        list.remove(i - 1);
        i18n::style::save_themes(&list);
        if list.is_empty() { templates_page() } else { delete_page() }
    });
}

unsafe fn reset_page() {
    let items = vec![fly::MItem::new(pt!("Да, сбросить", "Yes, reset", "Sim, redefinir")).danger(), fly::MItem::new(pt!("Отмена", "Cancel", "Cancelar"))];
    gear_page("\u{E777}", pt!("Сбросить всё?", "Reset everything?", "Redefinir tudo?"), pt!("Тема, цвета, панель. Шаблоны останутся", "Theme, colors, bar. Templates stay", "Tema, cores, barra. Os modelos ficam"), items, |i| {
        if i == 0 {
            i18n::style::reset_all();
            relook(true);
        }
        style_menu();
    });
}

/// Right click on Start: the Win+X menu (Explorer's own is gone with the bar).
unsafe fn start_menu() {
    let bar = BAR.load(Relaxed) as HWND;
    // (label, target); "!" targets are actions of ours, the rest goes through `open`
    let tools: [(&str, &str); 14] = [
        (pt!("Приложения и возможности", "Apps and Features", "Aplicativos e recursos"), "ms-settings:appsfeatures"),
        (pt!("Электропитание", "Power Options", "Opções de energia"), "powercfg.cpl"),
        (pt!("Просмотр событий", "Event Viewer", "Visualizador de Eventos"), "eventvwr.msc"),
        (pt!("Система", "System", "Sistema"), "ms-settings:about"),
        (pt!("Диспетчер устройств", "Device Manager", "Gerenciador de Dispositivos"), "devmgmt.msc"),
        (pt!("Сетевые подключения", "Network Connections", "Conexões de rede"), "ms-settings:network"),
        (pt!("Управление дисками", "Disk Management", "Gerenciamento de Disco"), "diskmgmt.msc"),
        (pt!("Управление компьютером", "Computer Management", "Gerenciamento do Computador"), "compmgmt.msc"),
        (pt!("Терминал", "Terminal", "Terminal"), "!term"),
        (pt!("Диспетчер задач", "Task Manager", "Gerenciador de Tarefas"), "taskmgr.exe"),
        (pt!("Параметры", "Settings", "Configurações"), "ms-settings:"),
        (pt!("Проводник", "File Explorer", "Explorador de Arquivos"), "shell:MyComputerFolder"),
        (pt!("Выполнить", "Run", "Executar"), "!run"),
        (pt!("Рабочий стол", "Desktop", "Área de trabalho"), "!desktop"),
    ];
    let power = [(pt!("Блокировка", "Lock", "Bloquear"), "!lock"), (pt!("Сон", "Sleep", "Suspender"), "!sleep"), (pt!("Перезагрузка", "Restart", "Reiniciar"), "!restart"), (pt!("Завершение работы", "Shut down", "Desligar"), "!shutdown")];
    let mut items = Vec::new();
    let mut targets = Vec::new();
    for (i, (label, to)) in tools.iter().chain(power.iter()).enumerate() {
        let it = fly::MItem::new(*label);
        items.push(if i == tools.len() { it.sep() } else { it });
        targets.push(*to);
    }
    let head = (null_mut(), "\u{E700}", pt!("Пуск", "Start", "Iniciar").to_string(), String::new());
    fly::menu(tip_cx(&bar_layout(bar), 0), Some(head), items, move |i| {
        let Some(&to) = targets.get(i) else { return };
        let quiet = |c: &mut Command| { let _ = c.creation_flags(NO_WINDOW).spawn(); };
        match to {
            "!term" => {
                let wt = std::env::var_os("LOCALAPPDATA").map(|b| PathBuf::from(b).join(r"Microsoft\WindowsApps\wt.exe")).filter(|p| p.is_file());
                open(&wide(if wt.is_some() { "wt.exe" } else { "powershell.exe" }));
            }
            "!run" => run_box(),
            "!desktop" => winrust_common::desktop::toggle(),
            "!lock" => quiet(Command::new("rundll32.exe").args(["user32.dll,LockWorkStation"])),
            "!sleep" => fly::sleep_now(),
            "!restart" => quiet(Command::new("shutdown").args(["/r", "/t", "0"])),
            "!shutdown" => quiet(Command::new("shutdown").args(["/s", "/t", "0"])),
            _ => open(&wide(to)),
        }
    });
}

/// Puts the open, not minimized windows side by side in the work area.
/// A window dropped with the pointer on the screen edge snaps (Windows 11 style): left / right edge = that half of the monitor's
/// work area, top edge = maximized. Only resizable windows; without Explorer nothing else does this.
unsafe extern "system" fn snap_proc(_: windows_sys::Win32::UI::Accessibility::HWINEVENTHOOK, _: u32, w: HWND, id: i32, _: i32, _: u32, _: u32) {
    if id != 0 || w.is_null() || IsWindowVisible(w) == 0 || GetWindowLongW(w, GWL_STYLE) as u32 & WS_THICKFRAME == 0 || IsZoomed(w) != 0 {
        return;
    }
    let mut pt: POINT = zeroed();
    GetCursorPos(&mut pt);
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(mon, &mut mi) == 0 {
        return;
    }
    let (m, a) = (mi.rcMonitor, mi.rcWork);
    let half = (a.right - a.left) / 2;
    if pt.y <= m.top + 1 {
        ShowWindow(w, SW_MAXIMIZE);
    } else if pt.x <= m.left + 1 {
        SetWindowPos(w, null_mut(), a.left, a.top, half, a.bottom - a.top, SWP_NOZORDER | SWP_NOACTIVATE);
    } else if pt.x >= m.right - 2 {
        SetWindowPos(w, null_mut(), a.left + half, a.top, half, a.bottom - a.top, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Win+1..9: opens the n-th app button's pin, or brings its window up (a second press on the only window minimizes it,
/// with several windows each press moves on to the next one).
unsafe fn win_num(n: usize) {
    let Some((wins, pin)) = BTNS.with_borrow(|b| b.get(n + 1).map(|b| (b.wins.clone(), b.pin))) else { return };
    if wins.is_empty() {
        if let Some(l) = pin.and_then(|p| PINS.with_borrow(|p2| p2.get(p).map(|x| x.lnk.clone()))) {
            open(&l);
        }
        return;
    }
    let i = wins.iter().position(|&w| w == GetForegroundWindow());
    let w = i.map_or(wins[0], |i| wins[(i + 1) % wins.len()]);
    if wins.len() == 1 && i.is_some() {
        ShowWindow(w, SW_MINIMIZE);
    } else {
        if IsIconic(w) != 0 {
            ShowWindow(w, SW_RESTORE);
        }
        force_fg(w);
    }
}

unsafe fn tile_windows() {
    let wins: Vec<HWND> = BTNS.with_borrow(|b| b.iter().flat_map(|b| b.wins.iter().copied()).filter(|&w| IsIconic(w) == 0).collect());
    if wins.is_empty() {
        return;
    }
    let mut wa: RECT = zeroed();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut _ as *mut _, 0);
    for &w in &wins {
        ShowWindow(w, SW_RESTORE); // a maximized window ignores tiling
    }
    TileWindows(null_mut(), MDITILE_VERTICAL, &wa, wins.len() as u32, wins.as_ptr());
}

unsafe fn click(h: i32, left: bool, mid: bool) {
    match h {
        SEARCH if left => {
            // our search (rs-launcher listens for Alt+Space); without it the Start panel's own search
            if std::env::var_os("ProgramFiles").is_some_and(|p| PathBuf::from(p).join(r"rs-search\rs-launcher.exe").is_file()) {
                if !open_launcher() {
                    keys(&[VK_MENU, VK_SPACE]);
                }
            } else {
                fly::toggle(fly::Kind::Start);
            }
        }
        // left: the language picker; right: straight to the next one (Win+Space is explorer's, gone under rs-shell)
        LANG if left => lang_menu(BAR.load(Relaxed) as HWND),
        LANG => next_lang(BAR.load(Relaxed) as HWND, false),
        WIFI_I => fly::toggle(if left { fly::Kind::Quick } else { fly::Kind::Wifi }), // right click: the network list
        VOL_I | BAT_I => fly::toggle(fly::Kind::Quick),
        CLOCK if left => fly::toggle(fly::Kind::Cal),
        GEAR => style_menu(),
        TAPP..=-900 => {
            let slot = (h - TAPP) as usize;
            if slot == 0 {
                if left {
                    fly_toggle();
                }
            } else if mid {
                if let Some(k) = bar_idx().get(slot - 1).and_then(|&i| TAPPS.with_borrow(|t| t.get(i).map(|x| x.key.clone()))) {
                    toggle_shown(&k); // back into the flyout
                }
            } else {
                let ti = bar_idx().get(slot - 1).and_then(|&i| TAPPS.with_borrow(|t| t.get(i).map(|x| (x.hwnd, x.uid, x.cb, x.ver))));
                ti.into_iter().for_each(|ti| tray_click(ti, left));
            }
        }
        0 if left => fly::toggle(fly::Kind::Start),
        0 => start_menu(),
        1.. => {
            let (wins, lnk) = BTNS.with_borrow(|b| b.get(h as usize).map(|b| (b.wins.clone(), b.pin.and_then(|p| PINS.with_borrow(|p2| p2.get(p).map(|x| x.lnk.clone()))))).unwrap_or_default());
            if left && wins.len() > 1 {
                previews::show(h);
                return;
            }
            previews::close();
            match (wins.first(), left) {
                // not running: launch the pinned app (a Store app may have updated since the pins were loaded)
                (None, true) => lnk.iter().for_each(|l| {
                    PINS.with_borrow_mut(|p| p.iter_mut().filter(|x| x.lnk == *l).for_each(|x| x.target = fix_msix_pin(l, &x.target).unwrap_or(std::mem::take(&mut x.target))));
                    open(l)
                }),
                (Some(&w), false) => close_window(w), // right / middle click
                (Some(&w), true) => {
                    // like the Windows taskbar: the active app's button minimizes it, a minimized one restores, any other raises
                    let fg = GetForegroundWindow();
                    if wins.contains(&fg) && IsIconic(fg) == 0 {
                        ShowWindow(fg, SW_MINIMIZE);
                    } else {
                        if IsIconic(w) != 0 {
                            ShowWindow(w, SW_RESTORE);
                        }
                        SetForegroundWindow(w);
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

#[repr(C)]
struct ShellHookInfo {
    hwnd: HWND,
    rc: RECT,
}

/// HSHELL_GETMINRECT: a window is minimizing / restoring and asks where its taskbar button is: the shrink animation
/// flies there instead of to the bottom left corner of the screen.
unsafe fn min_rect(info: *mut ShellHookInfo, bar: HWND) {
    let (w, l) = ((*info).hwnd, bar_layout(bar));
    let exe = exe_of(w);
    let i = BTNS.with_borrow(|b| b.iter().position(|b| b.wins.contains(&w)).or_else(|| b.iter().position(|b| !exe.is_empty() && b.wins.first().is_some_and(|&x| exe_of(x) == exe))));
    let x = match i {
        Some(i) => l.x0 + (i as i32 + 1) * (l.bw + l.gap),
        None => (l.x0 + l.apps.0) / 2, // no button (yet): the middle of the bar
    };
    if vert() {
        let left = bar_x() + sc(4);
        (*info).rc = RECT { left, top: x, right: left + bar_h() - sc(8), bottom: x + l.bw };
        return;
    }
    let (top, x) = (bar_top() + sc(4), x + bar_x_w().0);
    (*info).rc = RECT { left: x, top, right: x + l.bw, bottom: top + bar_h() - sc(8) };
}

/// Screen x of the middle of a bar element, for its tooltip and menus.
unsafe fn tip_cx(l: &Layout, h: i32) -> i32 {
    // along the bar: screen x for a bottom bar, screen y for a side bar
    (if vert() { monitors::bounds().top } else { bar_x_w().0 }) + match h {
        GEAR => sc(GEAR_X.0 + GEAR_X.1 / 2),
        SEARCH => l.x0 + l.bw / 2,
        CLOCK => (l.clock.0 + l.clock.1) / 2,
        LANG => l.sys.0 + sc(21),
        WIFI_I => l.sys.0 + sc(58),
        VOL_I => l.sys.0 + sc(90),
        BAT_I => l.sys.0 + sc(130),
        t if (TAPP..TAPP + 100).contains(&t) => l.apps.0 + (t - TAPP) * sc(24) + sc(12),
        i => l.x0 + (i + 1) * (l.bw + l.gap) + l.bw / 2,
    }
}

unsafe fn bar_layout(hwnd: HWND) -> Layout {
    let mut r: RECT = zeroed();
    GetClientRect(hwnd, &mut r);
    layout(if vert() { r.bottom } else { r.right })
}

/// Registers the bar as an appbar with explorer (again after explorer restarts: its list starts empty).
unsafe fn appbar_new(hwnd: HWND) {
    let mut ab: APPBARDATA = zeroed();
    ab.cbSize = size_of::<APPBARDATA>() as u32;
    ab.hWnd = hwnd;
    ab.uCallbackMessage = CALLBACK;
    SHAppBarMessage(ABM_NEW, &mut ab);
    EXP_TRAY.set(tray()[0]);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != 0 && msg == SH_MSG.get() {
        if wp == 5 && lp != 0 {
            min_rect(lp as *mut ShellHookInfo, hwnd); // HSHELL_GETMINRECT
            return 1;
        }
        let window = lp as HWND;
        match wp as u32 {
            0x8006 if !window.is_null() => { ATTENTION.with_borrow_mut(|a| { a.insert(window as isize); }); InvalidateRect(hwnd, null(), 0); }, // HSHELL_FLASH
            2 | 4 | 0x8004 if !window.is_null() => { ATTENTION.with_borrow_mut(|a| { a.remove(&(window as isize)); }); InvalidateRect(hwnd, null(), 0); },
            _ => {}
        }
        return 0;
    }
    if msg != 0 && msg == TB_MSG.get() {
        // also our own announce(): act only when explorer's taskbar is a new window (explorer restarted / came back)
        let t = tray()[0];
        if !t.is_null() && t != EXP_TRAY.get() {
            appbar_new(hwnd);
            hide_taskbar();
            place(hwnd);
        }
        return 0;
    }
    match msg {
        WM_PAINT => paint(hwnd),
        WM_ERASEBKGND => return 1,
        WM_TIMER if wp == 2 => {
            KillTimer(hwnd, 2);
            let h = HOT.get();
            if h != NONE && !fly::any_open() {
                if !previews::show(h) {
                    show_tip(tip_text(h), tip_cx(&bar_layout(hwnd), h));
                }
            }
        }
        WM_TIMER if wp == 6 => hide_tip(hwnd), // the volume readout after a wheel turn
        WM_TIMER if wp == DRAG_DWELL => drag_dwell(hwnd),
        dragdrop::DRAG_MSG => dragdrop::on_drag_msg(hwnd, wp, lp),
        WM_TIMER if wp == AIM => aim_settled(hwnd),
        WM_TIMER if wp == 3 => { fs_update(hwnd); monitors::sync_autohide(hwnd); },
        WM_TIMER if wp == 7 => {
            KillTimer(hwnd, 7);
            let (tid, before, next) = LANG_TRY.get();
            if GetKeyboardLayout(tid) as usize == before && !EXPLORER_UP.load(Relaxed) {
                // no explorer, so no system switcher to fall back on: ask the app's top-level window as well (some apps
                // only listen there, not on the focused child)
                PostMessageW(app_window(), WM_INPUTLANGCHANGEREQUEST, 0, next as isize);
            } else if GetKeyboardLayout(tid) as usize == before {
                let w = app_window();
                if GetForegroundWindow() != w {
                    force_fg(w); // Win+Space switches the window in front: put the app back there first
                }
                keys(&[VK_LWIN, VK_SPACE]); // the app ignored the request: the system switcher always works (with explorer)
            }
            InvalidateRect(hwnd, null(), 0); // the label shows the new language right away
        }
        WM_TIMER if wp == 4 => {
            render::tick(hwnd);
        }
        WM_TIMER if wp == 5 => bar_step(hwnd),
        WIN_START => fly::toggle(fly::Kind::Start),
        ALT_TAB => alt_tab(wp == 1),
        WIN_NUM => win_num(wp),
        WIN_X => start_menu(),
        NEXT_LANG => next_lang(hwnd, wp == 1),        ALT_UP => alt_done(wp == 1),
        SNIP if wp == 1 => screenshot_notice(hwnd),
        SNIP if wp == 2 => clip_notice(hwnd),
        SNIP => clip::start(),
        VOLKEY => {
            if wp == 2 { toggle_mute() } else { add_volume(if wp == 0 { 4 } else { -4 }) }
            KillTimer(hwnd, 2);
            show_tip(vol_tip(), tip_cx(&bar_layout(hwnd), VOL_I));
            SetTimer(hwnd, 6, 1200, None);
            InvalidateRect(hwnd, null(), 0);
        }
        WM_DROPFILES => on_drop(hwnd, wp as HDROP),
        WM_TIMER => {
            hide_taskbar_if_shown();
            refresh();
            place_widget_anchor(hwnd);
            // repaint (GDI+, the costly part) only when something shown changed; every 10th tick anyway as a safety net
            let (last, quiet) = SIG.get();
            let s = view_sig();
            if s != last || quiet >= 10 {
                SIG.set((s, 0));
                InvalidateRect(hwnd, null(), 0);
            } else {
                SIG.set((s, quiet + 1));
            }
        }
        WM_MOUSEMOVE => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = (lp >> 16) as i16 as i32;
            BUTTON_DRAG.with_borrow_mut(|d| if let Some(d) = d { if (x - d.start_x).abs() >= sc(4) || (y - d.start_y).abs() >= sc(4) { d.moved = true; } });
            let moving = BUTTON_DRAG.with_borrow(|d| d.as_ref().filter(|d| d.moved).map(|d| d.button.clone()));
            if let Some(from) = moving {
                if let Some(to) = drag_target(hwnd, x, y) { reorder_buttons(from, to); }
                hide_tip(hwnd);
                InvalidateRect(hwnd, null(), 0);
                return 0;
            }
            let h = hit(hwnd, x, y);
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            TrackMouseEvent(&mut tme);
            let mut screen = POINT { x, y };
            ClientToScreen(hwnd, &mut screen);
            let changed = HOT.replace(h) != h;
            let open = previews::button();
            if open != NONE && h == open {
                AIM_FROM.set(screen);
                if changed { KillTimer(hwnd, AIM); }
            } else if open != NONE && aiming(screen) {
                // crossing a neighbour on the way to the open previews: keep them; swap only once the pointer rests here
                SetTimer(hwnd, AIM, 250, None);
            } else if open != NONE {
                KillTimer(hwnd, AIM);
                previews::close();
                if h != NONE {
                    SetTimer(hwnd, 2, 60, None); // the previews were already up: the next ones follow at once
                }
            } else if changed && h != NONE {
                SetTimer(hwnd, 2, 450, None);
            }
            if changed {
                hide_tip(hwnd);
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_MOUSELEAVE => {
            hide_tip(hwnd);
            HOT.set(-1);
            InvalidateRect(hwnd, null(), 0);
        }
        WM_MOUSEWHEEL => {
            add_volume(if (wp >> 16) as i16 > 0 { 2 } else { -2 }); // wheel anywhere on the bar = volume
            press(VOL_I); // the speaker flashes so it is clear what the wheel changed
            KillTimer(hwnd, 2);
            if !fly::any_open() {
                show_tip(vol_tip(), tip_cx(&bar_layout(hwnd), VOL_I)); // and the level shows above it for a moment
                SetTimer(hwnd, 6, 1200, None);
            }
            InvalidateRect(hwnd, null(), 0);
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let x = (lp & 0xffff) as i16 as i32;
            let y = (lp >> 16) as i16 as i32;
            let h = hit(hwnd, x, y);
            if msg == WM_LBUTTONDOWN {
                if let Some(button) = button_key(h) {
                    BUTTON_DRAG.set(Some(ButtonDrag { button, start_x: x, start_y: y, moved: false }));
                    SetCapture(hwnd);
                    hide_tip(hwnd);
                    press(h);
                    InvalidateRect(hwnd, null(), 0);
                    return 0;
                }
            }
            let x = if vert() { (lp >> 16) as i16 as i32 } else { x }; // position along the bar
            hide_tip(hwnd);
            previews::close();
            if h != NONE {
                press(h);
            }
            if h == NONE && msg == WM_RBUTTONDOWN {
                fly::context_menu(x + if vert() { monitors::bounds().top } else { bar_x_w().0 }); // right click on an empty spot
            } else if h >= 1 && msg == WM_RBUTTONDOWN {
                app_menu(hwnd, h);
            } else {
                click(h, msg == WM_LBUTTONDOWN, msg == WM_MBUTTONDOWN);
            }
            InvalidateRect(hwnd, null(), 0);
        }
        WM_LBUTTONUP => {
            let drag = BUTTON_DRAG.take();
            if let Some(drag) = drag {
                ReleaseCapture();
                let target = hit(hwnd, (lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32);
                if drag.moved {
                    if let Some(to) = drag_target(hwnd, (lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32) { reorder_buttons(drag.button, to); }
                    save_button_order();
                } else if button_key(target).as_ref() == Some(&drag.button) {
                    click(target, true, false);
                }
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_CAPTURECHANGED => { if BUTTON_DRAG.take().is_some_and(|d| d.moved) { save_button_order(); } }
        CALLBACK => {
            if wp == ABN_FULLSCREENAPP as usize {
                fs_update(hwnd);
            } else if wp == ABN_POSCHANGED as usize {
                place(hwnd);
            }
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            monitors::update();
            if monitors::current().is_none() { PostMessageW(hwnd, WM_CLOSE, 0, 0); return 0; }
            SCALE.set(monitors::current().unwrap_or_else(winrust_common::screens::primary).dpi as f32/96.0);
            render::clear();previews::close();fly::close_now();hide_tip(hwnd);place(hwnd);
        }
        WM_DESTROY => {
            DeregisterShellHookWindow(hwnd);
            if !monitors::secondary() { monitors::stop_children(); }
            render::clear();
            clear_switcher_preview();
            previews::close();
            let mut ab: APPBARDATA = zeroed();
            ab.cbSize = size_of::<APPBARDATA>() as u32;
            ab.hWnd = hwnd;
            SHAppBarMessage(ABM_REMOVE, &mut ab);
            if monitors::current().is_some() && find_other("Shell_TrayWnd").is_null() { set_work_area(monitors::bounds().rect()); }
            if !monitors::secondary() {
                show_taskbar(OLD_STATE.get());
                forget_taskbar_state();
                DestroyWindow(HOST.replace(null_mut()));
            }
            if !monitors::secondary() { announce(); } // icons go back to explorer's tray
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

fn main() {
    monitors::configure();
    monitors::update();
    if monitors::current().is_none() { return; }
    unsafe {
        if std::env::args().any(|a| a == "--restore") {
            show_taskbar(saved_taskbar_state().unwrap_or(ABS_ALWAYSONTOP as usize));
            forget_taskbar_state();
            if find_other("Shell_TrayWnd").is_null() {
                for (_, screen) in monitors::displays() { set_work_area(screen.bounds.rect()); } // a killed bar's reserved strips
            }
            announce(); // a killed bar took its tray icons with it; apps re-register with explorer
            return;
        }
        if std::env::args().any(|a| a == "--shot") {
            SetProcessDPIAware();
            let (mut tok, mut inp): (usize, GdiplusStartupInput) = (0, zeroed());
            inp.GdiplusVersion = 1;
            GdiplusStartup(&mut tok, &inp, null_mut());
            screenshot();
            return;
        }
        // `topbar --preview quick|wifi`: one flyout on its own (no bar, no hooks), to look at a style change; the process is closed by hand
        if let Some(p) = std::env::args().skip_while(|a| a != "--preview").nth(1) {
            SetProcessDPIAware();
            let (mut tok, mut inp): (usize, GdiplusStartupInput) = (0, zeroed());
            inp.GdiplusVersion = 1;
            GdiplusStartup(&mut tok, &inp, null_mut());
            fly::init(GetModuleHandleW(null()));
            fly::PREVIEW.store(true, Relaxed);
            fly::toggle(if p == "wifi" { fly::Kind::Wifi } else { fly::Kind::Quick });
            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            return;
        }
        // Atomic single-instance guard (FindWindow alone raced when two launchers started us at once); the handle lives until exit.
        let m = windows_sys::Win32::System::Threading::CreateMutexW(null(), 0, wide(&monitors::mutex_name()).as_ptr());
        if m.is_null() || GetLastError() == ERROR_ALREADY_EXISTS  {
            return; // already running
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Without explorer nobody hides minimized windows: they sit as small caption stubs at the bottom left of the screen.
        // ARW_HIDE moves them off screen (this session only: fWinIni 0 does not touch the saved setting).
        let mut mm: MINIMIZEDMETRICS = zeroed();
        mm.cbSize = size_of::<MINIMIZEDMETRICS>() as u32;
        if SystemParametersInfoW(SPI_GETMINIMIZEDMETRICS, mm.cbSize, &mut mm as *mut _ as *mut _, 0) != 0 {
            mm.iArrange |= ARW_HIDE as i32;
            SystemParametersInfoW(SPI_SETMINIMIZEDMETRICS, mm.cbSize, &mut mm as *mut _ as *mut _, 0);
        }
        let (mut gtok, mut gin): (usize, GdiplusStartupInput) = (0, zeroed());
        gin.GdiplusVersion = 1;
        GdiplusStartup(&mut gtok, &gin, null_mut()); // anti-aliased shapes; fill() falls back to GDI if this failed
        TB_MSG.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
        SH_MSG.set(RegisterWindowMessageW(wide("SHELLHOOK").as_ptr()));
        SetProcessDPIAware();
        let dc = GetDC(null_mut());
        SCALE.set(monitors::current().unwrap().dpi as f32 / 96.0);
        ReleaseDC(null_mut(), dc);
        SHOWN.set(std::fs::read_to_string(appdata_file("topbar-tray.txt")).ok().map(|s| s.lines().map(str::to_string).collect()));
        load_pins();
        fly::init(GetModuleHandleW(null()));
        thread::spawn(fly::load_apps);
        if !monitors::secondary() { thread::spawn(winrust_common::mem::auto_loop); } // standby purge when memory runs short, switched on from the task manager's Speed page
        let hi = GetModuleHandleW(null());
        let class = wide(if monitors::secondary() { "topbar-secondary" } else { "topbar" });
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: class.as_ptr(), ..zeroed() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED, class.as_ptr(), class.as_ptr(), WS_POPUP, 0, 0, monitors::bounds().width(), bar_h(), null_mut(), null_mut(), hi, null());
        let anchor_class = wide("WinRustClaudeAnchor");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: hi, lpszClassName: anchor_class.as_ptr(), ..zeroed() });
        WIDGET_ANCHOR.set(CreateWindowExW(0, anchor_class.as_ptr(), null(), WS_CHILD, 0, 0, 300, 46, hwnd, null_mut(), hi, null()));
        let bounds_class = wide("WinRustButtonBounds");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: hi, lpszClassName: bounds_class.as_ptr(), ..zeroed() });
        BUTTON_BOUNDS.set(CreateWindowExW(0, bounds_class.as_ptr(), null(), WS_CHILD, 0, 0, 0, 0, hwnd, null_mut(), hi, null()));
        // Our own Shell_TrayWnd (hidden, topmost, so apps find it before explorer's): apps register their tray icons here.
        if !monitors::secondary() {
        let tc = wide("Shell_TrayWnd");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(tray_proc), hInstance: hi, lpszClassName: tc.as_ptr(), ..zeroed() });
        HOST.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, tc.as_ptr(), null(), WS_POPUP, 0, 0, 0, 0, null_mut(), null_mut(), hi, null()));
        // The bar may run elevated while apps and explorer do not; UIPI would drop their messages to us (icon data, appbar callbacks).
        ChangeWindowMessageFilterEx(HOST.get(), WM_COPYDATA, MSGFLT_ALLOW, null_mut());
        }
        ChangeWindowMessageFilterEx(hwnd, CALLBACK, MSGFLT_ALLOW, null_mut());
        ChangeWindowMessageFilterEx(hwnd, TB_MSG.get(), MSGFLT_ALLOW, null_mut()); // explorer restarted (it runs unelevated)
        // files dragged from a normal-rights app onto the (elevated) bar: Start button = add to Start, elsewhere = pin
        DragAcceptFiles(hwnd, 1);
        for m in [WM_DROPFILES, 0x49 /* WM_COPYGLOBALDATA */, WM_COPYDATA] {
            ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, null_mut());
        }
        dragdrop::init(hwnd); // drags from other apps held over a window button bring the window forward
        let fc = wide("topbar_trayfly");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(fly_proc), hInstance: hi, hCursor: LoadCursorW(null_mut(), IDC_ARROW), lpszClassName: fc.as_ptr(), ..zeroed() });
        TRAYFLY.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED, fc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        let tipc = wide("topbar_tip");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(tip_proc), hInstance: hi, lpszClassName: tipc.as_ptr(), ..zeroed() });
        TIPWND.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, tipc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        let swc = wide("topbar_alttab");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(sw_proc), hInstance: hi, lpszClassName: swc.as_ptr(), ..zeroed() });
        SWWND.set(CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, swc.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), hi, null()));
        if !monitors::secondary() { OLD_STATE.set(remember_taskbar_state()); }
        appbar_new(hwnd);
        // Without explorer nobody is the "taskman" window, so Windows treats minimized windows as loose icons and leaves
        // them as caption stubs on the desktop. Becoming that window (what explorer's taskbar does) makes them hide properly
        // and gets us HSHELL_GETMINRECT. Only when explorer's taskbar is absent: with it running its own registration stays.
        if !monitors::secondary() && find_other("Shell_TrayWnd").is_null() {
            if let Some(f) = GetProcAddress(GetModuleHandleW(wide("user32.dll").as_ptr()), b"SetTaskmanWindow\0".as_ptr()) {
                std::mem::transmute::<_, unsafe extern "system" fn(HWND) -> i32>(f)(hwnd);
            }
        }
        RegisterShellHookWindow(hwnd);
        hide_taskbar();
        place(hwnd);
        BAR.store(hwnd as isize, Relaxed);
        refresh();
        if !monitors::secondary() { announce(); } // apps already running re-add their icons to us
        SetTimer(hwnd, 1, 500, None);
        bar_anim(hwnd); // the bar slides in (it starts hidden above the screen)
        SetTimer(hwnd, 3, 250, None); // fullscreen watch
        if !monitors::secondary() {
        windows_sys::Win32::UI::Accessibility::SetWinEventHook(0x000B, 0x000B, null_mut(), Some(snap_proc), 0, 0, 0);
        kbhook::spawn(); }
        monitors::reconcile();
        let mut m: MSG = zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn previews_stay_while_the_pointer_heads_for_them() {
        use super::{POINT, RECT, in_aim};
        let bar = RECT { left: 0, top: 1040, right: 1920, bottom: 1080 };
        let popup = RECT { left: 400, top: 840, right: 900, bottom: 1032 }; // above the button at x 640
        let from = POINT { x: 640, y: 1050 };
        assert!(in_aim(from, POINT { x: 700, y: 1044 }, popup, bar, 12), "diagonal over the right neighbour, toward the cards");
        assert!(in_aim(from, POINT { x: 580, y: 1045 }, popup, bar, 12), "diagonal over the left neighbour");
        assert!(!in_aim(from, POINT { x: 700, y: 1055 }, popup, bar, 12), "sideways along the bar: the neighbour's previews");
        assert!(!in_aim(from, POINT { x: 1000, y: 1041 }, popup, bar, 12), "past the popup's far edge");
        assert!(!in_aim(from, from, popup, bar, 12), "no movement");
        let side = RECT { left: 0, top: 0, right: 48, bottom: 1080 }; // bar on the left edge, popup to its right
        let popup = RECT { left: 56, top: 300, right: 300, bottom: 700 };
        assert!(in_aim(POINT { x: 20, y: 500 }, POINT { x: 40, y: 540 }, popup, side, 12));
        assert!(!in_aim(POINT { x: 20, y: 500 }, POINT { x: 20, y: 560 }, popup, side, 12));
    }

    #[test]
    fn squirrel_groups_only_the_updater_app() {
        let identity = (r"c:\users\a\discord".to_string(), "discord.exe".to_string());
        assert!(super::squirrel_matches(&identity, r"c:\users\a\discord\app-1.0.9269\discord.exe"));
        assert!(!super::squirrel_matches(&identity, r"c:\users\a\discord-other\app-1\discord.exe"));
        assert!(!super::squirrel_matches(&identity, r"c:\users\a\discord\app-1\other.exe"));
    }
    #[test]
    fn switcher_window_processes_pointer_events() {
        let _guard = super::NATIVE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            use super::*;
            let instance = GetModuleHandleW(null());
            let name = wide("winrust_switcher_pointer_test");
            let class = WNDCLASSW { lpfnWndProc: Some(sw_proc), hInstance: instance, lpszClassName: name.as_ptr(), ..zeroed() };
            assert_ne!(RegisterClassW(&class), 0);
            let popup = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, name.as_ptr(), null(), WS_POPUP, 0, 0, 400, 200, null_mut(), null_mut(), instance, null());
            assert!(!popup.is_null());
            let previous = SWWND.replace(popup);
            SW.set((vec![null_mut(), null_mut()], 0));
            SWITCHING.store(true, Relaxed);
            assert_eq!(SendMessageW(popup, WM_MOUSEACTIVATE, 0, 0), MA_NOACTIVATE as isize);
            let xy = ((sc(SW_PAD + 5) as isize) << 16) | 250;
            let mut screen = POINT { x: 250, y: sc(SW_PAD + 5) };
            ClientToScreen(popup, &mut screen);
            SW_START_POINTER.set(Some((screen.x, screen.y)));
            SendMessageW(popup, WM_MOUSEMOVE, 0, xy);
            assert_eq!(SW.with_borrow(|(_, selected)| *selected), 0, "stationary pointer must not replace the keyboard selection");
            SW_START_POINTER.set(None);
            SendMessageW(popup, WM_MOUSEMOVE, 0, xy);
            assert_eq!(SW.with_borrow(|(_, selected)| *selected), 1, "hover must reach the switcher window procedure");
            SendMessageW(popup, WM_LBUTTONUP, 0, xy);
            assert!(!SWITCHING.load(Relaxed));
            assert!(SW.with_borrow(|(windows, _)| windows.is_empty()));
            DestroyWindow(popup);
            UnregisterClassW(name.as_ptr(), instance);
            SWWND.set(previous);
        }
    }
    #[test]
    fn switcher_pointer_respects_card_boundaries() {
        use super::switcher_hit;
        assert_eq!(switcher_hit(14, 14, 328, 14, 76, 3), Some(0));
        assert_eq!(switcher_hit(114, 40, 328, 14, 76, 3), Some(1));
        assert_eq!(switcher_hit(314, 40, 328, 14, 76, 3), None);
        assert_eq!(switcher_hit(20, 90, 328, 14, 76, 3), None);
        assert_eq!(switcher_hit(20, 20, 328, 14, 76, 0), None);
    }

    #[test]
    fn widget_reservation_shrinks_buttons_only_when_they_do_not_fit() {
        assert_eq!(super::button_width(1200, 20, 4, 16, 44), 44);
        assert_eq!(super::button_width(1000, 20, 4, 16, 44), 44);
        assert_eq!(super::button_width(700, 20, 4, 16, 44), 31);
        assert_eq!(super::button_width(100, 20, 4, 16, 44), 16);
    }
    #[test]
    fn framed_maximized_windows_are_not_fullscreen() {
        assert!(super::ordinary_maximized(true, super::WS_CAPTION));
        assert!(super::ordinary_maximized(true, super::WS_THICKFRAME));
        assert!(!super::ordinary_maximized(false, super::WS_CAPTION));
        assert!(!super::ordinary_maximized(true, 0));
    }
    #[test]
    fn protected_game_detection_does_not_match_regular_windows() {
        assert!(super::protected_game_class("RiotWindowClass"));
        assert!(!super::protected_game_class("Chrome_WidgetWin_1"));
        assert!(super::protected_candidate(false, true, false));
        assert!(!super::protected_candidate(false, true, true));
        assert!(super::protected_candidate(true, false, true));
        assert!(!super::protected_candidate(false, false, false));
    }
    #[test]
    fn reorder_items_in_both_directions_and_ignore_invalid_indices() {
        let mut items = vec!["a", "b", "c"];
        assert!(super::move_item(&mut items, 0, 2));
        assert_eq!(items, ["b", "c", "a"]);
        assert!(super::move_item(&mut items, 2, 0));
        assert_eq!(items, ["a", "b", "c"]);
        assert!(!super::move_item(&mut items, 0, 9));
        assert!(!super::move_item(&mut items, 1, 1));
    }
    #[test]
    fn pinned_and_running_items_can_be_reordered_together() {
        use super::DragButton::{Pin, Window};
        let mut items = vec![Pin(vec![1]), Window(42), Pin(vec![2])];
        assert!(super::move_item(&mut items, 0, 1));
        assert!(matches!(items.as_slice(), [Window(42), Pin(_), Pin(_)]));
        assert!(super::move_item(&mut items, 2, 0));
        assert!(matches!(items.as_slice(), [Pin(_), Window(42), Pin(_)]));
    }
    #[test]
    fn drag_accepts_gaps_and_edges_without_targeting_start() {
        assert_eq!(super::drag_slot(208, 100, 40, 4, 5, 400), Some(1));
        assert_eq!(super::drag_slot(232, 100, 40, 4, 5, 400), Some(2));
        assert_eq!(super::drag_slot(399, 100, 40, 4, 5, 400), Some(4));
        assert_eq!(super::drag_slot(400, 100, 40, 4, 5, 400), None);
    }
    #[test]
    fn widget_can_move_left_without_resizing_buttons() {
        assert_eq!(super::row_origin(300, 50, 200, 500, 1000, 8), 300);
        assert_eq!(super::row_origin(300, 180, 200, 500, 1000, 8), 388);
        assert_eq!(super::row_origin(300, 500, 200, 500, 1000, 8), 300);
    }
    #[test]
    fn only_the_proven_auto_created_explorer_pin_is_hidden() {
        use super::redundant_auto_explorer_pin as hidden;
        use std::time::{Duration, UNIX_EPOCH};
        let t = UNIX_EPOCH + Duration::from_secs(100);
        let path = r"c:\program files\rust-explorer\rust-explorer.exe";
        assert!(hidden(path, "Rust-explorer.lnk", true, Some(t), Some(t + Duration::from_secs(1))));
        assert!(!hidden(path, "Rust-explorer.lnk", false, Some(t), Some(t)));
        assert!(!hidden(path, "Rust-explorer.lnk", true, None, Some(t)));
        assert!(!hidden(path, "Rust-explorer.lnk", true, Some(t), Some(t + Duration::from_secs(3))));
        assert!(!hidden(path, "My Explorer.lnk", true, Some(t), Some(t)));
    }
    #[test]
    fn file_manager_windows_belong_to_the_file_explorer_pin() {
        use super::as_pinned_exe;
        let (rx, ex) = (r"c:\program files\rust-explorer\rust-explorer.exe", r"c:\windows\explorer.exe");
        assert_eq!(as_pinned_exe(rx, ex, true), ex); // the pin the user clicks gets the windows
        assert_eq!(as_pinned_exe(rx, ex, false), rx); // no such pin: the file manager's own pin keeps them
        assert_eq!(as_pinned_exe(r"c:\tools\other.exe", ex, true), r"c:\tools\other.exe");
    }

    #[test]
    fn fullscreen_geometry_distinguishes_maximized_and_other_monitor(){
        use super::*;
        let primary=RECT{left:0,top:0,right:1920,bottom:1080};
        assert!(covers_bar_monitor(primary,primary,true,false));
        assert!(!covers_bar_monitor(RECT{bottom:1040,..primary},primary,true,false));
        assert!(!covers_bar_monitor(primary,primary,false,false));
        let left=RECT{left:-1920,top:-200,right:0,bottom:880};
        assert!(covers_bar_monitor(left,left,true,false));
        assert!(!covers_bar_monitor(RECT{left:-1800,..left},left,true,false));
        // a borderless-window game that kept its caption style (Dota 2): exactly the monitor is fullscreen ...
        assert!(covers_bar_monitor(primary,primary,true,true));
        assert!(covers_bar_monitor(RECT{right:1921,..primary},primary,true,true));
        assert!(!covers_bar_monitor(RECT{right:1922,..primary},primary,true,true));
        // ... a framed window overhanging the monitor, or leaving the bar's strip, is not (#88)
        assert!(!covers_bar_monitor(RECT{left:-8,top:-8,right:1928,bottom:1088},primary,true,true));
        assert!(!covers_bar_monitor(RECT{bottom:1032,..primary},primary,true,true));
        assert!(!covers_bar_monitor(primary,primary,false,true));
    }

    #[test]
    fn native_fullscreen_hides_only_the_panel_on_its_monitor(){
        use super::*;let _guard=NATIVE_TEST.lock().unwrap();unsafe{
            let screens=winrust_common::screens::all();let main=winrust_common::screens::primary();
            let hi=GetModuleHandleW(null());let class=wide("STATIC");
            let bar=CreateWindowExW(WS_EX_TOOLWINDOW|WS_EX_NOACTIVATE,class.as_ptr(),null(),WS_POPUP,main.bounds.left,main.bounds.bottom-40,main.bounds.width(),40,null_mut(),null_mut(),hi,null());
            let full=CreateWindowExW(WS_EX_TOOLWINDOW|WS_EX_NOACTIVATE,class.as_ptr(),null(),WS_POPUP,main.bounds.left,main.bounds.top,main.bounds.width(),main.bounds.height(),null_mut(),null_mut(),hi,null());
            assert!(!bar.is_null()&&!full.is_null());
            assert!(!fullscreen_window(full,bar),"hidden windows are not active fullscreen content");
            ShowWindow(full,SW_SHOWNOACTIVATE);
            assert!(fullscreen_window(full,bar),"fullscreen must be detected independently of the auto-hide setting");
            SetWindowPos(full,null_mut(),main.work.left,main.work.top,main.work.width(),main.work.height()-40,SWP_NOACTIVATE|SWP_NOZORDER);
            assert!(!fullscreen_window(full,bar));
            if let Some(other)=screens.iter().find(|s|!s.primary){
                SetWindowPos(full,null_mut(),other.bounds.left,other.bounds.top,other.bounds.width(),other.bounds.height(),SWP_NOACTIVATE|SWP_NOZORDER);
                assert!(!fullscreen_window(full,bar),"fullscreen on the second monitor must leave the primary panel alone");
            }
            DestroyWindow(full);DestroyWindow(bar);
        }
    }

    #[test]
    #[ignore = "local taskbar painting measurement"]
    fn taskbar_paint_cost() {
        use super::*;
        let _guard = NATIVE_TEST.lock().unwrap();
        unsafe extern "system" fn test_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if m == WM_PAINT { unsafe { paint(h) }; 0 } else { unsafe { DefWindowProcW(h, m, w, l) } }
        }
        unsafe {
            let mut token = 0;
            let input = GdiplusStartupInput { GdiplusVersion: 1, ..zeroed() };
            GdiplusStartup(&mut token, &input, null_mut());
            let hi = GetModuleHandleW(null());
            let cls = wide("WinRustPaintCostTest");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(test_proc), hInstance: hi, lpszClassName: cls.as_ptr(), ..zeroed() });
            let h = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, cls.as_ptr(), null(), WS_POPUP, 40, 40, 1200, 52, null_mut(), null_mut(), hi, null());
            assert!(!h.is_null());
            ShowWindow(h, SW_SHOWNOACTIVATE);
            let start = std::time::Instant::now();
            for _ in 0..240 { RedrawWindow(h, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW); }
            println!("240 taskbar paints: {:?}", start.elapsed());
            DestroyWindow(h);
            windows_sys::Win32::Graphics::GdiPlus::GdiplusShutdown(token);
        }
    }

    #[test]
    fn version_four_tray_receives_button_and_double_click_events() {
        use super::*;
        let _guard = NATIVE_TEST.lock().unwrap();
        unsafe {
            let hi = GetModuleHandleW(null());
            let cls = wide("WinRustTrayCallbackTest");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: hi, lpszClassName: cls.as_ptr(), ..zeroed() });
            let hwnd = CreateWindowExW(0, cls.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), hi, null());
            assert!(!hwnd.is_null());
            TRAY_LAST_CLICK.set((0, 0, 0));
            let callback = WM_APP + 102;
            tray_click((hwnd, 7, callback, 4), true);
            tray_click((hwnd, 7, callback, 4), true);
            tray_click((hwnd, 7, callback, 4), false);
            let mut message: MSG = zeroed();
            let mut events = Vec::new();
            while PeekMessageW(&mut message, hwnd, callback, callback, PM_REMOVE) != 0 {
                events.push(message.lParam as u32 & 0xffff);
            }
            DestroyWindow(hwnd);
            assert_eq!(events, vec![WM_LBUTTONDOWN, WM_LBUTTONUP, 0x400, WM_LBUTTONDOWN, WM_LBUTTONUP, 0x400, WM_LBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]);
        }
    }
    #[test]
    fn tray_right_click_stays_open_while_the_app_menu_takes_focus() {
        use super::*;
        let _guard = NATIVE_TEST.lock().unwrap();
        unsafe {
            struct TestTray(Vec<HWND>);
            impl Drop for TestTray { fn drop(&mut self) { unsafe {
                TAPPS.set(vec![]);
                TRAY_MENU_OWNER.set(null_mut());
                TRAYFLY.set(null_mut());
                BAR.store(0, Relaxed);
                for &w in &self.0 { DestroyWindow(w); }
            }}}
            let hi = GetModuleHandleW(null());
            let cls = wide("WinRustTrayContextTest");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(fly_proc), hInstance: hi, lpszClassName: cls.as_ptr(), ..zeroed() });
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, cls.as_ptr(), null(), WS_POPUP,
                0, 0, 260, 120, null_mut(), null_mut(), hi, null());
            assert!(!hwnd.is_null());
            let _owned = TestTray(vec![hwnd]);
            TRAYFLY.set(hwnd);
            BAR.store(hwnd as isize, Relaxed);
            SHOWN.set(Some(vec![]));
            TAPPS.set(vec![TIcon { hwnd, uid: 1, guid: [0; 16], icon: null_mut(), cb: WM_APP + 99, ver: 4, hidden: false, tip: "Test app".into(), key: "test-app".into() }]);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let point = sc(20) as isize | ((sc(20) as isize) << 16);
            SendMessageW(hwnd, WM_RBUTTONDOWN, 0, point);
            assert_ne!(IsWindowVisible(hwnd), 0, "right click must leave the overflow visible");
            assert_eq!(TRAY_MENU_OWNER.get(), hwnd);
            SendMessageW(hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0);
            assert_ne!(IsWindowVisible(hwnd), 0, "the application's menu may take focus without hiding the tray");
            SendMessageW(hwnd, WM_LBUTTONDOWN, 0, point);
            assert_eq!(IsWindowVisible(hwnd), 0, "a normal app-opening click still closes the tray");
        }
    }
    #[test]
    fn network_icon_state() {
        use super::{INET, Link, WIFI, arcs_lit, net};
        let at = |q: i32, inet: bool| {
            WIFI.set(q);
            INET.set(inet);
            net()
        };
        assert!(at(80, true) == Link::Wifi(80));
        assert!(at(80, false) == Link::NoInternet(80)); // wifi without a way out: the warning icon
        assert!(at(-1, true) == Link::Cable);
        assert!(at(-1, false) == Link::Offline); // nothing at all: the crossed-out wifi icon
        assert_eq!((arcs_lit(0), arcs_lit(40), arcs_lit(100)), (1, 2, 3));
    }

    #[test]
    fn mix_blends() {
        assert_eq!(super::mix(super::rgb(0, 0, 0), super::rgb(200, 100, 50), 0.0), super::rgb(0, 0, 0));
        assert_eq!(super::mix(super::rgb(0, 0, 0), super::rgb(200, 100, 50), 1.0), super::rgb(200, 100, 50));
        assert_eq!(super::mix(super::rgb(0, 0, 0), super::rgb(200, 100, 50), 0.5), super::rgb(100, 50, 25));
    }

    #[test]
    fn msix_family_from_package_path() {
        let f = super::msix_family(r"C:\Program Files\WindowsApps\Claude_5.11492.5.0_x64__pzs8sxrjxfjjc\app\claude.exe");
        assert_eq!(f, Some(("claude_pzs8sxrjxfjjc".into(), r"app\claude.exe".into())));
        assert_eq!(super::msix_family(r"C:\Program Files\Steam\steam.exe"), None);
    }
    #[test]
    fn known_packaged_apps_use_the_confirmed_windows_app_ids() {
        assert_eq!(super::known_packaged_app(r"C:\Windows\SystemApps\Microsoft.Windows.SecHealthUI_cw5n1h2txyewy\SecHealthUI.exe"), Some("Microsoft.Windows.SecHealthUI_cw5n1h2txyewy!SecHealthUI"));
        assert_eq!(super::known_packaged_app(r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.25.3131.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe"), Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"));
        assert_eq!(super::known_packaged_app(r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2645.101.0_x64__cv1g1gvanyjgm\WhatsApp.Root.exe"), Some("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"));
        assert_eq!(super::known_packaged_app(r"C:\Other\unknown.exe"), None);
    }
    #[test]
    fn windows_security_shell_item_provides_an_icon_when_installed() {
        let exe = std::path::Path::new(r"C:\Windows\SystemApps\Microsoft.Windows.SecHealthUI_cw5n1h2txyewy\SecHealthUI.exe");
        if !exe.exists() { return; }
        unsafe {
            let _ = super::CoInitializeEx(None, super::COINIT_APARTMENTTHREADED);
            let icon = super::item_icon(r"shell:AppsFolder\Microsoft.Windows.SecHealthUI_cw5n1h2txyewy!SecHealthUI", 24);
            assert!(!icon.is_null(), "Windows Security shell item should expose an icon");
            super::DestroyIcon(icon);
        }
    }

    #[test]
    fn stale_claude_pin_resolves_to_installed_version() {
        // real system check: skipped where the Claude package is not installed (CI)
        let old = r"c:\program files\windowsapps\claude_5.11492.5.0_x64__pzs8sxrjxfjjc\app\claude.exe";
        // The repair function deliberately does nothing when the target is still valid.
        if std::path::Path::new(old).exists() { return; }
        let Some((fam, _)) = super::msix_family(old) else { panic!() };
        let mut n = 0u32;
        let mut len = 0u32;
        unsafe { windows_sys::Win32::Storage::Packaging::Appx::GetPackagesByPackageFamily(super::wide(&fam).as_ptr(), &mut n, std::ptr::null_mut(), &mut len, std::ptr::null_mut()) };
        if n == 0 {
            return;
        }
        let tmp = std::env::temp_dir().join("topbar-msix-test.lnk");
        let _ = std::fs::remove_file(&tmp);
        unsafe {
            use windows::Win32::System::Com::*;
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let sl: windows::Win32::UI::Shell::IShellLinkW = CoCreateInstance(&windows::Win32::UI::Shell::ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            sl.SetPath(windows::core::PCWSTR(super::wide(old).as_ptr())).unwrap();
            windows::core::Interface::cast::<IPersistFile>(&sl).unwrap().Save(windows::core::PCWSTR(super::wide(&tmp.to_string_lossy()).as_ptr()), true).unwrap();
            let lnk = super::wide(&tmp.to_string_lossy());
            let new = super::fix_msix_pin(&lnk, old).expect("re-pointed");
            assert!(std::path::Path::new(&new).exists() && new.ends_with(r"\app\claude.exe"), "{new}");
            assert_eq!(super::lnk_target(&lnk), new);
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod env_tests {
    #[test]
    fn expands_known_variables_only() {
        let windir = std::env::var("windir").unwrap();
        assert_eq!(super::expand_env(r"%windir%\explorer.exe"), format!(r"{windir}\explorer.exe"));
        assert_eq!(super::expand_env(r"%no_such_var_x%\a.exe"), r"%no_such_var_x%\a.exe");
        assert_eq!(super::expand_env("100% sure"), "100% sure");
    }
}
