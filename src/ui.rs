//! Tray icon and the Opti-Offloader window (native Win32, no web runtime). Direction contract:
//! `.impeccable/surfaces/src-ui-rs.md` (Claude x Windows): Windows owns the structure,
//! Claude owns the voice. Owner-drawn real BUTTON controls (Tab, Enter/Space, Esc hides),
//! sizes scale with the window DPI, theme follows the Windows app theme, High Contrast
//! falls back to system colours.
//!
//! A real window with a taskbar button, moved by its header, in two sizes: compact (one
//! 360-dip page: Main, Apps or Settings) and full (the three pages side by side as columns).
//! It only draws and forwards clicks: the agent owns the state, hands a `View` to
//! `set_view`, and receives commands as `WM_UICMD` (wParam = command id, lParam = argument).

use crate::prefs::{Choice, Mode};
use crate::sys::wide;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::time::Instant;

pub const WM_TRAY: u32 = 0x8001;
pub const WM_OPEN: u32 = 0x8002;
pub const WM_AIDONE: u32 = 0x8003;
pub const WM_UICMD: u32 = 0x8004;
pub const WM_REVIEWDONE: u32 = 0x8005;
pub const WM_BLOATDONE: u32 = 0x8006;

pub const CMD_MODE_PASSIVE: usize = 101;
pub const CMD_MODE_NORMAL: usize = 102;
pub const CMD_MODE_AI: usize = 103;
pub const CMD_MODE_AGGRESSIVE: usize = 104;
pub const CMD_PAGE_APPS: usize = 110;
pub const CMD_PAGE_SETTINGS: usize = 111;
pub const CMD_RELAUNCH: usize = 112;
const CMD_BACK: usize = 113;
pub const CMD_REVIEW: usize = 114;
/// Window chrome: handled here, never posted to the agent.
const CMD_EXPAND: usize = 115;
const CMD_CLOSE: usize = 116;
/// 130 + index: settings toggles in `View::settings` order.
pub const CMD_SETTING: usize = 130;
pub const SETTING_LABELS: [&str; 5] = [
    "Start at sign-in",
    "Move background apps to the iGPU",
    "Close idle bloat (your Stay closed apps)",
    "AI Workload also pauses games",
    "Hotkeys: Ctrl+Alt+F9 and F12",
];
/// 200 + visible slot: the Apps page rows; the agent gets the app index in lParam.
pub const CMD_APP: usize = 200;
pub const CMD_EXIT: usize = 190;
pub const CMD_OPEN: usize = 191;
const IDCANCEL: usize = 2;
/// App row buttons: the full window shows as many as fit, the compact Apps page 10.
const APP_SLOTS: usize = 24;
const COMPACT_SLOTS: usize = 10;
/// The segmented control; AI Workload is the wide bar under it.
const SEGMENTS: [(usize, Mode); 3] =
    [(CMD_MODE_PASSIVE, Mode::Passive), (CMD_MODE_NORMAL, Mode::Normal), (CMD_MODE_AGGRESSIVE, Mode::Aggressive)];

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(wc: *const WndClass) -> u16;
    fn CreateWindowExW(
        ex: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: isize,
        menu: isize, inst: isize, param: *const c_void,
    ) -> isize;
    fn DefWindowProcW(h: isize, msg: u32, w: usize, l: isize) -> isize;
    fn CallWindowProcW(prev: isize, h: isize, msg: u32, w: usize, l: isize) -> isize;
    fn SetWindowLongPtrW(h: isize, index: i32, v: isize) -> isize;
    fn SendMessageW(h: isize, msg: u32, w: usize, l: isize) -> isize;
    fn ShowWindow(h: isize, cmd: i32) -> i32;
    fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn MoveWindow(h: isize, x: i32, y: i32, w: i32, hh: i32, repaint: i32) -> i32;
    fn GetWindowRect(h: isize, rc: *mut Rect) -> i32;
    fn ScreenToClient(h: isize, pt: *mut Point) -> i32;
    fn SetForegroundWindow(h: isize) -> i32;
    fn GetForegroundWindow() -> isize;
    fn IsWindowVisible(h: isize) -> i32;
    fn IsWindowEnabled(h: isize) -> i32;
    fn IsIconic(h: isize) -> i32;
    fn InvalidateRect(h: isize, rc: *const Rect, erase: i32) -> i32;
    fn BeginPaint(h: isize, ps: *mut PaintStruct) -> isize;
    fn EndPaint(h: isize, ps: *const PaintStruct) -> i32;
    fn GetClientRect(h: isize, rc: *mut Rect) -> i32;
    fn FillRect(dc: isize, rc: *const Rect, brush: isize) -> i32;
    fn DrawTextW(dc: isize, text: *const u16, len: i32, rc: *mut Rect, fmt: u32) -> i32;
    fn SetWindowTextW(h: isize, text: *const u16) -> i32;
    fn EnableWindow(h: isize, enable: i32) -> i32;
    fn SetFocus(h: isize) -> isize;
    fn SetTimer(h: isize, id: usize, ms: u32, f: *const c_void) -> usize;
    fn KillTimer(h: isize, id: usize) -> i32;
    fn IsDialogMessageW(dlg: isize, msg: *mut c_void) -> i32;
    fn PostMessageW(h: isize, msg: u32, w: usize, l: isize) -> i32;
    fn GetDpiForWindow(h: isize) -> u32;
    fn SystemParametersInfoW(action: u32, param: u32, pv: *mut c_void, ini: u32) -> i32;
    fn MonitorFromPoint(pt: Point, flags: u32) -> isize;
    fn GetMonitorInfoW(mon: isize, mi: *mut MonitorInfo) -> i32;
    fn GetCursorPos(pt: *mut Point) -> i32;
    fn TrackMouseEvent(t: *mut TrackMouse) -> i32;
    fn CreatePopupMenu() -> isize;
    fn AppendMenuW(menu: isize, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(menu: isize, flags: u32, x: i32, y: i32, reserved: i32, h: isize, rc: *const Rect) -> i32;
    fn DestroyMenu(menu: isize) -> i32;
    fn CreateIconIndirect(ii: *const IconInfo) -> isize;
    fn DestroyIcon(icon: isize) -> i32;
    fn GetSystemMetricsForDpi(index: i32, dpi: u32) -> i32;
    fn LoadCursorW(inst: isize, name: *const u16) -> isize;
    fn GetSysColor(index: i32) -> u32;
    fn GetFocus() -> isize;
    fn GetDlgCtrlID(h: isize) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateFontW(
        h: i32, w: i32, esc: i32, orient: i32, weight: i32, italic: u32, underline: u32, strike: u32, charset: u32,
        outprec: u32, clipprec: u32, quality: u32, pitch: u32, face: *const u16,
    ) -> isize;
    fn SelectObject(dc: isize, obj: isize) -> isize;
    fn DeleteObject(obj: isize) -> i32;
    fn SetTextColor(dc: isize, c: u32) -> u32;
    fn SetBkMode(dc: isize, mode: i32) -> i32;
    fn GetStockObject(i: i32) -> isize;
    fn SetDCBrushColor(dc: isize, c: u32) -> u32;
    fn SetDCPenColor(dc: isize, c: u32) -> u32;
    fn RoundRect(dc: isize, l: i32, t: i32, r: i32, b: i32, w: i32, h: i32) -> i32;
    fn Ellipse(dc: isize, l: i32, t: i32, r: i32, b: i32) -> i32;
    fn CreateCompatibleDC(dc: isize) -> isize;
    fn CreateCompatibleBitmap(dc: isize, w: i32, h: i32) -> isize;
    fn SetWindowOrgEx(dc: isize, x: i32, y: i32, old: *mut Point) -> i32;
    fn BitBlt(dst: isize, x: i32, y: i32, w: i32, h: i32, src: isize, sx: i32, sy: i32, rop: u32) -> i32;
    fn DeleteDC(dc: isize) -> i32;
    fn CreateDIBSection(dc: isize, bmi: *const BitmapInfo, usage: u32, bits: *mut *mut c_void, sec: isize, off: u32) -> isize;
    fn CreateBitmap(w: i32, h: i32, planes: u32, bpp: u32, bits: *const c_void) -> isize;
    fn GdiFlush() -> i32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(h: isize, attr: u32, pv: *const c_void, size: u32) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn Shell_NotifyIconW(msg: u32, data: *mut NotifyIconData) -> i32;
    fn Shell_NotifyIconGetRect(id: *const NotifyIconId, rc: *mut Rect) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect {
    l: i32,
    t: i32,
    r: i32,
    b: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct WndClass {
    style: u32,
    proc_: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
    cls_extra: i32,
    wnd_extra: i32,
    inst: isize,
    icon: isize,
    cursor: isize,
    bg: isize,
    menu: *const u16,
    name: *const u16,
}
const _: () = assert!(size_of::<WndClass>() == 72);

#[repr(C)]
struct PaintStruct {
    hdc: isize,
    erase: i32,
    rc: Rect,
    restore: i32,
    inc: i32,
    reserved: [u8; 32],
}
const _: () = assert!(size_of::<PaintStruct>() == 72);

#[repr(C)]
struct DrawItem {
    ctl_type: u32,
    ctl_id: u32,
    item_id: u32,
    action: u32,
    state: u32,
    hwnd_item: isize,
    hdc: isize,
    rc: Rect,
    data: usize,
}
const _: () = assert!(size_of::<DrawItem>() == 64);

#[repr(C)]
struct NotifyIconData {
    cb_size: u32,
    hwnd: isize,
    uid: u32,
    flags: u32,
    callback: u32,
    icon: isize,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: [u8; 16],
    balloon_icon: isize,
}
const _: () = assert!(size_of::<NotifyIconData>() == 976);

#[repr(C)]
struct NotifyIconId {
    cb_size: u32,
    hwnd: isize,
    uid: u32,
    guid: [u8; 16],
}
const _: () = assert!(size_of::<NotifyIconId>() == 40);

#[repr(C)]
struct MonitorInfo {
    cb: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
struct IconInfo {
    is_icon: i32,
    x: u32,
    y: u32,
    mask: isize,
    color: isize,
}
const _: () = assert!(size_of::<IconInfo>() == 32);

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bitcount: u16,
    compression: u32,
    size_image: u32,
    xppm: i32,
    yppm: i32,
    used: u32,
    important: u32,
    colors: [u32; 1],
}

#[repr(C)]
struct HighContrast {
    cb: u32,
    flags: u32,
    scheme: *const u16,
}

#[repr(C)]
struct TrackMouse {
    cb: u32,
    flags: u32,
    hwnd: isize,
    hover: u32,
}
const _: () = assert!(size_of::<TrackMouse>() == 24);

const WS_POPUP: u32 = 0x8000_0000;
const WS_CHILD: u32 = 0x4000_0000;
const WS_CLIPCHILDREN: u32 = 0x0200_0000;
const WS_SYSMENU: u32 = 0x0008_0000;
const WS_MINIMIZEBOX: u32 = 0x0002_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const BS_OWNERDRAW: u32 = 0x0000_000B;
const WS_EX_APPWINDOW: u32 = 0x0004_0000;
const WS_EX_CONTROLPARENT: u32 = 0x0001_0000;
const CS_DROPSHADOW: u32 = 0x0002_0000;
const GWLP_WNDPROC: i32 = -4;
const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;
const HWND_TOP: isize = 0;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_SHOWWINDOW: u32 = 0x0040;
const WM_DESTROY: u32 = 0x0002;
const WM_ACTIVATE: u32 = 0x0006;
const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_DRAWITEM: u32 = 0x002B;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_SETICON: u32 = 0x0080;
const WM_NCHITTEST: u32 = 0x0084;
const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
const WM_COMMAND: u32 = 0x0111;
const WM_CTLCOLORBTN: u32 = 0x0135;
const WM_TIMER: u32 = 0x0113;
const WM_CHANGEUISTATE: u32 = 0x0127;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_ENTERSIZEMOVE: u32 = 0x0231;
const WM_EXITSIZEMOVE: u32 = 0x0232;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_DPICHANGED: u32 = 0x02E0;
const HTCLIENT: isize = 1;
const HTCAPTION: isize = 2;
const TME_LEAVE: u32 = 0x2;
const NIN_SELECT: u32 = 0x0400;
const NIN_KEYSELECT: u32 = 0x0401;
const ODS_SELECTED: u32 = 0x0001;
const ODS_DISABLED: u32 = 0x0004;
const ODS_FOCUS: u32 = 0x0010;
const ODS_NOFOCUSRECT: u32 = 0x0200;
const DT_CENTER: u32 = 0x1;
const DT_RIGHT: u32 = 0x2;
const DT_VCENTER: u32 = 0x4;
const DT_WORDBREAK: u32 = 0x10;
const DT_SINGLELINE: u32 = 0x20;
const DT_NOPREFIX: u32 = 0x800;
const DT_END_ELLIPSIS: u32 = 0x8000;
const DC_BRUSH: i32 = 18;
const DC_PEN: i32 = 19;
const TRANSPARENT: i32 = 1;
const SRCCOPY: u32 = 0x00CC_0020;
const TIMER_ANIM: usize = 1;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NIF_MESSAGE: u32 = 0x1;
const NIF_ICON: u32 = 0x2;
const NIF_TIP: u32 = 0x4;
const NIF_SHOWTIP: u32 = 0x80;
const TRAY_ID: u32 = 1;
const SM_CXICON: i32 = 11;
const SM_CXSMICON: i32 = 49;

/// One list row on the main page.
pub struct Row {
    pub name: String,
    pub state: String,
    pub killed: bool,
    pub mb: u64,
}

/// Everything the window shows. Built by the agent.
pub struct View {
    pub mode: Mode,
    pub busy: bool,
    pub caption: String,
    pub summary: String,
    /// Every row; the window shows as many as fit and an "and N more" line.
    pub rows: Vec<Row>,
    /// (lowercase exe name, choice, set by Claude) for the Apps page.
    pub apps: Vec<(String, Choice, bool)>,
    pub settings: [bool; 5],
    pub relaunchable: usize,
    /// Claude review: 0 = Claude Code not installed, 1 = ready, 2 = running.
    pub review: u8,
}

impl Default for View {
    fn default() -> Self {
        View {
            mode: Mode::Normal,
            busy: false,
            caption: String::new(),
            summary: String::new(),
            rows: Vec::new(),
            apps: Vec::new(),
            settings: [true; 5],
            relaunchable: 0,
            review: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Main,
    Apps,
    Settings,
}

#[derive(Clone, Copy)]
struct Pal {
    base: u32,
    row: u32,
    sunken: u32,
    line: u32,
    text: u32,
    muted: u32,
    subtle: u32,
    clay: u32,
    on_clay: u32,
    kill: u32,
}

const fn rgb(hex: u32) -> u32 {
    ((hex & 0xFF) << 16) | (hex & 0xFF00) | ((hex >> 16) & 0xFF)
}

const DARK: Pal = Pal {
    base: rgb(0x262624),
    row: rgb(0x30302e),
    sunken: rgb(0x1f1e1d),
    line: rgb(0x3d3c39),
    text: rgb(0xfaf9f5),
    muted: rgb(0xc2c0b6),
    subtle: rgb(0x9c9a92),
    clay: rgb(0xd97757),
    on_clay: rgb(0x141413),
    kill: rgb(0xe87070),
};
const LIGHT: Pal = Pal {
    base: rgb(0xfaf9f5),
    row: rgb(0xffffff),
    sunken: rgb(0xf0eee6),
    line: rgb(0xe8e6dc),
    text: rgb(0x141413),
    muted: rgb(0x3d3d3a),
    subtle: rgb(0x73726c),
    clay: rgb(0xb4502c),
    on_clay: rgb(0xffffff),
    kill: rgb(0xb53333),
};

/// Linear mix of two COLORREFs (t in 0..=255 towards `b`).
fn mix(a: u32, b: u32, t: u32) -> u32 {
    let ch = |s: u32| {
        let (x, y) = ((a >> s) & 0xFF, (b >> s) & 0xFF);
        ((x * (255 - t) + y * t) / 255) << s
    };
    ch(0) | ch(8) | ch(16)
}

struct Fonts {
    text: isize,
    bold: isize,
    cap: isize,
    serif: isize,
    glyph: isize,
    /// Segoe MDL2 Assets, for the expand and close glyphs.
    icon: isize,
}

struct Ui {
    owner: isize,
    hwnd: isize,
    dpi: u32,
    pal: Pal,
    dark: bool,
    hc: bool,
    fonts: Fonts,
    page: Page,
    /// The full window: all three pages side by side.
    full: bool,
    /// Client size of the full window in dips (fitted to its monitor when placed).
    full_size: (i32, i32),
    /// Where the user left each size this session (window rect, screen pixels).
    pos_compact: Option<Rect>,
    pos_full: Option<Rect>,
    /// Window rect when a move started: a click on the header is not a move.
    move_from: Rect,
    scroll: usize,
    view: View,
    buttons: Vec<(usize, isize)>,
    /// The button whose focus waits on the window while it is disabled (busy).
    parked: isize,
    /// The button that had focus when the window lost activation.
    saved_focus: isize,
    /// When the window last lost activation (a tray click activates the taskbar first).
    deact_at: Option<Instant>,
    anim: bool,
    pulse_t0: Instant,
    fade_t0: Option<Instant>,
    tray_icon: isize,
    tray_mode: Option<Mode>,
    /// Window icons [big, small] and the mode they show.
    win_icons: [isize; 2],
    win_mode: Option<Mode>,
    /// "Your settings and app choices: %LOCALAPPDATA%\...", built once.
    settings_note: String,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    /// The button under the mouse (outside `UI`: the button procedure runs inside its borrow).
    static HOVER: Cell<isize> = const { Cell::new(0) };
    /// The BUTTON class's own window procedure, under our hover tracking.
    static BTN_PROC: Cell<isize> = const { Cell::new(0) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn px(dpi: u32, v: i32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

/// `v` inside lo..=hi, lo winning when the range is empty (a monitor smaller than the window).
fn fit(v: i32, lo: i32, hi: i32) -> i32 {
    v.min(hi).max(lo)
}

fn make_fonts(dpi: u32) -> Fonts {
    let f = |size: i32, weight: i32, face: &str| {
        let w = wide(face);
        // CLEARTYPE_QUALITY (5), DEFAULT_CHARSET (1)
        unsafe { CreateFontW(-px(dpi, size), 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, 5, 0, w.as_ptr()) }
    };
    Fonts {
        text: f(14, 400, "Segoe UI Variable Text"),
        bold: f(14, 600, "Segoe UI Variable Text"),
        cap: f(12, 400, "Segoe UI Variable Text"),
        serif: f(20, 400, "Sitka Text"),
        glyph: f(16, 400, "Segoe UI Symbol"),
        icon: f(10, 400, "Segoe MDL2 Assets"),
    }
}

fn drop_fonts(f: &Fonts) {
    for h in [f.text, f.bold, f.cap, f.serif, f.glyph, f.icon] {
        unsafe { DeleteObject(h) };
    }
}

fn theme() -> (Pal, bool, bool) {
    let mut hc = HighContrast { cb: size_of::<HighContrast>() as u32, flags: 0, scheme: null() };
    unsafe { SystemParametersInfoW(0x42, hc.cb, (&mut hc as *mut HighContrast).cast(), 0) };
    if hc.flags & 1 != 0 {
        let s = |i| unsafe { GetSysColor(i) };
        // COLOR_WINDOW 5, WINDOWTEXT 8, HIGHLIGHT 13, HIGHLIGHTTEXT 14, GRAYTEXT 17
        let p = Pal {
            base: s(5),
            row: s(5),
            sunken: s(5),
            line: s(8),
            text: s(8),
            muted: s(8),
            subtle: s(17),
            clay: s(13),
            on_clay: s(14),
            kill: s(8),
        };
        return (p, true, true);
    }
    let sub = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let val = wide("AppsUseLightTheme");
    let (mut data, mut size) = (0u32, 4u32);
    let r = unsafe {
        RegGetValueW(0x8000_0001_u32 as i32 as isize, sub.as_ptr(), val.as_ptr(), 0x10, null_mut(), (&mut data as *mut u32).cast(), &mut size)
    };
    let light = r == 0 && data == 1;
    (if light { LIGHT } else { DARK }, !light, false)
}

fn animations_on() -> bool {
    let mut v = 1i32;
    unsafe { SystemParametersInfoW(0x1042, 0, (&mut v as *mut i32).cast(), 0) };
    v != 0
}

/// Friendly app names for exe names the user will recognise.
pub fn friendly(exe: &str) -> String {
    let lower = exe.to_ascii_lowercase();
    let known = [
        ("zen.exe", "Zen"),
        ("discord.exe", "Discord"),
        ("claude.exe", "Claude"),
        ("steam.exe", "Steam"),
        ("steamwebhelper.exe", "Steam (UI)"),
        ("wallpaper64.exe", "Wallpaper Engine"),
        ("webwallpaper64.exe", "Wallpaper Engine (web)"),
        ("wallpaperui.exe", "Wallpaper Engine (settings)"),
        ("code.exe", "VS Code"),
        ("curseforge.exe", "CurseForge"),
        ("msedgewebview2.exe", "WebView2"),
        ("signalrgb.exe", "SignalRGB"),
        ("nzxt cam.exe", "NZXT CAM"),
        ("nvidia broadcast.exe", "NVIDIA Broadcast"),
        ("radeonsoftware.exe", "AMD Software"),
        ("windowsterminal.exe", "Terminal"),
        ("onedrive.exe", "OneDrive"),
        ("spotify.exe", "Spotify"),
        ("bionic.exe", "LM Studio"),
    ];
    if let Some((_, n)) = known.iter().find(|(e, _)| *e == lower) {
        return (*n).into();
    }
    let stem = exe.strip_suffix(".exe").or_else(|| exe.strip_suffix(".EXE")).unwrap_or(exe);
    let mut c = stem.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => stem.into(),
    }
}

// ---------- tray ----------

/// The ✻ icon at `size` pixels: grey in Passive, clay in Normal, deeper clay in Aggressive,
/// a clay disc with the asterisk cut out in AI Workload. Drawn at 4x and box-filtered.
fn make_icon(mode: Mode, size: i32) -> isize {
    let size = size.max(16);
    let big = size * 4;
    let mask_of = |draw: &dyn Fn(isize, i32)| -> Vec<u8> {
        let bmi = BitmapInfo {
            size: 40,
            width: big,
            height: -big,
            planes: 1,
            bitcount: 32,
            compression: 0,
            size_image: 0,
            xppm: 0,
            yppm: 0,
            used: 0,
            important: 0,
            colors: [0],
        };
        let mut bits: *mut c_void = null_mut();
        let dc = unsafe { CreateCompatibleDC(0) };
        let bmp = unsafe { CreateDIBSection(dc, &bmi, 0, &mut bits, 0, 0) };
        let old = unsafe { SelectObject(dc, bmp) };
        draw(dc, big);
        unsafe { GdiFlush() };
        let n = (big * big) as usize;
        // SAFETY: CreateDIBSection gave us big*big 32-bit pixels at `bits`.
        let px = unsafe { std::slice::from_raw_parts(bits as *const u32, n) };
        let out: Vec<u8> = px.iter().map(|&p| (p & 0xFF) as u8).collect();
        unsafe {
            SelectObject(dc, old);
            DeleteObject(bmp);
            DeleteDC(dc);
        }
        out
    };
    let star = mask_of(&|dc, big| {
        let face = wide("Segoe UI Symbol");
        let f = unsafe { CreateFontW(-(big * 9 / 10), 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 4, 0, face.as_ptr()) };
        let of = unsafe { SelectObject(dc, f) };
        unsafe {
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, 0x00FF_FFFF);
        }
        let g = wide("\u{273B}");
        let mut rc = Rect { l: 0, t: 0, r: big, b: big };
        unsafe {
            DrawTextW(dc, g.as_ptr(), 1, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            SelectObject(dc, of);
            DeleteObject(f);
        }
    });
    let disc = mask_of(&|dc, big| unsafe {
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, 0x00FF_FFFF);
        SetDCPenColor(dc, 0x00FF_FFFF);
        Ellipse(dc, 0, 0, big, big);
    });
    let (color, cut) = match mode {
        Mode::Passive => (0x9c9a92u32, false),
        Mode::Normal => (0xd97757u32, false),
        Mode::Aggressive => (0xb4502cu32, false),
        Mode::Ai => (0xd97757u32, true),
    };
    let (cr, cg, cb) = ((color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF);
    let mut argb = vec![0u32; (size * size) as usize];
    for y in 0..size {
        for x in 0..size {
            let mut acc = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let k = ((y * 4 + sy) * big + x * 4 + sx) as usize;
                    let a = if cut { (disc[k] as u32 * (255 - star[k] as u32)) / 255 } else { star[k] as u32 };
                    acc += a;
                }
            }
            let a = acc / 16;
            // icons take straight (not premultiplied) alpha
            argb[(y * size + x) as usize] = (a << 24) | (cr << 16) | (cg << 8) | cb;
        }
    }
    let bmi = BitmapInfo {
        size: 40,
        width: size,
        height: -size,
        planes: 1,
        bitcount: 32,
        compression: 0,
        size_image: 0,
        xppm: 0,
        yppm: 0,
        used: 0,
        important: 0,
        colors: [0],
    };
    let mut bits: *mut c_void = null_mut();
    let color_bmp = unsafe { CreateDIBSection(0, &bmi, 0, &mut bits, 0, 0) };
    // SAFETY: the DIB holds size*size pixels; argb has exactly that many.
    unsafe { std::ptr::copy_nonoverlapping(argb.as_ptr(), bits as *mut u32, argb.len()) };
    let mask = vec![0u8; ((size + 15) / 16 * 2 * size) as usize];
    let mask_bmp = unsafe { CreateBitmap(size, size, 1, 1, mask.as_ptr().cast()) };
    let ii = IconInfo { is_icon: 1, x: 0, y: 0, mask: mask_bmp, color: color_bmp };
    let icon = unsafe { CreateIconIndirect(&ii) };
    unsafe {
        DeleteObject(color_bmp);
        DeleteObject(mask_bmp);
    }
    icon
}

fn icon_size(metric: i32, dpi: u32) -> i32 {
    unsafe { GetSystemMetricsForDpi(metric, dpi) }
}

/// The taskbar and Alt+Tab icons follow the mode like the tray icon.
fn set_win_icons(u: &mut Ui, mode: Mode) {
    if u.win_mode == Some(mode) {
        return;
    }
    let big = make_icon(mode, icon_size(SM_CXICON, u.dpi));
    let small = make_icon(mode, icon_size(SM_CXSMICON, u.dpi));
    unsafe {
        SendMessageW(u.hwnd, WM_SETICON, 1, big); // ICON_BIG
        SendMessageW(u.hwnd, WM_SETICON, 0, small); // ICON_SMALL
    }
    for old in u.win_icons {
        if old != 0 {
            unsafe { DestroyIcon(old) };
        }
    }
    u.win_icons = [big, small];
    u.win_mode = Some(mode);
}

fn tray_data(owner: isize) -> NotifyIconData {
    // SAFETY: plain data; zero is a valid "empty" value for every field.
    let mut d: NotifyIconData = unsafe { std::mem::zeroed() };
    d.cb_size = size_of::<NotifyIconData>() as u32;
    d.hwnd = owner;
    d.uid = TRAY_ID;
    d
}

fn copy_tip(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

/// Adds the tray icon (also after Explorer restarts: call again on "TaskbarCreated").
pub fn tray_add(owner: isize, mode: Mode, tip: &str) {
    let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
    let icon = make_icon(mode, icon_size(SM_CXSMICON, dpi));
    let mut d = tray_data(owner);
    d.flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    d.callback = WM_TRAY;
    d.icon = icon;
    copy_tip(&mut d.tip, tip);
    unsafe { Shell_NotifyIconW(NIM_ADD, &mut d) };
    d.version = 4;
    unsafe { Shell_NotifyIconW(NIM_SETVERSION, &mut d) };
    with_ui(|u| {
        if u.tray_icon != 0 {
            unsafe { DestroyIcon(u.tray_icon) };
        }
        u.tray_icon = icon;
        u.tray_mode = Some(mode);
        set_win_icons(u, mode);
    });
}

/// Updates the tray and window icons (only when the mode changed) and the tooltip.
pub fn tray_set(owner: isize, mode: Mode, tip: &str) {
    let mut d = tray_data(owner);
    d.flags = NIF_TIP | NIF_SHOWTIP;
    copy_tip(&mut d.tip, tip);
    let need_icon = with_ui(|u| u.tray_mode != Some(mode)).unwrap_or(true);
    let mut new_icon = 0;
    if need_icon {
        let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
        new_icon = make_icon(mode, icon_size(SM_CXSMICON, dpi));
        d.flags |= NIF_ICON;
        d.icon = new_icon;
    }
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut d) };
    if need_icon {
        with_ui(|u| {
            if u.tray_icon != 0 {
                unsafe { DestroyIcon(u.tray_icon) };
            }
            u.tray_icon = new_icon;
            u.tray_mode = Some(mode);
            set_win_icons(u, mode);
        });
    }
}

pub fn tray_remove(owner: isize) {
    let mut d = tray_data(owner);
    unsafe { Shell_NotifyIconW(NIM_DELETE, &mut d) };
}

/// The right-click menu. Returns the chosen command (0 if none).
pub fn tray_menu(owner: isize, mode: Mode, relaunchable: usize) -> usize {
    let m = unsafe { CreatePopupMenu() };
    let add = |flags: u32, id: usize, text: &str| {
        let w = wide(text);
        unsafe { AppendMenuW(m, flags, id, w.as_ptr()) };
    };
    let check = |on: bool| if on { 0x8 } else { 0 }; // MF_CHECKED
    let ai = mode == Mode::Ai;
    add(0, CMD_OPEN, "Open Opti-Offloader");
    add(0x800, 0, ""); // separator
    add(check(mode == Mode::Passive), CMD_MODE_PASSIVE, "Passive");
    add(check(mode == Mode::Normal), CMD_MODE_NORMAL, "Normal");
    add(check(mode == Mode::Aggressive), CMD_MODE_AGGRESSIVE, "Aggressive");
    add(check(ai), CMD_MODE_AI, "AI Workload (pause everything but AI)");
    add(0x800, 0, "");
    if ai {
        add(0, CMD_RELAUNCH, "Resume apps");
    } else {
        add(if relaunchable > 0 { 0 } else { 0x1 }, CMD_RELAUNCH, "Relaunch apps"); // MF_GRAYED
    }
    add(0, CMD_PAGE_SETTINGS, "Settings");
    add(0x800, 0, "");
    add(0, CMD_EXIT, "Exit (everything back to normal)");
    let mut pt = Point::default();
    unsafe {
        GetCursorPos(&mut pt);
        SetForegroundWindow(owner);
    }
    // TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON
    let cmd = unsafe { TrackPopupMenu(m, 0x100 | 0x80 | 0x2, pt.x, pt.y, 0, owner, null()) };
    unsafe {
        DestroyMenu(m);
        PostMessageW(owner, 0, 0, 0); // WM_NULL: lets the menu dismiss cleanly next time
    }
    cmd.max(0) as usize
}

/// Decodes a tray callback: Some(true) = show/hide the window, Some(false) = menu.
pub fn tray_event(lparam: isize) -> Option<bool> {
    // NOTIFYICON_VERSION_4 also forwards the raw mouse messages; acting on those as well
    // would open and close the window on one click
    match (lparam & 0xFFFF) as u32 {
        NIN_SELECT | NIN_KEYSELECT => Some(true),
        WM_CONTEXTMENU => Some(false),
        _ => None,
    }
}

// ---------- window ----------

/// Compact size and the column width of the full window, in dips.
const W: i32 = 360;
const H: i32 = 500;
const PAD: i32 = 16;
/// The header band (drags the window), the summary sentence, the top of the Main list.
const HEADER: i32 = 56;
const SUMMARY_TOP: i32 = 138;
const LIST_TOP: i32 = 202;

pub fn init(owner: isize) {
    let class = wide("OptiOffloaderFlyout");
    let wc = WndClass {
        style: CS_DROPSHADOW,
        proc_: flyout_proc,
        cls_extra: 0,
        wnd_extra: 0,
        inst: 0,
        icon: 0,
        cursor: unsafe { LoadCursorW(0, 32512 as *const u16) },
        bg: 0,
        menu: null(),
        name: class.as_ptr(),
    };
    unsafe { RegisterClassW(&wc) };
    let title = wide("Opti-Offloader");
    // unowned with WS_EX_APPWINDOW: a taskbar button; WS_SYSMENU | WS_MINIMIZEBOX let a
    // click on that button minimise and restore it
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_CONTROLPARENT,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN | WS_SYSMENU | WS_MINIMIZEBOX,
            0,
            0,
            W,
            H,
            0,
            0,
            0,
            null(),
        )
    };
    let corner = 2u32; // DWMWCP_ROUND
    unsafe { DwmSetWindowAttribute(hwnd, 33, (&corner as *const u32).cast(), 4) };
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let (pal, dark, hc) = theme();
    // creation order is the Tab order: header, modes, then the Apps and Settings pages.
    // Window texts name the owner-drawn buttons for screen readers.
    let mut ids: Vec<(usize, &str)> = vec![
        (CMD_BACK, ""),
        (CMD_PAGE_APPS, "Apps"),
        (CMD_PAGE_SETTINGS, "Settings"),
        (CMD_EXPAND, "Full view"),
        (CMD_CLOSE, "Close"),
        (CMD_MODE_PASSIVE, Mode::Passive.label()),
        (CMD_MODE_NORMAL, Mode::Normal.label()),
        (CMD_MODE_AGGRESSIVE, Mode::Aggressive.label()),
        (CMD_MODE_AI, Mode::Ai.label()),
        (CMD_RELAUNCH, "Relaunch apps"),
    ];
    ids.extend((0..APP_SLOTS).map(|i| (CMD_APP + i, "")));
    ids.push((CMD_REVIEW, "Review with Claude"));
    ids.extend(SETTING_LABELS.iter().enumerate().map(|(i, l)| (CMD_SETTING + i, *l)));
    let button = wide("BUTTON");
    let subclass: unsafe extern "system" fn(isize, u32, usize, isize) -> isize = button_proc;
    let mut buttons = Vec::with_capacity(ids.len());
    for (id, name) in ids {
        let name = wide(name);
        let h = unsafe {
            CreateWindowExW(0, button.as_ptr(), name.as_ptr(), WS_CHILD | WS_TABSTOP | BS_OWNERDRAW, 0, 0, 10, 10, hwnd, id as isize, 0, null())
        };
        // hover tracking; every BUTTON shares the class procedure, so one saved copy serves all
        let prev = unsafe { SetWindowLongPtrW(h, GWLP_WNDPROC, subclass as isize) };
        BTN_PROC.with(|c| c.set(prev));
        buttons.push((id, h));
    }
    let path = crate::prefs::path();
    // never the user's name: the LOCALAPPDATA prefix shows as the variable
    let shown = match std::env::var_os("LOCALAPPDATA").and_then(|b| path.strip_prefix(b).ok().map(|r| r.display().to_string())) {
        Some(rel) => format!("%LOCALAPPDATA%\\{rel}"),
        None => path.display().to_string(),
    };
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui {
            owner,
            hwnd,
            dpi,
            pal,
            dark,
            hc,
            fonts: make_fonts(dpi),
            page: Page::Main,
            full: false,
            full_size: (3 * W, 680),
            pos_compact: None,
            pos_full: None,
            move_from: Rect::default(),
            scroll: 0,
            view: View::default(),
            buttons,
            parked: 0,
            saved_focus: 0,
            deact_at: None,
            anim: animations_on(),
            pulse_t0: Instant::now(),
            fade_t0: None,
            tray_icon: 0,
            tray_mode: None,
            win_icons: [0; 2],
            win_mode: None,
            settings_note: format!("Your settings and app choices: {shown}"),
        })
    });
    with_ui(|u| {
        apply_dark_frame(u);
        layout(u);
    });
}

