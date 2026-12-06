//! Tray icon and flyout (native Win32, no web runtime). Direction contract:
//! `.impeccable/surfaces/src-ui-rs.md` (Claude x Windows): Windows owns the structure,
//! Claude owns the voice. Owner-drawn real BUTTON controls (Tab, Enter/Space, Esc close),
//! sizes scale with the window DPI, theme follows the Windows app theme, High Contrast
//! falls back to system colours.
//!
//! The flyout only draws and forwards clicks: the agent owns the state, hands a `View` to
//! `set_view`, and receives commands as `WM_UICMD` (wParam = command id, lParam = argument).

use crate::prefs::{Choice, Mode};
use crate::sys::wide;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::time::Instant;

pub const WM_TRAY: u32 = 0x8001;
pub const WM_OPEN: u32 = 0x8002;
pub const WM_AIDONE: u32 = 0x8003;
pub const WM_UICMD: u32 = 0x8004;
pub const WM_REVIEWDONE: u32 = 0x8005;

pub const CMD_MODE_OFF: usize = 101;
pub const CMD_MODE_EFFICIENT: usize = 102;
pub const CMD_MODE_AI: usize = 103;
pub const CMD_PAGE_APPS: usize = 110;
pub const CMD_PAGE_SETTINGS: usize = 111;
pub const CMD_RELAUNCH: usize = 112;
const CMD_BACK: usize = 113;
pub const CMD_REVIEW: usize = 114;
/// 130 + index: settings toggles in `View::settings` order.
pub const CMD_SETTING: usize = 130;
pub const SETTING_LABELS: [&str; 5] = [
    "Start at sign-in",
    "Move background apps to the iGPU",
    "Efficiency mode for background apps",
    "AI Mode also closes games",
    "Hotkeys: Ctrl+Alt+F9 (twice: AI mode), Ctrl+Alt+F12",
];
/// 200 + visible slot: the Apps page rows; the agent gets the app index in lParam.
pub const CMD_APP: usize = 200;
pub const CMD_EXIT: usize = 190;
pub const CMD_OPEN: usize = 191;
const IDCANCEL: usize = 2;
const APP_SLOTS: usize = 10;

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(wc: *const WndClass) -> u16;
    fn CreateWindowExW(
        ex: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: isize,
        menu: isize, inst: isize, param: *const c_void,
    ) -> isize;
    fn DefWindowProcW(h: isize, msg: u32, w: usize, l: isize) -> isize;
    fn ShowWindow(h: isize, cmd: i32) -> i32;
    fn SetWindowPos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn MoveWindow(h: isize, x: i32, y: i32, w: i32, hh: i32, repaint: i32) -> i32;
    fn SetForegroundWindow(h: isize) -> i32;
    fn IsWindowVisible(h: isize) -> i32;
    fn InvalidateRect(h: isize, rc: *const Rect, erase: i32) -> i32;
    fn BeginPaint(h: isize, ps: *mut PaintStruct) -> isize;
    fn EndPaint(h: isize, ps: *const PaintStruct) -> i32;
    fn GetClientRect(h: isize, rc: *mut Rect) -> i32;
    fn FillRect(dc: isize, rc: *const Rect, brush: isize) -> i32;
    fn DrawTextW(dc: isize, text: *const u16, len: i32, rc: *mut Rect, fmt: u32) -> i32;
    fn SetWindowTextW(h: isize, text: *const u16) -> i32;
    fn GetWindowTextW(h: isize, buf: *mut u16, max: i32) -> i32;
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

const WS_POPUP: u32 = 0x8000_0000;
const WS_CHILD: u32 = 0x4000_0000;
const WS_CLIPCHILDREN: u32 = 0x0200_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const BS_OWNERDRAW: u32 = 0x0000_000B;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_TOPMOST: u32 = 0x0000_0008;
const WS_EX_CONTROLPARENT: u32 = 0x0001_0000;
const CS_DROPSHADOW: u32 = 0x0002_0000;
const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;
const HWND_TOPMOST: isize = -1;
const SWP_SHOWWINDOW: u32 = 0x0040;
const WM_DESTROY: u32 = 0x0002;
const WM_ACTIVATE: u32 = 0x0006;
const WM_PAINT: u32 = 0x000F;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_DRAWITEM: u32 = 0x002B;
const WM_COMMAND: u32 = 0x0111;
const WM_TIMER: u32 = 0x0113;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_DPICHANGED: u32 = 0x02E0;
const WM_CONTEXTMENU: u32 = 0x007B;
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