fn apply_dark_frame(u: &Ui) {
    let dark = u.dark as u32;
    let border = u.pal.line;
    unsafe {
        DwmSetWindowAttribute(u.hwnd, 20, (&dark as *const u32).cast(), 4); // immersive dark mode
        DwmSetWindowAttribute(u.hwnd, 34, (&border as *const u32).cast(), 4); // border colour
    }
}

fn button(u: &Ui, id: usize) -> isize {
    u.buttons.iter().find(|b| b.0 == id).map_or(0, |b| b.1)
}

fn set_text(h: isize, s: &str) {
    let w = wide(s);
    unsafe { SetWindowTextW(h, w.as_ptr()) };
}

fn mode_cmd(m: Mode) -> usize {
    match m {
        Mode::Passive => CMD_MODE_PASSIVE,
        Mode::Normal => CMD_MODE_NORMAL,
        Mode::Aggressive => CMD_MODE_AGGRESSIVE,
        Mode::Ai => CMD_MODE_AI,
    }
}

/// Client size in dips.
fn size(u: &Ui) -> (i32, i32) {
    if u.full { u.full_size } else { (W, H) }
}

/// Width of one page column in dips.
fn col_w(u: &Ui) -> i32 {
    if u.full { u.full_size.0 / 3 } else { W }
}

/// Left edge (dips) of a page's column, if the page is on screen.
fn col_x(u: &Ui, page: Page) -> Option<i32> {
    if !u.full {
        return (u.page == page).then_some(0);
    }
    let k = match page {
        Page::Main => 0,
        Page::Apps => 1,
        Page::Settings => 2,
    };
    Some(k * col_w(u))
}

/// App rows on screen: as many as fit above the footer in the full window.
fn slots(u: &Ui) -> usize {
    if u.full { (((u.full_size.1 - PAD - 40 - 72) / 32).max(1) as usize).min(APP_SLOTS) } else { COMPACT_SLOTS }
}

fn max_scroll(u: &Ui) -> usize {
    u.view.apps.len().saturating_sub(slots(u))
}

/// Main list rows that fit in a column `ch` dips tall, and whether "and N more" follows.
fn rows_fit(n: usize, ch: i32) -> (usize, bool) {
    let avail = ch - PAD - 32 - 8 - LIST_TOP;
    if n as i32 * 32 <= avail { (n, false) } else { (((avail - 24) / 32).max(0) as usize, true) }
}

/// The button that takes focus on the page: the current mode, the first app or setting;
/// else the first usable one in Tab order.
fn first_focus(u: &Ui, usable: impl Fn(usize) -> bool) -> isize {
    let pref = match u.page {
        Page::Main => mode_cmd(u.view.mode),
        Page::Apps => CMD_APP,
        Page::Settings => CMD_SETTING,
    };
    if usable(pref) {
        return button(u, pref);
    }
    u.buttons.iter().find(|b| usable(b.0)).map_or(0, |b| b.1)
}