/// One list row on the main page.
pub struct Row {
    pub name: String,
    pub state: String,
    pub killed: bool,
    pub mb: u64,
}

/// Everything the flyout shows. Built by the agent.
pub struct View {
    pub mode: Mode,
    pub busy: bool,
    pub caption: String,
    pub summary: String,
    pub rows: Vec<Row>,
    pub more: usize,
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
            mode: Mode::Efficient,
            busy: false,
            caption: String::new(),
            summary: String::new(),
            rows: Vec::new(),
            more: 0,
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
    scroll: usize,
    view: View,
    buttons: Vec<(usize, isize)>,
    anim: bool,
    pulse_t0: Instant,
    fade_t0: Option<Instant>,
    hidden_at: Option<Instant>,
    tray_icon: isize,
    tray_mode: Option<Mode>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn px(dpi: u32, v: i32) -> i32 {
    (v * dpi as i32 + 48) / 96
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
    }
}

fn drop_fonts(f: &Fonts) {
    for h in [f.text, f.bold, f.cap, f.serif, f.glyph] {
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

/// Tray icon: a ✻ asterisk; clay in Efficient, a clay disc with the asterisk cut out in
/// AI Mode, grey when Off. Drawn at 4x and box-filtered for clean edges.
fn make_icon(mode: Mode, dpi: u32) -> isize {
    let size = unsafe { GetSystemMetricsForDpi(49, dpi) }.max(16); // SM_CXSMICON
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
        Mode::Efficient => (0xd97757u32, false),
        Mode::Ai => (0xd97757u32, true),
        Mode::Off => (0x9c9a92u32, false),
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
    let icon = make_icon(mode, dpi);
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
    });
}

/// Updates the tray icon (only when the mode changed) and its tooltip.
pub fn tray_set(owner: isize, mode: Mode, tip: &str) {
    let mut d = tray_data(owner);
    d.flags = NIF_TIP | NIF_SHOWTIP;
    copy_tip(&mut d.tip, tip);
    let need_icon = with_ui(|u| u.tray_mode != Some(mode)).unwrap_or(true);
    let mut new_icon = 0;
    if need_icon {
        let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
        new_icon = make_icon(mode, dpi);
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
    add(0, CMD_OPEN, "Open Opti-Offloader");
    add(0x800, 0, ""); // separator
    add(check(mode == Mode::Off), CMD_MODE_OFF, "Off");
    add(check(mode == Mode::Efficient), CMD_MODE_EFFICIENT, "Efficient");
    add(check(mode == Mode::Ai), CMD_MODE_AI, "AI Mode (close everything but AI)");
    add(0x800, 0, "");
    add(if relaunchable > 0 { 0 } else { 0x1 }, CMD_RELAUNCH, "Relaunch apps"); // MF_GRAYED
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

/// Decodes a tray callback: Some(true) = open/close the flyout, Some(false) = menu.
pub fn tray_event(lparam: isize) -> Option<bool> {
    // NOTIFYICON_VERSION_4 also forwards the raw mouse messages; acting on those as well
    // would open and close the flyout on one click
    match (lparam & 0xFFFF) as u32 {
        NIN_SELECT | NIN_KEYSELECT => Some(true),
        WM_CONTEXTMENU => Some(false),
        _ => None,
    }
}

// ---------- flyout ----------

const W: i32 = 360;
const H: i32 = 460;
const PAD: i32 = 16;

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
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_CONTROLPARENT,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            W,
            H,
            owner,
            0,
            0,
            null(),
        )
    };
    let corner = 2u32; // DWMWCP_ROUND
    unsafe { DwmSetWindowAttribute(hwnd, 33, (&corner as *const u32).cast(), 4) };
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let (pal, dark, hc) = theme();
    let button = wide("BUTTON");
    let mut buttons = Vec::new();
    let mut ids: Vec<usize> = vec![CMD_MODE_OFF, CMD_MODE_EFFICIENT, CMD_MODE_AI, CMD_PAGE_APPS, CMD_PAGE_SETTINGS, CMD_RELAUNCH, CMD_BACK, CMD_REVIEW];
    ids.extend((0..SETTING_LABELS.len()).map(|i| CMD_SETTING + i));
    ids.extend((0..APP_SLOTS).map(|i| CMD_APP + i));
    for id in ids {
        let h = unsafe {
            CreateWindowExW(0, button.as_ptr(), null(), WS_CHILD | WS_TABSTOP | BS_OWNERDRAW, 0, 0, 10, 10, hwnd, id as isize, 0, null())
        };
        buttons.push((id, h));
    }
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
            scroll: 0,
            view: View::default(),
            buttons,
            anim: animations_on(),
            pulse_t0: Instant::now(),
            fade_t0: None,
            hidden_at: None,
            tray_icon: 0,
            tray_mode: None,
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

/// Places and shows the buttons of the current page; hides the others.
fn layout(u: &mut Ui) {
    let d = u.dpi;
    let p = |v| px(d, v);
    let place = |h: isize, x: i32, y: i32, w: i32, hh: i32| unsafe {
        MoveWindow(h, p(x), p(y), p(w), p(hh), 1);
        ShowWindow(h, SW_SHOW);
    };
    // hide only what this page doesn't use: hiding the focused button would drop keyboard focus
    let on_page = |id: usize| match u.page {
        Page::Main => matches!(id, CMD_MODE_OFF | CMD_MODE_EFFICIENT | CMD_MODE_AI | CMD_PAGE_APPS | CMD_PAGE_SETTINGS | CMD_RELAUNCH),
        Page::Apps => id == CMD_BACK || id == CMD_REVIEW || ((CMD_APP..CMD_APP + APP_SLOTS).contains(&id) && id - CMD_APP < u.view.apps.len().saturating_sub(u.scroll)),
        Page::Settings => id == CMD_BACK || (CMD_SETTING..CMD_SETTING + SETTING_LABELS.len()).contains(&id),
    };
    for &(id, h) in &u.buttons {
        if !on_page(id) {
            unsafe { ShowWindow(h, SW_HIDE) };
        }
    }
    let inner = W - 2 * PAD;
    match u.page {
        Page::Main => {
            let seg = inner / 3;
            for (k, id) in [CMD_MODE_OFF, CMD_MODE_EFFICIENT, CMD_MODE_AI].iter().enumerate() {
                let w = if k == 2 { inner - 2 * seg } else { seg };
                place(button(u, *id), PAD + seg * k as i32, 62, w, 32);
            }
            place(button(u, CMD_PAGE_APPS), W - PAD - 132, 14, 52, 24);
            place(button(u, CMD_PAGE_SETTINGS), W - PAD - 72, 14, 72, 24);
            place(button(u, CMD_RELAUNCH), W - PAD - 132, H - PAD - 32, 132, 32);
            let busy = u.view.busy;
            for id in [CMD_MODE_OFF, CMD_MODE_EFFICIENT, CMD_MODE_AI] {
                unsafe { EnableWindow(button(u, id), (!busy) as i32) };
            }
            unsafe { EnableWindow(button(u, CMD_RELAUNCH), (u.view.relaunchable > 0 && !busy) as i32) };
        }
        Page::Apps => {
            place(button(u, CMD_BACK), PAD - 6, 12, 160, 28);
            let first = 72;
            let n = u.view.apps.len().saturating_sub(u.scroll).min(APP_SLOTS);
            for k in 0..n {
                place(button(u, CMD_APP + k), PAD, first + 32 * k as i32, inner, 32);
            }
            place(button(u, CMD_REVIEW), W - PAD - 168, H - PAD - 32, 168, 32);
            unsafe { EnableWindow(button(u, CMD_REVIEW), (u.view.review == 1) as i32) };
        }
        Page::Settings => {
            place(button(u, CMD_BACK), PAD - 6, 12, 160, 28);
            for k in 0..SETTING_LABELS.len() {
                place(button(u, CMD_SETTING + k), PAD, 56 + 44 * k as i32, inner, 44);
            }
        }
    }
    let back = match u.page {
        Page::Apps => "\u{2039}  Apps",
        Page::Settings => "\u{2039}  Settings",
        Page::Main => "",
    };
    set_text(button(u, CMD_BACK), back);
    unsafe { InvalidateRect(u.hwnd, null(), 0) };
    for &(_, h) in &u.buttons {
        unsafe { InvalidateRect(h, null(), 0) };
    }
}