/// Places, enables and shows the buttons of the pages on screen; hides the others. Focus
/// leaves a button before it is hidden or disabled (either would drop keyboard focus) and
/// returns to it once it is usable again.
fn layout(u: &mut Ui) {
    let (ww, wh) = size(u);
    let cw = col_w(u);
    let inner = cw - 2 * PAD;
    let busy = u.view.busy;
    // (id, rect in dips, enabled)
    let mut want: Vec<(usize, Rect, bool)> = Vec::with_capacity(u.buttons.len());
    let mut put = |id: usize, x: i32, y: i32, w: i32, h: i32, on: bool| want.push((id, Rect { l: x, t: y, r: x + w, b: y + h }, on));
    // window chrome: far right, every page and size
    put(CMD_EXPAND, ww - 66, 12, 28, 28, true);
    put(CMD_CLOSE, ww - 36, 12, 28, 28, true);
    if let Some(x0) = col_x(u, Page::Main) {
        let seg = inner / 3;
        for (k, &(id, _)) in SEGMENTS.iter().enumerate() {
            let w = if k == 2 { inner - 2 * seg } else { seg };
            put(id, x0 + PAD + seg * k as i32, 62, w, 32, !busy);
        }
        put(CMD_MODE_AI, x0 + PAD, 102, inner, 24, !busy);
        if !u.full {
            put(CMD_PAGE_APPS, ww - 182, 14, 48, 24, true);
            put(CMD_PAGE_SETTINGS, ww - 134, 14, 64, 24, true);
        }
        let can = !busy && (u.view.mode == Mode::Ai || u.view.relaunchable > 0);
        put(CMD_RELAUNCH, x0 + cw - PAD - 148, wh - PAD - 32, 148, 32, can);
    }
    if let Some(x0) = col_x(u, Page::Apps) {
        if !u.full {
            put(CMD_BACK, x0 + PAD - 6, 12, 160, 28, true);
        }
        let n = u.view.apps.len().saturating_sub(u.scroll).min(slots(u));
        for k in 0..n {
            put(CMD_APP + k, x0 + PAD, 72 + 32 * k as i32, inner, 32, true);
        }
        put(CMD_REVIEW, x0 + cw - PAD - 168, wh - PAD - 32, 168, 32, u.view.review == 1);
    }
    if let Some(x0) = col_x(u, Page::Settings) {
        if !u.full {
            put(CMD_BACK, x0 + PAD - 6, 12, 160, 28, true);
        }
        for k in 0..SETTING_LABELS.len() {
            put(CMD_SETTING + k, x0 + PAD, 56 + 44 * k as i32, inner, 44, true);
        }
    }
    // None = hidden, Some(enabled)
    let state = |id: usize| want.iter().find(|w| w.0 == id).map(|w| w.2);
    // focus moves on only after the buttons are enabled and shown below: SetFocus fails on
    // a window that is still disabled, which left focus parked on the window for good
    let focus = unsafe { GetFocus() };
    let mut to = 0;
    if let Some(&(id, _)) = u.buttons.iter().find(|b| b.1 == focus) {
        match state(id) {
            None => {
                to = first_focus(u, |id| state(id) == Some(true));
                u.parked = 0;
                unsafe { SetFocus(u.hwnd) };
            }
            Some(false) => {
                u.parked = focus;
                unsafe { SetFocus(u.hwnd) };
            }
            Some(true) => u.parked = 0,
        }
    } else if focus == u.hwnd && u.parked != 0 {
        let parked = u.parked;
        match u.buttons.iter().find(|b| b.1 == parked).and_then(|b| state(b.0)) {
            Some(true) => {
                u.parked = 0;
                to = parked;
            }
            Some(false) => {}
            None => u.parked = 0,
        }
    }
    for &(id, h) in &u.buttons {
        if state(id).is_none() {
            unsafe { ShowWindow(h, SW_HIDE) };
            if HOVER.with(Cell::get) == h {
                HOVER.with(|c| c.set(0)); // no mouse-leave comes for a hidden button
            }
        }
    }
    let d = u.dpi;
    let p = |v| px(d, v);
    for &(id, r, on) in &want {
        let h = button(u, id);
        unsafe {
            EnableWindow(h, on as i32);
            // scale the edges, not the width: neighbours meet without a gap and right edges
            // land where paint() draws (at 125% and 175% p(x) + p(w) overshoots p(x + w) and
            // the last segment covered the control's right border)
            MoveWindow(h, p(r.l), p(r.t), p(r.r) - p(r.l), p(r.b) - p(r.t), 1);
            ShowWindow(h, SW_SHOW);
        }
    }
    if to != 0 {
        unsafe { SetFocus(to) };
    }
    if !u.full && u.page != Page::Main {
        set_text(button(u, CMD_BACK), if u.page == Page::Apps { "\u{2039}  Apps" } else { "\u{2039}  Settings" });
    }
    if col_x(u, Page::Main).is_some() {
        // the accessible name follows the label
        set_text(button(u, CMD_RELAUNCH), if u.view.mode == Mode::Ai { "Resume apps" } else { "Relaunch apps" });
    }
    unsafe { InvalidateRect(u.hwnd, null(), 0) };
    for &(_, h) in &u.buttons {
        unsafe { InvalidateRect(h, null(), 0) };
    }
}

/// Replaces what the window shows. Starts the sentence fade when the summary changed.
pub fn set_view(v: View) {
    with_ui(|u| {
        if v.summary != u.view.summary && u.anim {
            u.fade_t0 = Some(Instant::now());
        }
        let was_busy = u.view.busy;
        u.view = v;
        u.scroll = u.scroll.min(max_scroll(u));
        if u.view.busy && !was_busy {
            u.pulse_t0 = Instant::now();
        }
        if (u.view.busy || u.fade_t0.is_some()) && u.anim {
            unsafe { SetTimer(u.hwnd, TIMER_ANIM, 40, null()) };
        }
        layout(u);
    });
}

pub fn visible() -> bool {
    with_ui(|u| unsafe { IsWindowVisible(u.hwnd) } != 0).unwrap_or(false)
}

/// Whether the Apps list is on screen (the agent then fills `View::apps`).
pub fn wants_apps() -> bool {
    with_ui(|u| u.page == Page::Apps || u.full).unwrap_or(false)
}

/// The tray click (None): in front, hides it; behind other windows or minimised, brings it
/// back; hidden, shows the Main page. Some(command) opens that page (Apps, Settings, else
/// Main) and brings the window to the front.
pub fn toggle(page: Option<usize>) {
    let show = with_ui(|u| {
        let open = unsafe { IsWindowVisible(u.hwnd) } != 0;
        match page {
            None if open => {
                let iconic = unsafe { IsIconic(u.hwnd) } != 0;
                // pressing the tray icon activates the taskbar first: just losing activation
                // counts as being in front
                let front = unsafe { GetForegroundWindow() } == u.hwnd || u.deact_at.is_some_and(|t| t.elapsed().as_millis() < 500);
                if front && !iconic {
                    hide_inner(u);
                    return false;
                }
            }
            None => {
                u.page = Page::Main;
                u.scroll = 0;
            }
            Some(id) => {
                u.page = match id {
                    CMD_PAGE_APPS => Page::Apps,
                    CMD_PAGE_SETTINGS => Page::Settings,
                    _ => Page::Main,
                };
                u.scroll = 0;
            }
        }
        true
    })
    .unwrap_or(false);
    if show {
        show_inner();
    }
}

fn center(r: &Rect) -> Point {
    Point { x: (r.l + r.r) / 2, y: (r.t + r.b) / 2 }
}

/// The work area of the monitor nearest to a point.
fn work_area(pt: Point) -> Rect {
    let mon = unsafe { MonitorFromPoint(pt, 2) }; // MONITOR_DEFAULTTONEAREST
    let mut mi = MonitorInfo { cb: size_of::<MonitorInfo>() as u32, monitor: Rect::default(), work: Rect::default(), flags: 0 };
    unsafe { GetMonitorInfoW(mon, &mut mi) };
    mi.work
}

/// The tray icon's centre; else the cursor.
fn tray_point(owner: isize) -> Point {
    let id = NotifyIconId { cb_size: size_of::<NotifyIconId>() as u32, hwnd: owner, uid: TRAY_ID, guid: [0; 16] };
    let mut ir = Rect::default();
    if unsafe { Shell_NotifyIconGetRect(&id, &mut ir) } == 0 {
        return center(&ir);
    }
    let mut pt = Point::default();
    unsafe { GetCursorPos(&mut pt) };
    pt
}

fn set_dpi(u: &mut Ui, dpi: u32) {
    u.dpi = dpi;
    drop_fonts(&u.fonts);
    u.fonts = make_fonts(dpi);
    if let Some(m) = u.win_mode.take() {
        set_win_icons(u, m); // icon sizes follow the DPI
    }
}

/// Sizes, positions and shows the window: where the user left this size, else above the
/// tray (compact) or centred on its monitor (full); always inside that monitor's work area.
fn place(u: &mut Ui) {
    let remembered = if u.full { u.pos_full } else { u.pos_compact };
    let anchor = match remembered {
        Some(r) => center(&r),
        None if u.full && unsafe { IsWindowVisible(u.hwnd) } != 0 => {
            let mut r = Rect::default();
            unsafe { GetWindowRect(u.hwnd, &mut r) };
            center(&r)
        }
        None => tray_point(u.owner),
    };
    let work = work_area(anchor);
    // the size depends on the target monitor's DPI: place once, then again if it changed
    for _ in 0..2 {
        let margin = px(u.dpi, 12);
        if u.full {
            let d = u.dpi as i32;
            let fw = ((work.r - work.l - 2 * margin) * 96 / d).min(3 * W).max(W);
            let fh = ((work.b - work.t - 2 * margin) * 96 / d).min(680).max(H);
            u.full_size = (fw, fh);
        }
        let (dw, dh) = size(u);
        let (w, h) = (px(u.dpi, dw), px(u.dpi, dh));
        let (x, y) = match remembered {
            Some(r) => (r.l, r.t),
            None if u.full => ((work.l + work.r - w) / 2, (work.t + work.b - h) / 2),
            None => {
                let x = fit(anchor.x - w / 2, work.l + margin, work.r - w - margin);
                let y = if anchor.y > (work.t + work.b) / 2 { work.b - h - margin } else { work.t + margin };
                (x, y)
            }
        };
        let (x, y) = (fit(x, work.l, work.r - w), fit(y, work.t, work.b - h));
        unsafe { SetWindowPos(u.hwnd, HWND_TOP, x, y, w, h, SWP_SHOWWINDOW) };
        let dpi = unsafe { GetDpiForWindow(u.hwnd) }.max(96);
        if dpi == u.dpi {
            break;
        }
        set_dpi(u, dpi);
    }
}

/// Switches between the compact and the full window.
fn set_full(u: &mut Ui, on: bool) {
    u.full = on;
    set_text(button(u, CMD_EXPAND), if on { "Compact view" } else { "Full view" });
    place(u);
    u.scroll = u.scroll.min(max_scroll(u));
    layout(u);
}

fn show_inner() {
    let shown = with_ui(|u| {
        let (pal, dark, hc) = theme();
        u.pal = pal;
        u.dark = dark;
        u.hc = hc;
        u.anim = animations_on();
        apply_dark_frame(u);
        if unsafe { IsIconic(u.hwnd) } != 0 {
            unsafe { ShowWindow(u.hwnd, SW_RESTORE) };
        }
        place(u);
        u.scroll = u.scroll.min(max_scroll(u));
        layout(u);
        let focus = first_focus(u, |id| {
            let h = button(u, id);
            unsafe { IsWindowVisible(h) != 0 && IsWindowEnabled(h) != 0 }
        });
        (u.owner, u.hwnd, focus)
    });
    // outside the borrow: activation and focus send WM_DRAWITEM back to us synchronously
    if let Some((owner, hwnd, focus)) = shown {
        unsafe {
            // UIS_SET | UISF_HIDEFOCUS: focus rings only after keyboard use (Tab clears it)
            SendMessageW(hwnd, WM_CHANGEUISTATE, 1 | (1 << 16), 0);
            SetForegroundWindow(hwnd);
            if focus != 0 {
                SetFocus(focus);
            }
            PostMessageW(owner, WM_UICMD, 0, 0); // let the agent refresh the view
        }
    }
}