/// Replaces what the flyout shows. Starts the sentence fade when the summary changed.
pub fn set_view(v: View) {
    with_ui(|u| {
        if v.summary != u.view.summary && u.anim {
            u.fade_t0 = Some(Instant::now());
        }
        let was_busy = u.view.busy;
        let apps_changed = v.apps.len() != u.view.apps.len();
        u.view = v;
        if apps_changed {
            u.scroll = u.scroll.min(u.view.apps.len().saturating_sub(1));
        }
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

/// Whether the Apps page is showing (the agent then fills `View::apps`).
pub fn wants_apps() -> bool {
    with_ui(|u| u.page == Page::Apps).unwrap_or(false)
}

/// Opens the flyout above the tray (or switches to a page), or closes it.
pub fn toggle(page: Option<usize>) {
    let show = with_ui(|u| {
        let open = unsafe { IsWindowVisible(u.hwnd) } != 0;
        if open && page.is_none() {
            hide_inner(u);
            return false;
        }
        // a click on the tray icon right after focus loss closed it: leave it closed
        if page.is_none() && u.hidden_at.is_some_and(|t| t.elapsed().as_millis() < 300) {
            return false;
        }
        u.page = match page {
            Some(CMD_PAGE_APPS) => Page::Apps,
            Some(CMD_PAGE_SETTINGS) => Page::Settings,
            _ => Page::Main,
        };
        u.scroll = 0;
        true
    })
    .unwrap_or(false);
    if show {
        show_inner();
    }
}

fn show_inner() {
    let owner = with_ui(|u| {
        let (pal, dark, hc) = theme();
        u.pal = pal;
        u.dark = dark;
        u.hc = hc;
        u.anim = animations_on();
        apply_dark_frame(u);
        // the tray icon's monitor; else the cursor's
        let id = NotifyIconId { cb_size: size_of::<NotifyIconId>() as u32, hwnd: u.owner, uid: TRAY_ID, guid: [0; 16] };
        let mut ir = Rect::default();
        let mut pt = Point::default();
        if unsafe { Shell_NotifyIconGetRect(&id, &mut ir) } == 0 {
            pt = Point { x: (ir.l + ir.r) / 2, y: (ir.t + ir.b) / 2 };
        } else {
            unsafe { GetCursorPos(&mut pt) };
        }
        let mon = unsafe { MonitorFromPoint(pt, 2) }; // MONITOR_DEFAULTTONEAREST
        let mut mi = MonitorInfo { cb: size_of::<MonitorInfo>() as u32, monitor: Rect::default(), work: Rect::default(), flags: 0 };
        unsafe { GetMonitorInfoW(mon, &mut mi) };
        // DPI of the target monitor: place once, then read the window's DPI
        let (w, h) = (px(u.dpi, W), px(u.dpi, H));
        let margin = px(u.dpi, 12);
        let x = (pt.x - w / 2).clamp(mi.work.l + margin, mi.work.r - w - margin);
        let y = if pt.y > (mi.work.t + mi.work.b) / 2 { mi.work.b - h - margin } else { mi.work.t + margin };
        unsafe { SetWindowPos(u.hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW) };
        let dpi = unsafe { GetDpiForWindow(u.hwnd) }.max(96);
        if dpi != u.dpi {
            u.dpi = dpi;
            drop_fonts(&u.fonts);
            u.fonts = make_fonts(dpi);
            let (w, h) = (px(dpi, W), px(dpi, H));
            let x = (pt.x - w / 2).clamp(mi.work.l + margin, mi.work.r - w - margin);
            let y = if pt.y > (mi.work.t + mi.work.b) / 2 { mi.work.b - h - margin } else { mi.work.t + margin };
            unsafe { SetWindowPos(u.hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW) };
        }
        layout(u);
        let first = match u.page {
            Page::Main => match u.view.mode {
                Mode::Off => CMD_MODE_OFF,
                Mode::Efficient => CMD_MODE_EFFICIENT,
                Mode::Ai => CMD_MODE_AI,
            },
            Page::Apps => CMD_APP,
            Page::Settings => CMD_SETTING,
        };
        (u.owner, u.hwnd, button(u, first))
    });
    // outside the borrow: activation and focus send WM_DRAWITEM back to us synchronously
    if let Some((owner, hwnd, focus)) = owner {
        unsafe {
            SetForegroundWindow(hwnd);
            SetFocus(focus);
            PostMessageW(owner, WM_UICMD, 0, 0); // let the agent refresh the view
        }
    }
}

fn hide_inner(u: &mut Ui) {
    unsafe {
        ShowWindow(u.hwnd, SW_HIDE);
        KillTimer(u.hwnd, TIMER_ANIM);
    }
    u.hidden_at = Some(Instant::now());
    u.fade_t0 = None;
}

pub fn hide() {
    with_ui(hide_inner);
}

/// Keyboard navigation for the flyout (Tab, Enter/Space, Esc). Call from the message loop
/// with a pointer to the MSG; true means it was handled.
pub fn dialog_message(msg: *mut c_void) -> bool {
    let h = with_ui(|u| if unsafe { IsWindowVisible(u.hwnd) } != 0 { u.hwnd } else { 0 }).unwrap_or(0);
    h != 0 && unsafe { IsDialogMessageW(h, msg) } != 0
}

fn text_out(dc: isize, s: &str, rc: &mut Rect, font: isize, color: u32, fmt: u32) {
    let w: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        let old = SelectObject(dc, font);
        SetTextColor(dc, color);
        DrawTextW(dc, w.as_ptr(), w.len() as i32, rc, fmt | DT_NOPREFIX);
        SelectObject(dc, old); // the button's DC must not keep our font (DPI changes free it)
    }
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


fn paint(u: &Ui, dc: isize) {
    let d = u.dpi;
    let p = |v| px(d, v);
    let pal = u.pal;
    let mut rc = Rect::default();
    unsafe { GetClientRect(u.hwnd, &mut rc) };
    fill(dc, &rc, pal.base);
    unsafe { SetBkMode(dc, TRANSPARENT) };
    match u.page {
        Page::Main => {
            text_out(dc, "Opti-Offloader", &mut Rect { l: p(PAD), t: p(16), r: p(W - 150), b: p(36) }, u.fonts.bold, pal.text, DT_SINGLELINE);
            text_out(dc, &u.view.caption, &mut Rect { l: p(PAD), t: p(38), r: p(W - PAD), b: p(54) }, u.fonts.cap, pal.muted, DT_SINGLELINE | DT_END_ELLIPSIS);
            // segmented control outline
            round_rect(dc, &Rect { l: p(PAD) - 1, t: p(62) - 1, r: p(W - PAD) + 1, b: p(94) + 1 }, pal.base, pal.line, p(4));
            // ✻ and the sentence
            let glyph_color = if u.view.busy && u.anim {
                let ms = u.pulse_t0.elapsed().as_millis() as f32 % 1200.0;
                let phase = (ms / 1200.0 * std::f32::consts::TAU).cos() * 0.5 + 0.5; // 1 -> 0 -> 1
                let opacity = 0.4 + 0.6 * phase;
                mix(pal.base, pal.clay, (opacity * 255.0) as u32)
            } else {
                pal.clay
            };
            text_out(dc, "\u{273B}", &mut Rect { l: p(PAD), t: p(110), r: p(PAD + 20), b: p(134) }, u.fonts.glyph, glyph_color, DT_SINGLELINE);
            let text_color = match u.fade_t0 {
                Some(t0) => {
                    let x = (t0.elapsed().as_millis() as f32 / 200.0).min(1.0);
                    let eased = 1.0 - (1.0 - x) * (1.0 - x); // decelerate
                    mix(pal.base, pal.text, (eased * 255.0) as u32)
                }
                None => pal.text,
            };
            text_out(dc, &u.view.summary, &mut Rect { l: p(PAD + 26), t: p(106), r: p(W - PAD), b: p(106 + 56) }, u.fonts.serif, text_color, DT_WORDBREAK | DT_END_ELLIPSIS);
            // list
            let top = 172;
            hline(dc, p(PAD), p(W - PAD), p(top), pal.line, d);
            for (k, row) in u.view.rows.iter().take(7).enumerate() {
                let y = top + 32 * k as i32;
                text_out(dc, &row.name, &mut Rect { l: p(PAD), t: p(y), r: p(W - PAD - 160), b: p(y + 32) }, u.fonts.text, pal.text, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                let sc = if row.killed { pal.kill } else { pal.muted };
                text_out(dc, &row.state, &mut Rect { l: p(W - PAD - 160), t: p(y), r: p(W - PAD - 64), b: p(y + 32) }, u.fonts.text, sc, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
                let mb = if row.mb > 0 { format!("{} MB", row.mb) } else { String::new() };
                text_out(dc, &mb, &mut Rect { l: p(W - PAD - 56), t: p(y), r: p(W - PAD), b: p(y + 32) }, u.fonts.cap, pal.subtle, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
                hline(dc, p(PAD), p(W - PAD), p(y + 32), pal.line, d);
            }
            let shown = u.view.rows.len().min(7);
            if u.view.rows.is_empty() {
                text_out(dc, "Nothing slowed or closed right now.", &mut Rect { l: p(PAD), t: p(top), r: p(W - PAD), b: p(top + 32) }, u.fonts.text, pal.subtle, DT_SINGLELINE | DT_VCENTER);
            } else if u.view.rows.len() + u.view.more > shown {
                let y = top + 32 * shown as i32;
                let more = u.view.rows.len() + u.view.more - shown;
                text_out(dc, &format!("and {more} more"), &mut Rect { l: p(PAD), t: p(y), r: p(W - PAD), b: p(y + 24) }, u.fonts.cap, pal.subtle, DT_SINGLELINE | DT_VCENTER);
            }
            let hk = if u.view.settings[4] { "Ctrl+Alt+F9 \u{00B7} F12" } else { "" };
            text_out(dc, hk, &mut Rect { l: p(PAD), t: p(H - PAD - 32), r: p(W - PAD - 140), b: p(H - PAD) }, u.fonts.cap, pal.muted, DT_SINGLELINE | DT_VCENTER);
        }
        Page::Apps => {
            text_out(
                dc,
                "What AI Mode does with each app. Click to change.",
                &mut Rect { l: p(PAD), t: p(44), r: p(W - PAD), b: p(64) },
                u.fonts.cap,
                pal.muted,
                DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            hline(dc, p(PAD), p(W - PAD), p(72), pal.line, d);
            if u.view.apps.len() > APP_SLOTS {
                let last = (u.scroll + APP_SLOTS).min(u.view.apps.len());
                let s = format!("{}\u{2013}{} of {}, scroll", u.scroll + 1, last, u.view.apps.len());
                text_out(dc, &s, &mut Rect { l: p(PAD), t: p(H - PAD - 32), r: p(W - PAD - 176), b: p(H - PAD) }, u.fonts.cap, pal.subtle, DT_SINGLELINE | DT_VCENTER);
            }
        }
        Page::Settings => {
            let path = crate::prefs::path().display().to_string();
            text_out(
                dc,
                &format!("Your settings and app choices: {path}"),
                &mut Rect { l: p(PAD), t: p(H - PAD - 40), r: p(W - PAD), b: p(H - PAD) },
                u.fonts.cap,
                pal.subtle,
                DT_WORDBREAK | DT_END_ELLIPSIS,
            );
        }
    }
}

fn label_of(h: isize) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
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
    unsafe { SetBkMode(dc, TRANSPARENT) };
    fill(dc, &rc, pal.base);
    match id {
        CMD_MODE_OFF | CMD_MODE_EFFICIENT | CMD_MODE_AI => {
            let mode = match id {
                CMD_MODE_OFF => Mode::Off,
                CMD_MODE_EFFICIENT => Mode::Efficient,
                _ => Mode::Ai,
            };
            let on = u.view.mode == mode;
            let inner = Rect { l: rc.l + 1, t: rc.t + 1, r: rc.r - 1, b: rc.b - 1 };
            if on || pressed {
                fill(dc, &inner, if pressed && !on { pal.sunken } else { pal.row });
            }
            if id != CMD_MODE_OFF {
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
        CMD_PAGE_APPS | CMD_PAGE_SETTINGS => {
            let label = if id == CMD_PAGE_APPS { "Apps" } else { "Settings" };
            text_out(dc, label, &mut rc.clone(), u.fonts.text, if pressed { pal.text } else { pal.muted }, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        CMD_RELAUNCH => {
            let label = if u.view.relaunchable > 0 { format!("Relaunch apps ({})", u.view.relaunchable) } else { "Relaunch apps".into() };
            if disabled {
                round_rect(dc, &rc, pal.sunken, pal.line, p(4));
                text_out(dc, &label, &mut rc.clone(), u.fonts.bold, pal.subtle, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            } else {
                let c = if pressed { mix(pal.clay, pal.on_clay, 40) } else { pal.clay };
                round_rect(dc, &rc, c, c, p(4));
                text_out(dc, &label, &mut rc.clone(), u.fonts.bold, pal.on_clay, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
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
            let mut r = Rect { l: rc.l + p(6), ..rc };
            text_out(dc, &label_of(di.hwnd_item), &mut r, u.fonts.bold, pal.text, DT_VCENTER | DT_SINGLELINE);
        }
        _ if (CMD_SETTING..CMD_SETTING + SETTING_LABELS.len()).contains(&id) => {
            let k = id - CMD_SETTING;
            let on = u.view.settings[k];
            text_out(dc, SETTING_LABELS[k], &mut Rect { r: rc.r - p(56), ..rc }, u.fonts.text, pal.text, DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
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
                    fill(dc, &rc, pal.row);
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
                let label = if *by_claude { format!("\u{273B} {}", choice.label()) } else { choice.label().to_string() };
                text_out(dc, &label, &mut chip.clone(), u.fonts.cap, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                hline(dc, rc.l, rc.r, rc.b - px(d, 1).max(1), pal.line, d);
            }
        }
        _ => {}
    }
    if focused {
        focus_ring(dc, &rc, &pal, d);
    }
}

unsafe extern "system" fn flyout_proc(h: isize, msg: u32, w: usize, l: isize) -> isize {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            // SAFETY: zeroed PAINTSTRUCT is filled by BeginPaint.
            let mut ps: PaintStruct = unsafe { std::mem::zeroed() };
            let dc = unsafe { BeginPaint(h, &mut ps) };
            let mut rc = Rect::default();
            unsafe { GetClientRect(h, &mut rc) };
            // double-buffered: no flicker while the ✻ pulses
            let mem = unsafe { CreateCompatibleDC(dc) };
            let bmp = unsafe { CreateCompatibleBitmap(dc, rc.r, rc.b) };
            let old = unsafe { SelectObject(mem, bmp) };
            with_ui(|u| paint(u, mem));
            unsafe {
                BitBlt(dc, 0, 0, rc.r, rc.b, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
                DeleteObject(bmp);
                DeleteDC(mem);
                EndPaint(h, &ps);
            }
            0
        }
        WM_DRAWITEM => {
            // SAFETY: lParam of WM_DRAWITEM points at a DRAWITEMSTRUCT for this call.
            let di = unsafe { &*(l as *const DrawItem) };
            with_ui(|u| draw_item(u, di));
            1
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
            let action = with_ui(|u| {
                if id == CMD_BACK {
                    u.page = Page::Main;
                    layout(u);
                    return None;
                }
                if id == CMD_PAGE_APPS || id == CMD_PAGE_SETTINGS {
                    u.page = if id == CMD_PAGE_APPS { Page::Apps } else { Page::Settings };
                    u.scroll = 0;
                    layout(u);
                    return Some((u.owner, 0usize, 0isize)); // the agent fills the page
                }
                let arg = if (CMD_APP..CMD_APP + APP_SLOTS).contains(&id) { (u.scroll + id - CMD_APP) as isize } else { 0 };
                Some((u.owner, id, arg))
            })
            .flatten();
            if let Some((owner, id, arg)) = action {
                unsafe { PostMessageW(owner, WM_UICMD, id, arg) };
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((w >> 16) & 0xFFFF) as u16 as i16;
            with_ui(|u| {
                if u.page != Page::Apps {
                    return;
                }
                let max = u.view.apps.len().saturating_sub(APP_SLOTS);
                u.scroll = if delta < 0 { (u.scroll + 3).min(max) } else { u.scroll.saturating_sub(3) };
                layout(u);
            });
            0
        }
        WM_ACTIVATE => {
            if w & 0xFFFF == 0 {
                hide(); // focus went elsewhere: a flyout closes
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
                // only the summary band animates
                let d = u.dpi;
                let band = Rect { l: 0, t: px(d, 100), r: px(d, W), b: px(d, 166) };
                unsafe { InvalidateRect(h, &band, 0) };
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
                u.dpi = ((w >> 16) & 0xFFFF) as u32;
                drop_fonts(&u.fonts);
                u.fonts = make_fonts(u.dpi);
                // SAFETY: lParam of WM_DPICHANGED is the suggested window RECT.
                let r = unsafe { &*(l as *const Rect) };
                unsafe { SetWindowPos(h, HWND_TOPMOST, r.l, r.t, r.r - r.l, r.b - r.t, 0) };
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