fn hide_inner(u: &mut Ui) {
    unsafe {
        ShowWindow(u.hwnd, SW_HIDE);
        KillTimer(u.hwnd, TIMER_ANIM);
    }
    u.fade_t0 = None;
    HOVER.with(|c| c.set(0));
}

pub fn hide() {
    with_ui(hide_inner);
}

/// Keyboard navigation for the window (Tab, Enter/Space, Esc). Call from the message loop
/// with a pointer to the MSG; true means it was handled.
pub fn dialog_message(msg: *mut c_void) -> bool {
    let h = with_ui(|u| if unsafe { IsWindowVisible(u.hwnd) } != 0 { u.hwnd } else { 0 }).unwrap_or(0);
    h != 0 && unsafe { IsDialogMessageW(h, msg) } != 0
}

/// Draws `s` (UTF-16 on the stack: paint runs on every ✻ pulse frame and must not allocate
/// per string; no rect here shows more than 256 units).
fn text_out(dc: isize, s: &str, rc: &mut Rect, font: isize, color: u32, fmt: u32) {
    let mut buf = [0u16; 256];
    let mut n = 0;
    for c in s.encode_utf16() {
        if n == buf.len() {
            break;
        }
        buf[n] = c;
        n += 1;
    }
    unsafe {
        let old = SelectObject(dc, font);
        SetTextColor(dc, color);
        DrawTextW(dc, buf.as_ptr(), n as i32, rc, fmt | DT_NOPREFIX);
        SelectObject(dc, old); // the button's DC must not keep our font (DPI changes free it)
    }
}

/// Formats into a stack buffer (paint must not allocate per row). Text past the buffer is
/// cut, never wrong: every caller's text is far shorter.
fn fmt_in<'a>(buf: &'a mut [u8; 48], args: std::fmt::Arguments<'_>) -> &'a str {
    use std::io::Write;
    let n = {
        let mut c = std::io::Cursor::new(&mut buf[..]);
        let _ = c.write_fmt(args); // only fails when cut, and the cut text still shows
        c.position() as usize
    };
    std::str::from_utf8(&buf[..n]).unwrap_or("")
}

fn fill(dc: isize, rc: &Rect, color: u32) {
    unsafe {
        SetDCBrushColor(dc, color);
        FillRect(dc, rc, GetStockObject(DC_BRUSH));
    }
}

fn round_rect(dc: isize, rc: &Rect, fill_c: u32, border: u32, radius: i32) {
    unsafe {
        SelectObject(dc, GetStockObject(DC_BRUSH));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCBrushColor(dc, fill_c);
        SetDCPenColor(dc, border);
        RoundRect(dc, rc.l, rc.t, rc.r, rc.b, radius * 2, radius * 2);
    }
}

fn hline(dc: isize, x0: i32, x1: i32, y: i32, color: u32, d: u32) {
    let rc = Rect { l: x0, t: y, r: x1, b: y + px(d, 1).max(1) };
    fill(dc, &rc, color);
}

/// Hover fill: the row colour; in light, where rows are white on near-white, the sunken one.
fn hover_fill(u: &Ui) -> u32 {
    if u.dark { u.pal.row } else { u.pal.sunken }
}

fn paint(u: &Ui, dc: isize) {
    let d = u.dpi;
    let mut rc = Rect::default();
    unsafe { GetClientRect(u.hwnd, &mut rc) };
    fill(dc, &rc, u.pal.base);
    unsafe { SetBkMode(dc, TRANSPARENT) };
    let (cw, ch) = (col_w(u), size(u).1);
    if let Some(x0) = col_x(u, Page::Main) {
        paint_main(u, dc, x0, cw, ch);
    }
    if let Some(x0) = col_x(u, Page::Apps) {
        paint_apps(u, dc, x0, cw, ch);
    }
    if let Some(x0) = col_x(u, Page::Settings) {
        paint_settings(u, dc, x0, cw, ch);
    }
    if u.full {
        for k in 1..3 {
            let x = px(d, cw * k);
            fill(dc, &Rect { l: x, t: 0, r: x + px(d, 1).max(1), b: rc.b }, u.pal.line);
        }
    }
}

/// The Main page in the column at `x0`, `cw` wide and `ch` tall (dips).
fn paint_main(u: &Ui, dc: isize, x0: i32, cw: i32, ch: i32) {
    let d = u.dpi;
    let p = |v| px(d, v);
    let pal = u.pal;
    let (l, r) = (x0 + PAD, x0 + cw - PAD);
    // the compact header keeps room for Apps, Settings, expand and close
    let title_r = if u.full { r } else { W - 186 };
    text_out(dc, "Opti-Offloader", &mut Rect { l: p(l), t: p(16), r: p(title_r), b: p(36) }, u.fonts.bold, pal.text, DT_SINGLELINE | DT_END_ELLIPSIS);
    text_out(dc, &u.view.caption, &mut Rect { l: p(l), t: p(38), r: p(r), b: p(54) }, u.fonts.cap, pal.muted, DT_SINGLELINE | DT_END_ELLIPSIS);
    // segmented control outline (the AI Workload bar under it draws its own)
    round_rect(dc, &Rect { l: p(l) - 1, t: p(62) - 1, r: p(r) + 1, b: p(94) + 1 }, pal.base, pal.line, p(4));
    // ✻ and the sentence
    let glyph_color = if u.view.busy && u.anim {
        let ms = u.pulse_t0.elapsed().as_millis() as f32 % 1200.0;
        let phase = (ms / 1200.0 * std::f32::consts::TAU).cos() * 0.5 + 0.5; // 1 -> 0 -> 1
        let opacity = 0.4 + 0.6 * phase;
        mix(pal.base, pal.clay, (opacity * 255.0) as u32)
    } else {
        pal.clay
    };
    let st = SUMMARY_TOP;
    text_out(dc, "\u{273B}", &mut Rect { l: p(l), t: p(st + 4), r: p(l + 20), b: p(st + 28) }, u.fonts.glyph, glyph_color, DT_SINGLELINE);
    let text_color = match u.fade_t0 {
        Some(t0) => {
            let x = (t0.elapsed().as_millis() as f32 / 200.0).min(1.0);
            let eased = 1.0 - (1.0 - x) * (1.0 - x); // decelerate
            mix(pal.base, pal.text, (eased * 255.0) as u32)
        }
        None => pal.text,
    };
    text_out(dc, &u.view.summary, &mut Rect { l: p(l + 26), t: p(st), r: p(r), b: p(st + 56) }, u.fonts.serif, text_color, DT_WORDBREAK | DT_END_ELLIPSIS);
    // list
    let top = LIST_TOP;
    hline(dc, p(l), p(r), p(top), pal.line, d);
    let (shown, more) = rows_fit(u.view.rows.len(), ch);
    let mut buf = [0u8; 48];
    for (k, row) in u.view.rows.iter().take(shown).enumerate() {
        let y = top + 32 * k as i32;
        text_out(dc, &row.name, &mut Rect { l: p(l), t: p(y), r: p(r - 160), b: p(y + 32) }, u.fonts.text, pal.text, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        let sc = if row.killed { pal.kill } else { pal.muted };
        text_out(dc, &row.state, &mut Rect { l: p(r - 160), t: p(y), r: p(r - 64), b: p(y + 32) }, u.fonts.text, sc, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
        if row.mb > 0 {
            let mb = fmt_in(&mut buf, format_args!("{} MB", row.mb));
            text_out(dc, mb, &mut Rect { l: p(r - 56), t: p(y), r: p(r), b: p(y + 32) }, u.fonts.cap, pal.subtle, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
        }
        hline(dc, p(l), p(r), p(y + 32), pal.line, d);
    }
    if u.view.rows.is_empty() {
        text_out(dc, "Nothing paused, slowed or closed right now.", &mut Rect { l: p(l), t: p(top), r: p(r), b: p(top + 32) }, u.fonts.text, pal.subtle, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    } else if more {
        let y = top + 32 * shown as i32;
        let s = fmt_in(&mut buf, format_args!("and {} more", u.view.rows.len() - shown));
        text_out(dc, s, &mut Rect { l: p(l), t: p(y), r: p(r), b: p(y + 24) }, u.fonts.cap, pal.subtle, DT_SINGLELINE | DT_VCENTER);
    }
    let hk = if u.view.settings[4] { "Ctrl+Alt+F9 \u{00B7} F12" } else { "" };
    text_out(dc, hk, &mut Rect { l: p(l), t: p(ch - PAD - 32), r: p(r - 156), b: p(ch - PAD) }, u.fonts.cap, pal.muted, DT_SINGLELINE | DT_VCENTER);
}

/// The full window's column heading, where the compact page has its back button.
fn heading(u: &Ui, dc: isize, s: &str, l: i32, r: i32) {
    let p = |v| px(u.dpi, v);
    text_out(dc, s, &mut Rect { l: p(l), t: p(12), r: p(r), b: p(40) }, u.fonts.bold, u.pal.text, DT_SINGLELINE | DT_VCENTER);
}

fn paint_apps(u: &Ui, dc: isize, x0: i32, cw: i32, ch: i32) {
    let d = u.dpi;
    let p = |v| px(d, v);
    let pal = u.pal;
    let (l, r) = (x0 + PAD, x0 + cw - PAD);
    if u.full {
        heading(u, dc, "Apps", l, r);
    }
    text_out(
        dc,
        "Stay closed apps are shut when idle. Click to change.",
        &mut Rect { l: p(l), t: p(44), r: p(r), b: p(64) },
        u.fonts.cap,
        pal.muted,
        DT_SINGLELINE | DT_END_ELLIPSIS,
    );
    // just above the first row: the row buttons start at 72 and would cover it
    hline(dc, p(l), p(r), p(72) - px(d, 1).max(1), pal.line, d);
    let slots = slots(u);
    if u.view.apps.len() > slots {
        let last = (u.scroll + slots).min(u.view.apps.len());
        let mut buf = [0u8; 48];
        let s = fmt_in(&mut buf, format_args!("{}\u{2013}{} of {}, scroll", u.scroll + 1, last, u.view.apps.len()));
        text_out(dc, s, &mut Rect { l: p(l), t: p(ch - PAD - 32), r: p(r - 176), b: p(ch - PAD) }, u.fonts.cap, pal.subtle, DT_SINGLELINE | DT_VCENTER);
    }
}

fn paint_settings(u: &Ui, dc: isize, x0: i32, cw: i32, ch: i32) {
    let p = |v| px(u.dpi, v);
    let (l, r) = (x0 + PAD, x0 + cw - PAD);
    if u.full {
        heading(u, dc, "Settings", l, x0 + cw - 72); // the window chrome sits right of it
    }
    text_out(dc, &u.settings_note, &mut Rect { l: p(l), t: p(ch - PAD - 40), r: p(r), b: p(ch - PAD) }, u.fonts.cap, u.pal.subtle, DT_WORDBREAK | DT_END_ELLIPSIS);
}

/// Fluent dual focus ring: 2 px outer in the text colour, 1 px inner in the base colour.
fn focus_ring(dc: isize, rc: &Rect, pal: &Pal, d: u32) {
    unsafe {
        SelectObject(dc, GetStockObject(5)); // NULL_BRUSH
        SelectObject(dc, GetStockObject(DC_PEN));
    }
    let r = px(d, 4);
    for (inset, color) in [(0, pal.text), (1, pal.text), (2, pal.base)] {
        unsafe {
            SetDCPenColor(dc, color);
            RoundRect(dc, rc.l + inset, rc.t + inset, rc.r - inset, rc.b - inset, r * 2, r * 2);
        }
    }
}

fn draw_item(u: &Ui, di: &DrawItem) {
    let d = u.dpi;
    let p = |v| px(d, v);
    let pal = u.pal;
    let dc = di.hdc;
    let rc = di.rc;
    let id = di.ctl_id as usize;
    let pressed = di.state & ODS_SELECTED != 0;
    let disabled = di.state & ODS_DISABLED != 0;
    let focused = di.state & ODS_FOCUS != 0 && di.state & ODS_NOFOCUSRECT == 0;
    let hot = !disabled && HOVER.with(Cell::get) == di.hwnd_item;
    unsafe { SetBkMode(dc, TRANSPARENT) };
    fill(dc, &rc, pal.base);
    match id {
        CMD_MODE_PASSIVE | CMD_MODE_NORMAL | CMD_MODE_AGGRESSIVE => {
            let mode = SEGMENTS.iter().find(|s| s.0 == id).map_or(Mode::Normal, |s| s.1);
            let on = u.view.mode == mode;
            let inner = Rect { l: rc.l + 1, t: rc.t + 1, r: rc.r - 1, b: rc.b - 1 };
            if on || pressed {
                fill(dc, &inner, if pressed && !on { pal.sunken } else { pal.row });
            }
            if id != CMD_MODE_PASSIVE {
                fill(dc, &Rect { l: rc.l, t: rc.t + 1, r: rc.l + px(d, 1).max(1), b: rc.b - 1 }, pal.line);
            }
            let font = if on { u.fonts.bold } else { u.fonts.text };
            let color = if disabled { pal.subtle } else if on { pal.text } else { pal.muted };
            text_out(dc, mode.label(), &mut rc.clone(), font, color, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            if on {
                let cx = (rc.l + rc.r) / 2;
                round_rect(dc, &Rect { l: cx - p(8), t: rc.b - p(6), r: cx + p(8), b: rc.b - p(3) }, pal.clay, pal.clay, p(2));
            }
        }
        CMD_MODE_AI => {
            // the special mode: a thin full-width bar, clay outline at rest, clay when on
            let on = u.view.mode == Mode::Ai;
            let (bg, border, fg, font, label) = if on {
                let bg = if pressed {
                    mix(pal.clay, pal.on_clay, 40)
                } else if disabled {
                    mix(pal.base, pal.clay, 170)
                } else {
                    pal.clay
                };
                (bg, bg, pal.on_clay, u.fonts.bold, "\u{273B} AI Workload \u{00B7} everything else paused")
            } else if disabled {
                (pal.base, pal.line, pal.subtle, u.fonts.text, "\u{273B} AI Workload")
            } else {
                let bg = if pressed { mix(pal.base, pal.clay, 56) } else { pal.base };
                (bg, pal.clay, pal.clay, u.fonts.text, "\u{273B} AI Workload")
            };
            round_rect(dc, &rc, bg, border, p(4));
            text_out(dc, label, &mut rc.clone(), font, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        }
        CMD_PAGE_APPS | CMD_PAGE_SETTINGS => {
            let label = if id == CMD_PAGE_APPS { "Apps" } else { "Settings" };
            text_out(dc, label, &mut rc.clone(), u.fonts.text, if pressed || hot { pal.text } else { pal.muted }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        CMD_EXPAND | CMD_CLOSE => {
            let (bg, fg) = if u.hc {
                if hot || pressed { (pal.clay, pal.on_clay) } else { (pal.base, pal.text) }
            } else if pressed {
                (mix(hover_fill(u), pal.line, 128), pal.text)
            } else if hot {
                (hover_fill(u), pal.text)
            } else {
                (pal.base, pal.muted)
            };
            if bg != pal.base {
                round_rect(dc, &rc, bg, bg, p(4));
            }
            let glyph = match id {
                CMD_CLOSE => "\u{E8BB}",   // ChromeClose
                _ if u.full => "\u{E73F}", // BackToWindow
                _ => "\u{E740}",           // FullScreen
            };
            text_out(dc, glyph, &mut rc.clone(), u.fonts.icon, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        CMD_RELAUNCH => {
            let base = if u.view.mode == Mode::Ai { "Resume apps" } else { "Relaunch apps" };
            let mut buf = [0u8; 48];
            let label = if u.view.relaunchable > 0 { fmt_in(&mut buf, format_args!("{base} ({})", u.view.relaunchable)) } else { base };
            if disabled {
                round_rect(dc, &rc, pal.sunken, pal.line, p(4));
                text_out(dc, label, &mut rc.clone(), u.fonts.bold, pal.subtle, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                let c = if pressed { mix(pal.clay, pal.on_clay, 40) } else { pal.clay };
                round_rect(dc, &rc, c, c, p(4));
                text_out(dc, label, &mut rc.clone(), u.fonts.bold, pal.on_clay, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
        CMD_REVIEW => {
            let label = match u.view.review {
                0 => "Claude Code not found",
                2 => "Claude is reviewing\u{2026}",
                _ => "Review with Claude",
            };
            if disabled {
                round_rect(dc, &rc, pal.sunken, pal.line, p(4));
                text_out(dc, label, &mut rc.clone(), u.fonts.bold, pal.subtle, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                let c = if pressed { mix(pal.clay, pal.on_clay, 40) } else { pal.clay };
                round_rect(dc, &rc, c, c, p(4));
                text_out(dc, label, &mut rc.clone(), u.fonts.bold, pal.on_clay, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
        }
        CMD_BACK => {
            let label = if u.page == Page::Apps { "\u{2039}  Apps" } else { "\u{2039}  Settings" };
            let mut r = Rect { l: rc.l + p(6), ..rc };
            text_out(dc, label, &mut r, u.fonts.bold, pal.text, DT_VCENTER | DT_SINGLELINE);
        }
        _ if (CMD_SETTING..CMD_SETTING + SETTING_LABELS.len()).contains(&id) => {
            let k = id - CMD_SETTING;
            let on = u.view.settings[k];
            text_out(dc, SETTING_LABELS[k], &mut Rect { r: rc.r - p(52), ..rc }, u.fonts.text, pal.text, DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            let cy = (rc.t + rc.b) / 2;
            let track = Rect { l: rc.r - p(40), t: cy - p(10), r: rc.r, b: cy + p(10) };
            if on {
                round_rect(dc, &track, pal.clay, pal.clay, p(10));
                let knob = Rect { l: track.r - p(17), t: cy - p(7), r: track.r - p(3), b: cy + p(7) };
                round_rect(dc, &knob, pal.on_clay, pal.on_clay, p(7));
            } else {
                round_rect(dc, &track, pal.base, pal.subtle, p(10));
                let knob = Rect { l: track.l + p(4), t: cy - p(6), r: track.l + p(16), b: cy + p(6) };
                round_rect(dc, &knob, pal.subtle, pal.subtle, p(6));
            }
            hline(dc, rc.l, rc.r, rc.b - px(d, 1).max(1), pal.line, d);
        }
        _ if (CMD_APP..CMD_APP + APP_SLOTS).contains(&id) => {
            let k = u.scroll + id - CMD_APP;
            if let Some((exe, choice, by_claude)) = u.view.apps.get(k) {
                if pressed {
                    fill(dc, &rc, if u.hc { pal.row } else { mix(hover_fill(u), pal.line, 128) });
                } else if hot && !u.hc {
                    fill(dc, &rc, hover_fill(u));
                }
                text_out(dc, &friendly(exe), &mut Rect { r: rc.r - p(112), ..rc }, u.fonts.text, pal.text, DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
                let chip = Rect { l: rc.r - p(104), t: rc.t + p(5), r: rc.r, b: rc.b - p(5) };
                let (bg, fg) = match choice {
                    Choice::Relaunch => (pal.row, pal.clay),
                    Choice::NeverClose => (pal.row, pal.text),
                    Choice::StayClosed => (pal.base, pal.subtle), // red only ever means Closed
                    Choice::Auto => (pal.base, pal.muted),
                };
                round_rect(dc, &chip, bg, pal.line, p(4));
                // Claude's decisions carry the ✻ until you change them
                let mut buf = [0u8; 48];
                let label = if *by_claude { fmt_in(&mut buf, format_args!("\u{273B} {}", choice.label())) } else { choice.label() };
                text_out(dc, label, &mut chip.clone(), u.fonts.cap, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                hline(dc, rc.l, rc.r, rc.b - px(d, 1).max(1), pal.line, d);
            }
        }
        _ => {}
    }
    if focused {
        focus_ring(dc, &rc, &pal, d);
    }
}

/// Hover tracking for the owner-drawn buttons (they get no hot state of their own).
unsafe extern "system" fn button_proc(h: isize, msg: u32, w: usize, l: isize) -> isize {
    match msg {
        WM_MOUSEMOVE if HOVER.with(Cell::get) != h => {
            let old = HOVER.with(|c| c.replace(h));
            let mut t = TrackMouse { cb: size_of::<TrackMouse>() as u32, flags: TME_LEAVE, hwnd: h, hover: 0 };
            unsafe {
                TrackMouseEvent(&mut t);
                if old != 0 {
                    InvalidateRect(old, null(), 0);
                }
                InvalidateRect(h, null(), 0);
            }
        }
        WM_MOUSELEAVE if HOVER.with(Cell::get) == h => {
            HOVER.with(|c| c.set(0));
            unsafe { InvalidateRect(h, null(), 0) };
        }
        _ => {}
    }
    unsafe { CallWindowProcW(BTN_PROC.with(Cell::get), h, msg, w, l) }
}

/// Screen coordinates packed in an lParam.
fn lparam_point(l: isize) -> Point {
    Point { x: (l & 0xFFFF) as u16 as i16 as i32, y: ((l >> 16) & 0xFFFF) as u16 as i16 as i32 }
}

unsafe extern "system" fn flyout_proc(h: isize, msg: u32, w: usize, l: isize) -> isize {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            // SAFETY: zeroed PAINTSTRUCT is filled by BeginPaint.
            let mut ps: PaintStruct = unsafe { std::mem::zeroed() };
            let dc = unsafe { BeginPaint(h, &mut ps) };
            let r = ps.rc;
            let (w, hh) = (r.r - r.l, r.b - r.t);
            if w > 0 && hh > 0 {
                // double-buffered (no flicker while the ✻ pulses), only as large as the area
                // to repaint: the pulse band, not the whole full-size window
                unsafe {
                    let mem = CreateCompatibleDC(dc);
                    let bmp = CreateCompatibleBitmap(dc, w, hh);
                    if mem != 0 && bmp != 0 {
                        let old = SelectObject(mem, bmp);
                        SetWindowOrgEx(mem, r.l, r.t, null_mut()); // paint() draws in client coordinates
                        if with_ui(|u| paint(u, mem)).is_some() {
                            BitBlt(dc, r.l, r.t, w, hh, mem, r.l, r.t, SRCCOPY);
                        }
                        SelectObject(mem, old);
                    }
                    if bmp != 0 {
                        DeleteObject(bmp);
                    }
                    if mem != 0 {
                        DeleteDC(mem);
                    }
                }
            }
            unsafe { EndPaint(h, &ps) };
            0
        }
        WM_DRAWITEM => {
            // SAFETY: lParam of WM_DRAWITEM points at a DRAWITEMSTRUCT for this call.
            let di = unsafe { &*(l as *const DrawItem) };
            with_ui(|u| draw_item(u, di));
            1
        }
        // owner-drawn buttons erase with this brush before WM_DRAWITEM; the default is the
        // light button face, a grey flash under dark buttons. draw_item fills every pixel.
        WM_CTLCOLORBTN => unsafe { GetStockObject(5) }, // NULL_BRUSH
        WM_NCHITTEST => {
            // the header band moves the window (its buttons are child windows: still buttons)
            let hit = unsafe { DefWindowProcW(h, msg, w, l) };
            if hit == HTCLIENT {
                let mut pt = lparam_point(l);
                unsafe { ScreenToClient(h, &mut pt) };
                if pt.y < px(unsafe { GetDpiForWindow(h) }.max(96), HEADER) {
                    return HTCAPTION;
                }
            }
            hit
        }
        WM_NCLBUTTONDBLCLK if w as isize == HTCAPTION => {
            // like a title bar: a double-click switches between compact and full
            if let Some(owner) = with_ui(|u| {
                set_full(u, !u.full);
                u.owner
            }) {
                unsafe { PostMessageW(owner, WM_UICMD, 0, 0) };
            }
            0
        }
        WM_ENTERSIZEMOVE => {
            with_ui(|u| unsafe { GetWindowRect(h, &mut u.move_from) });
            0
        }
        WM_EXITSIZEMOVE => {
            let mut r = Rect::default();
            unsafe { GetWindowRect(h, &mut r) };
            if !with_ui(|u| r.l != u.move_from.l || r.t != u.move_from.t).unwrap_or(false) {
                return 0; // a click on the header, not a move
            }
            // keep it on a monitor (outside the borrow: landing on a monitor with another DPI
            // sends WM_DPICHANGED, which must resize the window), then remember it
            let work = work_area(center(&r));
            let (w, hh) = (r.r - r.l, r.b - r.t);
            let (x, y) = (fit(r.l, work.l, work.r - w), fit(r.t, work.t, work.b - hh));
            if (x, y) != (r.l, r.t) {
                unsafe {
                    SetWindowPos(h, 0, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    GetWindowRect(h, &mut r);
                }
            }
            with_ui(|u| {
                if u.full {
                    u.pos_full = Some(r);
                } else {
                    u.pos_compact = Some(r);
                }
            });
            0
        }
        WM_COMMAND => {
            let mut id = w & 0xFFFF;
            if id == IDCANCEL {
                hide();
                return 0;
            }
            if id == 1 {
                // IDOK: Enter on a focused button presses it
                let f = unsafe { GetFocus() };
                id = if f != 0 { unsafe { GetDlgCtrlID(f) }.max(0) as usize } else { 0 };
                if id == 0 {
                    return 0;
                }
            }
            let action = with_ui(|u| match id {
                CMD_BACK => {
                    u.page = Page::Main;
                    layout(u);
                    None
                }
                CMD_PAGE_APPS | CMD_PAGE_SETTINGS => {
                    u.page = if id == CMD_PAGE_APPS { Page::Apps } else { Page::Settings };
                    u.scroll = 0;
                    layout(u);
                    Some((u.owner, 0usize, 0isize)) // the agent fills the page
                }
                CMD_EXPAND => {
                    set_full(u, !u.full);
                    Some((u.owner, 0, 0)) // the full window shows the apps: let the agent fill them
                }
                CMD_CLOSE => {
                    hide_inner(u);
                    None
                }
                _ => {
                    let arg = if (CMD_APP..CMD_APP + APP_SLOTS).contains(&id) { (u.scroll + id - CMD_APP) as isize } else { 0 };
                    Some((u.owner, id, arg))
                }
            })
            .flatten();
            if let Some((owner, id, arg)) = action {
                unsafe { PostMessageW(owner, WM_UICMD, id, arg) };
            }
            0
        }
        WM_CLOSE => {
            hide(); // Alt+F4 and the taskbar's "Close window": back to the tray, never destroyed
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((w >> 16) & 0xFFFF) as u16 as i16;
            let mut pt = lparam_point(l);
            unsafe { ScreenToClient(h, &mut pt) };
            with_ui(|u| {
                let Some(x0) = col_x(u, Page::Apps) else { return };
                let x = pt.x * 96 / u.dpi as i32;
                if u.full && !(x0..x0 + col_w(u)).contains(&x) {
                    return; // the full window scrolls the list under the mouse only
                }
                let max = max_scroll(u);
                let s = if delta < 0 { (u.scroll + 3).min(max) } else { u.scroll.saturating_sub(3) };
                if s != u.scroll {
                    u.scroll = s;
                    layout(u);
                }
            });
            0
        }
        WM_ACTIVATE => {
            // like a dialog: focus comes back to the button that had it
            if w & 0xFFFF == 0 {
                let f = unsafe { GetFocus() };
                with_ui(|u| {
                    u.deact_at = Some(Instant::now());
                    if u.buttons.iter().any(|b| b.1 == f) {
                        u.saved_focus = f;
                    }
                });
            } else if (w >> 16) & 0xFFFF == 0 {
                let f = with_ui(|u| {
                    let usable = |b: isize| b != 0 && unsafe { IsWindowVisible(b) != 0 && IsWindowEnabled(b) != 0 };
                    if u.parked != 0 {
                        // re-enabled while the window was inactive (layout saw no focus then)
                        if usable(u.parked) {
                            return std::mem::take(&mut u.parked);
                        }
                        return u.hwnd;
                    }
                    if usable(u.saved_focus) { u.saved_focus } else { first_focus(u, |id| usable(button(u, id))) }
                })
                .unwrap_or(0);
                if f != 0 {
                    unsafe { SetFocus(f) };
                }
            }
            0
        }
        WM_TIMER if w == TIMER_ANIM => {
            with_ui(|u| {
                if u.fade_t0.is_some_and(|t| t.elapsed().as_millis() >= 200) {
                    u.fade_t0 = None;
                }
                if !u.view.busy && u.fade_t0.is_none() {
                    unsafe { KillTimer(h, TIMER_ANIM) };
                }
                // only the summary band animates (the Main column always starts at x 0)
                if col_x(u, Page::Main).is_some() {
                    let d = u.dpi;
                    let band = Rect { l: 0, t: px(d, SUMMARY_TOP - 4), r: px(d, col_w(u)), b: px(d, SUMMARY_TOP + 60) };
                    unsafe { InvalidateRect(h, &band, 0) };
                }
            });
            0
        }
        WM_SETTINGCHANGE => {
            with_ui(|u| {
                let (pal, dark, hc) = theme();
                u.pal = pal;
                u.dark = dark;
                u.hc = hc;
                apply_dark_frame(u);
                layout(u);
            });
            0
        }
        WM_DPICHANGED => {
            with_ui(|u| {
                set_dpi(u, ((w >> 16) & 0xFFFF) as u32);
                // SAFETY: lParam of WM_DPICHANGED is the suggested window RECT.
                let r = unsafe { &*(l as *const Rect) };
                unsafe { SetWindowPos(h, 0, r.l, r.t, r.r - r.l, r.b - r.t, SWP_NOZORDER | SWP_NOACTIVATE) };
                layout(u);
            });
            0
        }
        WM_DESTROY => 0,
        _ => unsafe { DefWindowProcW(h, msg, w, l) },
    }
}

/// The user's decimal separator (Control Panel > Region), for "1,3 GB".
pub fn decimal_sep() -> char {
    let sub = wide(r"Control Panel\International");
    let val = wide("sDecimal");
    let mut buf = [0u16; 8];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(0x8000_0001_u32 as i32 as isize, sub.as_ptr(), val.as_ptr(), 0x2, null_mut(), buf.as_mut_ptr().cast(), &mut size)
    };
    if r == 0 { char::from_u32(buf[0] as u32).filter(|c| !c.is_control()).unwrap_or('.') } else { '.' }
}
