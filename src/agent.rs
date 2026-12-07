//! The windowless agent behind `opti-loader.exe`. Runs at sign-in and:
//! 1. first moves background GPU work to the iGPU: restarts the [igpu] apps still on the
//!    discrete GPU, and gives windowless background apps that touch the discrete GPU the
//!    Windows "power saving GPU" preference (they start on the iGPU from then on);
//! 2. runs the mode you picked:
//!    - Passive closes idle bloat (your "Stay closed" apps, unused for 10 min, 150 MB+);
//!    - Normal adds efficiency mode (EcoQoS, below-normal priority, low memory priority) for
//!      every non-essential process except the app in front, which runs free;
//!    - Aggressive slows to idle priority, trims memory, and closes bloat after 2 min;
//!    - AI Workload closes every app but Windows, the AI apps and "Never close" apps.
//!    A foreground hook flips efficiency mode on every app switch; a 15 s sweep catches new
//!    processes. Games, AI apps (and everything they started), system and real-time audio
//!    or capture apps are never slowed.
//!
//! Cost model: no polling of the foreground; one ~5 ms snapshot per app switch and per sweep,
//! one cheap name check per minute for bloat (the worker starts only when some is running).

use crate::act::{self, OpenErr};
use crate::offload::{self, Ensured};
use crate::prefs::{self, Prefs};
use crate::rules::{Classifier, Config, Mode, eq_name};
use crate::sys::{self, Snapshot, dos_path, image_path, wide};
use crate::{aimode, detect, gpu, pick_session, ui};
use std::cell::RefCell;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::ptr::null;
use std::time::{Duration, Instant};

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(wc: *const WndClass) -> u16;
    fn CreateWindowExW(
        ex: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: isize,
        menu: isize, inst: isize, param: *const c_void,
    ) -> isize;
    fn DefWindowProcW(h: isize, msg: u32, w: usize, l: isize) -> isize;
    fn GetMessageW(m: *mut Msg, h: isize, min: u32, max: u32) -> i32;
    fn DispatchMessageW(m: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
    fn SetTimer(h: isize, id: usize, ms: u32, f: *const c_void) -> usize;
    fn KillTimer(h: isize, id: usize) -> i32;
    fn SetWinEventHook(min: u32, max: u32, module: isize, f: WinEventProc, pid: u32, tid: u32, flags: u32) -> isize;
    fn UnhookWinEvent(h: isize) -> i32;
    fn FindWindowW(class: *const u16, title: *const u16) -> isize;
    fn PostMessageW(h: isize, msg: u32, w: usize, l: isize) -> i32;
    fn MessageBoxW(h: isize, text: *const u16, caption: *const u16, kind: u32) -> i32;
    fn EnumChildWindows(parent: isize, cb: unsafe extern "system" fn(isize, isize) -> i32, l: isize) -> i32;
    fn DestroyWindow(h: isize) -> i32;
    fn RegisterHotKey(h: isize, id: i32, mods: u32, vk: u32) -> i32;
    fn UnregisterHotKey(h: isize, id: i32) -> i32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn SetProcessDpiAwarenessContext(ctx: isize) -> i32;
    fn AllowSetForegroundWindow(pid: u32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn CreateMutexW(attrs: *const c_void, owner: i32, name: *const u16) -> isize;
    fn GetLastError() -> u32;
    fn GetLocalTime(t: *mut [u16; 8]);
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn WaitForSingleObject(h: isize, ms: u32) -> u32;
    fn CloseHandle(h: isize) -> i32;
    fn GetSystemTimeAsFileTime(t: *mut i64);
}

type WinEventProc = unsafe extern "system" fn(isize, u32, isize, i32, i32, u32, u32);
type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

/// WNDCLASSW (x64).
#[repr(C)]
struct WndClass {
    style: u32,
    proc_: WndProc,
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

/// MSG (x64).
#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: [i32; 2],
    private: u32,
}
const _: () = assert!(size_of::<Msg>() == 48);

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;
const WM_TIMER: u32 = 0x0113;
const WM_HOTKEY: u32 = 0x0312;
const HOTKEY_MODE: i32 = 1;
const HOTKEY_RELAUNCH: i32 = 2;
const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;
const ERROR_ALREADY_EXISTS: u32 = 183;
const MB_ICONINFORMATION: u32 = 0x40;
const MB_ICONERROR: u32 = 0x10;
const PRIORITY_ABOVE_NORMAL: [u32; 3] = [0x8000, 0x0080, 0x0100]; // above normal, high, realtime

const CLASS: &str = "OptiLoaderAgent";
const APP: &str = "Opti-Loader";
const RUN_NAME: &str = "OptiLoader";
const TIMER_SWEEP: usize = 1;
const TIMER_STOP: usize = 2;
const TIMER_FG: usize = 3;
/// Ctrl+Alt+F9 once cycles Passive/Normal/Aggressive; twice within this long toggles AI Workload.
const TIMER_HOTKEY: usize = 4;
const DOUBLE_PRESS_MS: u32 = 600;
/// Foreground changes settle for this long before we act (Alt-Tab passes through the switcher).
const FG_DEBOUNCE_MS: u32 = 75;
const NORMAL: u32 = 0x0020;
const BELOW_NORMAL: u32 = 0x4000;
const IDLE: u32 = 0x0040;
/// The exact states efficiency mode leaves (below-normal or, in Aggressive, idle priority,
/// with low memory priority). A process that shows one without being ours inherited it
/// from a slowed parent.
fn inherited(sig: (u32, u32)) -> bool {
    sig == (BELOW_NORMAL, 2) || sig == (IDLE, 2)
}
/// Idle bloat is looked for every this many sweeps (60 s).
const BLOAT_EVERY: u32 = 4;
const SWEEP_MS: u32 = 15_000;
/// iGPU passes after start, in seconds: apps started at sign-in come up over a few minutes.
const IGPU_PASSES: [u64; 5] = [0, 30, 90, 180, 300];
const DISCOVER_EVERY: Duration = Duration::from_secs(600);
/// Discovery leaves alone processes younger than this (a game still opening its window)
/// and anything holding more than `DISCOVER_MAX` on the discrete GPU (likely a game).
const DISCOVER_MIN_AGE_S: i64 = 180;
const DISCOVER_MAX: u64 = 512 << 20;

fn data_dir() -> PathBuf {
    act::journal_path().parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

fn install_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("Programs").join(APP)
}

/// Append-only log with local timestamps; restarted when it passes 1 MB.
struct Log(Option<std::fs::File>);

impl Log {
    fn open() -> Log {
        let dir = data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("agent.log");
        if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::rename(&p, dir.join("agent.old.log"));
        }
        Log(std::fs::OpenOptions::new().create(true).append(true).open(p).ok())
    }
    fn line(&mut self, s: &str) {
        let mut t = [0u16; 8];
        unsafe { GetLocalTime(&mut t) };
        if let Some(f) = self.0.as_mut() {
            let _ = writeln!(f, "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {s}", t[0], t[1], t[3], t[4], t[5], t[6]);
        }
    }
}

/// A process we put in efficiency mode, with what to put back.
struct Thr {
    pid: u32,
    create: i64,
    prio: u32,
    memp: u32,
    name: String,
}

struct Agent {
    cfg: Config,
    snap: Snapshot,
    c: Classifier,
    path: Vec<u16>,
    me: u32,
    session: u32,
    throttled: Vec<Thr>,
    /// Processes we can't open, or that set their own above-normal priority: left alone.
    skip: Vec<(u32, i64)>,
    fg: u32,
    start: Instant,
    passes: usize,
    last_discovery: Instant,
    discovered: Vec<String>,
    log: Log,
    journal: PathBuf,
    hwnd: isize,
    pending_fg: u32,
    game_running: bool,
    /// Lowercase exe names of apps in a call (mic or camera in use): never slowed.
    in_call: Vec<String>,
    /// Lowercase exe names of apps you could hear in the last 45 s (checked every sweep):
    /// never slowed, never killed as unused.
    sounding: Vec<String>,
    heard: Vec<(String, Instant)>,
    /// Lowercase exe names of apps with audio open on a Bluetooth device (headset, speaker,
    /// its mic): never slowed, killed or restarted, so the headset never drops.
    bluetooth: Vec<String>,
    /// What the last sweep spared and why, to log only changes.
    last_spared: Vec<String>,
    /// Lowercase exe names of the launchers a running game was started from (Epic for
    /// Fortnite): they and their helpers stay; other launchers don't.
    game_launchers: Vec<String>,
    /// Processes we already lifted back to normal after they inherited efficiency mode.
    normalized: Vec<(u32, i64)>,
    prefs: Prefs,
    /// AI Workload's worker is pausing apps.
    busy: bool,
    /// The flyout's sentence: the last result.
    summary: String,
    /// "AI session · LM Studio", "Game session · Deadlock" or "Desktop".
    caption: String,
    /// Apps AI Workload left running (asking to save, in a call, owning the clipboard).
    left_open: Vec<String>,
    /// The Apps page as last shown, so a click maps to the right app.
    apps_shown: Vec<String>,
    /// Claude Code's exe, if installed (checked when the Apps page opens).
    claude_exe: Option<PathBuf>,
    /// Claude's review is running.
    reviewing: bool,
    /// A first Ctrl+Alt+F9 is waiting to see if a second one follows.
    hotkey_pending: bool,
    /// The mode to go back to when AI Workload ends.
    before_ai: prefs::Mode,
    /// (lowercase exe name, last time it was the app in front): idle bloat is what isn't here.
    fg_seen: Vec<(String, Instant)>,
    /// The sweep's worker is closing apps.
    bloat_busy: bool,
    ticks: u32,
    /// When AI Workload finished its first pass: apps that start by themselves after it die.
    ai_started: Option<Instant>,
    /// CPU time per exe name at the last sweep, and when, for `busy_names`.
    cpu_prev: Vec<(String, i64)>,
    cpu_at: Instant,
    /// Exe names over 5% of a core since the last sweep: in use, never killed as unused.
    busy_names: Vec<String>,
    /// (lowercase exe name, when) of recent sweep kills, and the names something keeps
    /// restarting (killed 3 times in 10 min): those are left alone for this session.
    kills: Vec<(String, Instant)>,
    given_up: Vec<String>,
}

thread_local! {
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `i` or one of its ancestors (up to 16 levels) is named in `list`.
fn in_tree_of(t: &crate::sys::Table, c: &Classifier, i: usize, list: &[Box<str>]) -> bool {
    let mut k = i;
    for _ in 0..16 {
        if Config::listed(list, t.name(k)) {
            return true;
        }
        match c.parent(t, k) {
            Some(p) => k = p,
            None => return false,
        }
    }
    false
}

thread_local! {
    static AGENT: RefCell<Option<Agent>> = const { RefCell::new(None) };
}

fn with_agent(f: impl FnOnce(&mut Agent)) {
    with_agent_ok(f);
}

/// Like `with_agent`; false when the agent was busy (borrowed) and `f` didn't run.
fn with_agent_ok(f: impl FnOnce(&mut Agent)) -> bool {
    AGENT.with(|a| match a.try_borrow_mut() {
        Ok(mut g) => match g.as_mut() {
            Some(agent) => {
                f(agent);
                true
            }
            None => false,
        },
        Err(_) => false,
    })
}

/// "A", "A and B", "A, B and C".
fn join_names(names: &[String]) -> String {
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        n => format!("{} and {}", names[..n - 1].join(", "), names[n - 1]),
    }
}

fn now_filetime() -> i64 {
    let mut t = 0i64;
    unsafe { GetSystemTimeAsFileTime(&mut t) };
    t
}

impl Agent {
    /// Re-reads processes and the session (game / AI), so protection is current.
    fn refresh(&mut self) -> bool {
        if let Err(e) = self.snap.refresh() {
            self.log.line(&format!("snapshot failed: {e}"));
            return false;
        }
        let det = detect(&self.cfg, &self.snap, &mut self.path);
        self.game_running = !det.games.is_empty();
        self.caption = match (det.games.first(), det.ais.is_empty()) {
            (Some(&g), _) => format!("Game session \u{00B7} {}", ui::friendly(&String::from_utf16_lossy(self.snap.t.name(g)))),
            (None, false) => "AI session \u{00B7} LM Studio".into(),
            (None, true) => "Desktop".into(),
        };
        self.in_call = offload::apps_in_call();
        let (s, _) = pick_session(&det, None);
        // Passive: the agent never kills, so no app is "killed by this mode" here.
        self.c.run(&self.cfg, &self.snap.t, Mode::Passive, s, &det.root, self.me);
        let t = &self.snap.t;
        let mut launchers: Vec<String> = Vec::new();
        for &g in &det.games {
            let mut k = g;
            for _ in 0..16 {
                let Some(p) = self.c.parent(t, k) else { break };
                if Config::listed(&self.cfg.launchers, t.name(p)) {
                    let n = String::from_utf16_lossy(t.name(p)).to_ascii_lowercase();
                    if !launchers.contains(&n) {
                        launchers.push(n);
                    }
                }
                k = p;
            }
        }
        self.game_launchers = launchers;
        true
    }

    /// The foreground app's processes: its exe name everywhere, plus (unless it is the
    /// shell or a protected app) everything it started, e.g. Claude's tools.
    fn free_set(&self) -> Vec<bool> {
        let t = &self.snap.t;
        let n = t.procs.len();
        let mut free = vec![false; n];
        let Some(mut fi) = (0..n).find(|&i| t.procs[i].pid == self.fg) else { return free };
        // UWP apps: the window belongs to ApplicationFrameHost; the app is a child window's owner
        if eq_name(t.name(fi), "applicationframehost.exe") {
            if let Some(real) = uwp_child_pid(unsafe { act::GetForegroundWindow() }, self.fg) {
                if let Some(j) = (0..n).find(|&i| t.procs[i].pid == real) {
                    fi = j;
                }
            }
        }
        let mut root = fi;
        for _ in 0..64 {
            match self.c.parent(t, root) {
                Some(p) if t.name(p) == t.name(fi) => root = p,
                _ => break,
            }
        }
        let tree = !self.c.protected[root];
        for i in 0..n {
            // in a call or playing sound (music, a video): efficiency mode's slow cores and timer
            // coalescing make audio and video stutter, so these run free like the app in front
            let calling = self.in_call.iter().chain(&self.sounding).chain(&self.bluetooth).any(|x| eq_name(t.name(i), x));
            if t.name(i) == t.name(fi) || calling {
                free[i] = true;
                continue;
            }
            if tree {
                let (mut k, mut d) = (i, 0);
                while d < 64 {
                    match self.c.parent(t, k) {
                        Some(p) if p == root => {
                            free[i] = true;
                            break;
                        }
                        Some(p) => k = p,
                        None => break,
                    }
                    d += 1;
                }
            }
        }
        free
    }

    /// Efficiency mode for every non-essential process except the foreground app (Normal and
    /// up).
    fn apply(&mut self) {
        // never an explicit working-set trim: emptying many processes at once makes every core
        // flush its TLB (game stutter), and they fault it all back in; low memory priority lets
        // Windows take their RAM first, gradually, only when it needs it
        let trim = false;
        // fresh in every mode: Passive's bloat check and the foreground record read it too
        if !self.refresh() {
            return;
        }
        if !self.prefs.mode.slows() {
            if !self.throttled.is_empty() {
                self.release_all();
            }
            self.refresh_ui();
            return;
        }
        let free = self.free_set();
        let t = &self.snap.t;
        let n = t.procs.len();
        let want: Vec<bool> = (0..n)
            .map(|i| {
                let p = t.procs[i];
                p.pid > 4
                    && p.pid != self.me
                    && p.session == self.session
                    && !self.c.protected[i]
                    && !free[i]
                    && !Config::listed(&self.cfg.launchers, t.name(i))
                    && !in_tree_of(t, &self.c, i, &self.cfg.keep_gpu)
                    && !self.skip.iter().any(|s| s.0 == p.pid && s.1 == p.create)
            })
            .collect();
        let mut by_pid: Vec<(u32, usize)> = (0..n).map(|i| (t.procs[i].pid, i)).collect();
        by_pid.sort_unstable();
        let index = |pid: u32| by_pid.binary_search_by_key(&pid, |e| e.0).ok().map(|k| by_pid[k].1);
        let mut changed = false;
        let mut freed = 0;
        let mut errors: Vec<String> = Vec::new();

        // give back what is now foreground or protected; forget what exited
        self.throttled.retain(|th| {
            let Some(i) = index(th.pid).filter(|&i| t.procs[i].create == th.create) else {
                changed = true;
                return false;
            };
            if want[i] {
                return true;
            }
            changed = true;
            freed += 1;
            match act::unthrottle_pid(th.pid, th.create, th.prio, th.memp) {
                Ok(()) | Err(OpenErr::Gone) => {}
                Err(e) => errors.push(format!("release {} ({}): {}", th.name, th.pid, e.text())),
            }
            false
        });

        let mut added = 0;
        for i in 0..n {
            if !want[i] {
                continue;
            }
            let p = t.procs[i];
            if self.throttled.iter().any(|th| th.pid == p.pid && th.create == p.create) {
                continue;
            }
            // an app that raised its own priority (audio, capture) knows it needs the CPU
            match act::priorities_of(p.pid, p.create) {
                Some((prio, _)) if PRIORITY_ABOVE_NORMAL.contains(&prio) => {
                    self.skip.push((p.pid, p.create));
                    continue;
                }
                Some(_) => {}
                None => {
                    self.skip.push((p.pid, p.create)); // not ours to open (elevated, other user)
                    continue;
                }
            }
            match act::throttle_pid(p.pid, p.create, trim) {
                Ok((prio, memp)) => {
                    // inherited from a slowed parent: its real state is normal
                    let (prio, memp) = if inherited((prio, memp)) { (NORMAL, 5) } else { (prio, memp) };
                    self.throttled.push(Thr {
                        pid: p.pid,
                        create: p.create,
                        prio,
                        memp,
                        name: String::from_utf16_lossy(t.name(i)),
                    });
                    added += 1;
                    changed = true;
                }
                Err(OpenErr::Gone) => {}
                Err(_) => self.skip.push((p.pid, p.create)),
            }
        }
        // Lift processes that inherited efficiency mode from a slowed parent but must run
        // free: the foreground app and AI apps (never games: we don't open their processes).
        let mut lifted = 0;
        for i in 0..n {
            let p = t.procs[i];
            let ai = Config::listed(&self.cfg.ai, t.name(i));
            if p.session != self.session
                || !(ai || (free[i] && !self.c.protected[i]))
                || self.throttled.iter().any(|th| th.pid == p.pid && th.create == p.create)
                || self.normalized.iter().any(|s| s.0 == p.pid && s.1 == p.create)
            {
                continue;
            }
            if act::priorities_of(p.pid, p.create).is_some_and(inherited)
                && act::unthrottle_pid(p.pid, p.create, NORMAL, 5).is_ok()
            {
                lifted += 1;
            }
            self.normalized.push((p.pid, p.create));
        }
        if lifted > 0 {
            errors.push(format!("lifted {lifted} processes that had inherited efficiency mode"));
        }
        // forget skipped processes that exited, so pids can be reused safely
        let alive = |s: &(u32, i64)| index(s.0).is_some_and(|i| t.procs[i].create == s.1);
        self.skip.retain(alive);
        self.normalized.retain(alive);
        for e in errors {
            self.log.line(&e);
        }
        if changed {
            if added + freed > 0 {
                let fg = (0..n).find(|&i| t.procs[i].pid == self.fg).map(|i| String::from_utf16_lossy(t.name(i)));
                self.log.line(&format!(
                    "efficiency: +{added} -{freed}, {} in efficiency mode; foreground {}",
                    self.throttled.len(),
                    fg.as_deref().unwrap_or("?")
                ));
            }
            self.write_journal();
            self.refresh_ui();
        }
    }

    /// Restarts [igpu] apps still on the discrete GPU, then discovers windowless background
    /// apps on it and gives them the iGPU preference.
    fn igpu_pass(&mut self) {
        if !self.refresh() {
            return;
        }
        let v = match gpu::read() {
            Ok(v) => v,
            Err(e) => {
                self.log.line(&format!("iGPU pass skipped: VRAM counters unavailable ({e})"));
                return;
            }
        };
        let Some(luid) = gpu::low_power_luid().filter(|&l| !gpu::pdh_name(l).eq_ignore_ascii_case(&v.adapter)) else {
            self.log.line("iGPU pass skipped: no second GPU");
            return;
        };
        let mut moves = act::igpu_moves(&self.cfg, &self.snap.t, &self.c, &v, luid);
        // an app with an audio stream open waits: restarting it reopens the stream, and a
        // Bluetooth headset switches profiles (stereo / hands-free) and drops for a moment
        let audio: Vec<u32> = crate::audio::session_peaks().into_iter().map(|s| s.0).collect();
        if !audio.is_empty() {
            let t = &self.snap.t;
            let names: Vec<&[u16]> = (0..t.procs.len()).filter(|&i| audio.contains(&t.procs[i].pid)).map(|i| t.name(i)).collect();
            for m in moves.iter_mut().filter(|m| m.skip.is_none()) {
                if names.iter().any(|n| *n == t.name(m.root)) {
                    m.skip = Some("audio stream open (a restart would drop a Bluetooth headset)");
                }
            }
        }
        if self.game_running && moves.iter().any(|m| m.skip.is_none()) {
            self.log.line("iGPU restarts postponed: a game is running");
        } else if moves.iter().any(|m| m.skip.is_none()) {
            let mut report = Vec::new();
            match act::igpu_restart(&self.cfg, &self.snap, &self.c, &moves, luid, &mut report) {
                Ok(_) => {}
                Err(e) => report.push(format!("restart failed: {e}")),
            }
            for l in report {
                self.log.line(l.trim());
            }
        }
        self.discover(&v);
        self.log.line(&format!("iGPU pass done: discrete GPU {} MB in use", v.adapter_used >> 20));
    }

    /// Windowless background processes on the discrete GPU get the iGPU preference (from
    /// their next start). Never: protected, games, AI, [keep-gpu], Windows' own, apps with a
    /// visible window (you use those), the young (a game still starting) or the huge.
    fn discover(&mut self, v: &gpu::Vram) {
        self.last_discovery = Instant::now();
        let t = &self.snap.t;
        let wins = act::top_windows();
        // exe names that own a visible window: the whole app counts as in use
        let mut windowed: Vec<&[u16]> = Vec::new();
        for &(pid, _) in &wins {
            if let Some(i) = (0..t.procs.len()).find(|&i| t.procs[i].pid == pid) {
                windowed.push(t.name(i));
            }
        }
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()).to_ascii_lowercase() + "\\";
        let now = now_filetime();
        let mut lines = Vec::new();
        for i in 0..t.procs.len() {
            let p = t.procs[i];
            let used = v.of(p.pid);
            let name = t.name(i);
            if used == 0
                || used > DISCOVER_MAX
                || p.session != self.session
                || self.c.protected[i]
                || (now - p.create) / 10_000_000 < DISCOVER_MIN_AGE_S
                || Config::listed(&self.cfg.keep_gpu, name)
                || Config::listed(&self.cfg.ai, name)
                || Config::listed(&self.cfg.ai_protect, name)
                || windowed.iter().any(|w| *w == name)
                || in_tree_of(t, &self.c, i, &self.cfg.keep_gpu)
            {
                continue;
            }
            if image_path(p.pid, &mut self.path) && self.cfg.is_game(&self.path) {
                continue;
            }
            let Some(exe) = dos_path(p.pid) else { continue };
            if exe.to_ascii_lowercase().starts_with(&windir) || self.discovered.iter().any(|d| d.eq_ignore_ascii_case(&exe)) {
                continue;
            }
            match offload::ensure(&exe) {
                Ok(Ensured::Set) => {
                    lines.push(format!("iGPU preference set (applies at its next start): {exe} ({} MB on the discrete GPU)", used >> 20));
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(data_dir().join("agent-igpu.txt"))
                        .and_then(|mut f| writeln!(f, "{exe}"));
                }
                Ok(_) => {}
                Err(e) => lines.push(format!("iGPU preference for {exe}: {e}")),
            }
            self.discovered.push(exe);
        }
        for l in lines {
            self.log.line(&l);
        }
    }

    fn tick(&mut self) {
        let el = self.start.elapsed().as_secs();
        let due = IGPU_PASSES.iter().filter(|&&s| el >= s).count();
        let igpu = self.prefs.igpu;
        if due > self.passes {
            self.passes = due;
            if igpu {
                self.igpu_pass();
            }
        } else if igpu && self.last_discovery.elapsed() >= DISCOVER_EVERY {
            if self.refresh() {
                if let Ok(v) = gpu::read() {
                    self.discover(&v);
                }
            }
        }
        self.note_sound();
        self.apply();
        self.note_fg();
        self.note_cpu();
        self.ticks = self.ticks.wrapping_add(1);
        // AI Workload looks every sweep (15 s) for apps that start by themselves; the others
        // every minute, so the scan never competes with a game for long
        if self.prefs.mode == prefs::Mode::Ai || self.ticks % BLOAT_EVERY == 0 {
            self.check_bloat();
        }
    }

    /// Remembers that the app in front is in use now (the snapshot is fresh from `apply`):
    /// its process and the ones above it up to the first protected one, so an app whose
    /// window belongs to a helper ("Riot Client.exe" under RiotClientServices) counts too.
    /// Store apps: the real app, not ApplicationFrameHost.
    fn note_fg(&mut self) {
        let t = &self.snap.t;
        let mut pid = self.fg;
        if let Some(i) = (0..t.procs.len()).find(|&i| t.procs[i].pid == pid) {
            if eq_name(t.name(i), "applicationframehost.exe") {
                pid = uwp_child_pid(unsafe { act::GetForegroundWindow() }, pid).unwrap_or(pid);
            }
        }
        let Some(mut i) = (0..t.procs.len()).find(|&i| t.procs[i].pid == pid) else { return };
        let mut names: Vec<String> = Vec::new();
        for _ in 0..16 {
            if self.c.protected[i] || eq_name(t.name(i), "explorer.exe") {
                break;
            }
            names.push(String::from_utf16_lossy(t.name(i)).to_ascii_lowercase());
            match self.c.parent(t, i) {
                Some(p) => i = p,
                None => break,
            }
        }
        let now = Instant::now();
        for name in names {
            self.mark_used(name, now);
        }
    }

    /// Saves settings. AI Workload is saved as the mode before it: a restart never starts
    /// in AI Workload, and comes back to what you had.
    fn save_prefs(&self) {
        let r = if self.prefs.mode == prefs::Mode::Ai {
            let mut p = self.prefs.clone();
            p.mode = self.before_ai;
            p.save()
        } else {
            self.prefs.save()
        };
        if let Err(e) = r {
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(data_dir().join("agent.log"))
                .and_then(|mut f| writeln!(f, "saving settings failed: {e}"));
        }
    }

    fn mark_used(&mut self, name: String, at: Instant) {
        match self.fg_seen.iter_mut().find(|(n, _)| *n == name) {
            Some(e) => e.1 = at,
            None => self.fg_seen.push((name, at)),
        }
    }

    /// Which apps play sound now, by exe name (all of an app's processes run free, as the
    /// app in front does: the sound may come from a helper).
    fn note_sound(&mut self) {
        let pids = crate::audio::playing_pids();
        let now = Instant::now();
        let t = &self.snap.t;
        for i in 0..t.procs.len() {
            if pids.binary_search(&t.procs[i].pid).is_ok() && !Config::listed(&self.cfg.listens, t.name(i)) {
                let n = String::from_utf16_lossy(t.name(i)).to_ascii_lowercase();
                match self.heard.iter_mut().find(|(h, _)| *h == n) {
                    Some(e) => e.1 = now,
                    None => self.heard.push((n, now)),
                }
            }
        }
        // one reading can fall in a pause between songs: audible in the last 45 s counts
        self.heard.retain(|(_, at)| at.elapsed().as_secs() < 45);
        let bt = crate::audio::bluetooth_pids();
        let mut bt_names: Vec<String> = Vec::new();
        for i in 0..t.procs.len() {
            // a listener (SignalRGB's loopback) doesn't own the headset: closing it can't drop it
            if bt.binary_search(&t.procs[i].pid).is_ok() && !Config::listed(&self.cfg.listens, t.name(i)) {
                let n = String::from_utf16_lossy(t.name(i)).to_ascii_lowercase();
                if !bt_names.contains(&n) {
                    bt_names.push(n);
                }
            }
        }
        if bt_names != self.bluetooth && !bt_names.is_empty() {
            self.log.line(&format!("Bluetooth audio (never touched): {}", bt_names.join(", ")));
        }
        self.bluetooth = bt_names;
        let names: Vec<String> = self.heard.iter().map(|(n, _)| n.clone()).collect();
        if names != self.sounding {
            self.log.line(&format!("playing sound (never slowed): {}", if names.is_empty() { "none".into() } else { names.join(", ") }));
        }
        self.sounding = names;
    }

    /// Which exe names are busy on the CPU: over 5% of one core since the last sweep (a
    /// download, a build, Claude working). Busy apps count as in use, whatever is in front.
    fn note_cpu(&mut self) {
        let t = &self.snap.t;
        let mut now: Vec<(String, i64)> = Vec::new();
        for i in 0..t.procs.len() {
            if t.procs[i].session != self.session {
                continue;
            }
            let name = String::from_utf16_lossy(t.name(i)).to_ascii_lowercase();
            match now.iter_mut().find(|(n, _)| *n == name) {
                Some(e) => e.1 += t.procs[i].cpu,
                None => now.push((name, t.procs[i].cpu)),
            }
        }
        let window = self.cpu_at.elapsed().as_nanos() as i64 / 100; // 100 ns units
        self.busy_names.clear();
        if window > 0 {
            for (name, cpu) in &now {
                let before = self.cpu_prev.iter().find(|(n, _)| n == name).map_or(*cpu, |e| e.1);
                if (cpu - before) * 20 >= window {
                    self.busy_names.push(name.clone());
                }
            }
        }
        self.cpu_prev = now;
        self.cpu_at = Instant::now();
    }

    /// The mode's sweep (see prefs::Mode::sweep): kills, on a worker thread, the apps you
    /// aren't using that this mode allows. In Passive and Normal a cheap pass over our own
    /// snapshot first, so the worker only starts when some "Stay closed" app is running.
    fn check_bloat(&mut self) {
        if self.busy || self.bloat_busy {
            return;
        }
        let mode = self.prefs.mode;
        let (bloat_idle, bloat_mb, apps_idle) = mode.sweep();
        let bloat_idle = if self.prefs.bloat { bloat_idle } else { u64::MAX };
        let ai_since_s = if mode == prefs::Mode::Ai { self.ai_started.map(|t| t.elapsed().as_secs()) } else { None };
        let first = bloat_idle.min(apps_idle.unwrap_or(u64::MAX));
        if ai_since_s.is_none() && self.start.elapsed().as_secs() < first {
            return; // just signed in: nothing has had the chance to be used yet
        }
        let used: Vec<(String, u64)> = self.fg_seen.iter().map(|(n, at)| (n.clone(), at.elapsed().as_secs())).collect();
        let observed_s = self.start.elapsed().as_secs();
        let mut busy = self.busy_names.clone();
        busy.extend(self.given_up.iter().cloned());
        let t = &self.snap.t;
        busy.extend(self.sounding.iter().cloned());
        busy.extend(self.bluetooth.iter().cloned());
        // the running game's own launcher (Epic for Fortnite, Steam for Deadlock) and its
        // helpers (steamwebhelper: the overlay) keep it running: in use. Other launchers aren't.
        busy.extend(self.game_launchers.iter().cloned());
        for i in 0..t.procs.len() {
            if self.c.parent(t, i).is_some_and(|p| self.game_launchers.iter().any(|l| eq_name(t.name(p), l))) {
                busy.push(String::from_utf16_lossy(t.name(i)).to_ascii_lowercase());
            }
        }
        if apps_idle.is_none() && ai_since_s.is_none() {
            if bloat_idle == u64::MAX {
                return;
            }
            // cheap pre-check: old enough, started by Explorer or nothing, Stay closed, unused
            let now = now_filetime();
            let mut seen: Vec<&[u16]> = Vec::new();
            let any = (0..t.procs.len()).any(|i| {
                let p = t.procs[i];
                let name = t.name(i);
                if p.session != self.session || (now - p.create) / 10_000_000 < bloat_idle as i64 || seen.contains(&name) {
                    return false;
                }
                if self.c.parent(t, i).is_some_and(|pi| !eq_name(t.name(pi), "explorer.exe")) {
                    return false;
                }
                seen.push(name);
                let n = String::from_utf16_lossy(name).to_ascii_lowercase();
                let recent = used.iter().any(|(u, s)| *u == n && *s < bloat_idle);
                !recent && !busy.contains(&n) && self.prefs.choice(&self.cfg, &n) == prefs::Choice::StayClosed
            });
            if !any {
                return;
            }
        }
        self.bloat_busy = true;
        let (cfg, prefs, me, hwnd) = (self.cfg.clone(), self.prefs.clone(), self.me, self.hwnd);
        std::thread::spawn(move || {
            let s = aimode::Sweep {
                used: &used,
                busy: &busy,
                bloat_idle_s: bloat_idle,
                bloat_min_mb: bloat_mb,
                apps_idle_s: apps_idle,
                ai_since_s,
                observed_s,
            };
            let r = aimode::close_idle(&cfg, &prefs, me, &s);
            let b = Box::into_raw(Box::new(r));
            if unsafe { PostMessageW(hwnd, ui::WM_BLOATDONE, 0, b as isize) } == 0 {
                // SAFETY: not posted, so the box is still ours.
                drop(unsafe { Box::from_raw(b) });
            }
        });
    }
    fn finish_bloat(&mut self, r: Result<aimode::Outcome, String>) {
        self.bloat_busy = false;
        match r {
            Ok(o) => {
                if !o.closed.is_empty() {
                    let now = Instant::now();
                    self.kills.retain(|(_, at)| at.elapsed().as_secs() < 600);
                    for c in &o.closed {
                        let name = c.name.to_ascii_lowercase();
                        self.kills.push((name.clone(), now));
                        if self.kills.iter().filter(|(n, _)| *n == name).count() >= 3 && !self.given_up.contains(&name) {
                            self.log.line(&format!("{} keeps coming back (killed 3 times in 10 min): leaving it alone", c.name));
                            self.given_up.push(name);
                        }
                    }
                    let names: Vec<String> = o.closed.iter().map(|c| format!("{} ({} MB)", c.name, c.mb)).collect();
                    self.log.line(&format!("idle bloat closed: {}", names.join(", ")));
                    let friendly: Vec<String> = o.closed.iter().map(|c| ui::friendly(&c.name)).collect();
                    let mb: u64 = o.closed.iter().map(|c| c.mb).sum();
                    // AI Workload's own sentence wins if it started meanwhile
                    if !self.busy && self.prefs.mode != prefs::Mode::Ai {
                        self.summary = format!("Closed {} (unused, {mb} MB).", join_names(&friendly));
                    }
                }
                if !o.left_open.is_empty() {
                    self.log.line(&format!("idle bloat left running: {}", o.left_open.join(", ")));
                }
                if o.spared != self.last_spared {
                    if !o.spared.is_empty() {
                        self.log.line(&format!("spared (would be killed, but in use): {}", o.spared.join(", ")));
                    }
                    self.last_spared = o.spared.clone();
                }
                if !o.failed.is_empty() {
                    self.log.line(&format!("idle bloat could not close: {}", o.failed.join(", ")));
                }
                // what refused (asking to save) or failed waits a full idle period, not a minute
                let now = Instant::now();
                for n in o.left_open.iter().chain(&o.failed) {
                    let name = n.split(':').next().unwrap_or(n).trim().to_ascii_lowercase();
                    self.mark_used(name, now);
                }
            }
            Err(e) => self.log.line(&format!("idle bloat check failed: {e}")),
        }
        self.refresh_ui();
    }

    /// Current efficiency set, rewritten whole (tmp + rename) so a crash leaves a usable record.
    fn write_journal(&mut self) {
        if self.throttled.is_empty() {
            let _ = std::fs::remove_file(&self.journal);
            return;
        }
        let mut body = String::new();
        for th in &self.throttled {
            body.push_str(&format!("T\t{}\t{}\t{}\t{}\t{}\n", th.pid, th.create, th.prio, th.memp, th.name));
        }
        let tmp = self.journal.with_extension("tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &self.journal);
        }
    }

    /// Switches mode. AI Workload closes apps on a worker thread (the window keeps answering
    /// and the ✻ pulses); its result comes back as `ui::WM_AIDONE`. Leaving AI Workload
    /// relaunches what it closed and you want back.
    fn set_mode(&mut self, m: prefs::Mode) {
        if self.busy || m == self.prefs.mode {
            return;
        }
        let was = self.prefs.mode;
        self.ai_started = None;
        if was == prefs::Mode::Ai {
            self.leave_ai();
        } else {
            self.summary.clear();
        }
        if m == prefs::Mode::Ai {
            self.before_ai = was;
            self.prefs.mode = m;
            self.ai_started = Some(Instant::now());
            self.busy = true;
            self.summary = "Closing every app except Windows and your AI\u{2026}".into();
            self.log.line("AI Workload: closing every app except Windows, the AI apps and your Never close apps");
            let (cfg, prefs, me, hwnd) = (self.cfg.clone(), self.prefs.clone(), self.me, self.hwnd);
            std::thread::spawn(move || {
                let r = aimode::close_all(&cfg, &prefs, me, false, None);
                let b = Box::into_raw(Box::new(r));
                if unsafe { PostMessageW(hwnd, ui::WM_AIDONE, 0, b as isize) } == 0 {
                    // SAFETY: the message was not posted, so we still own the box.
                    drop(unsafe { Box::from_raw(b) });
                }
            });
        } else {
            self.prefs.mode = m;
            // slowed at the old level (trimmed or not): put back, then slow again
            if !self.throttled.is_empty() {
                self.release_all();
            }
            self.apply();
            self.check_bloat(); // a stricter mode acts now, not at the next minute
        }
        self.save_prefs();
        self.refresh_ui();
    }

    /// Relaunches what AI Workload closed and you want back (by each app's choice).
    fn leave_ai(&mut self) {
        let (started, stayed, failed) = aimode::relaunch(&self.cfg, &self.prefs);
        self.log.line(&format!("left AI Workload: relaunched {}; stayed closed {}", started.join(", "), stayed.join(", ")));
        for f in &failed {
            self.log.line(&format!("relaunch failed: {f}"));
        }
        let names: Vec<String> = started.iter().map(|n| ui::friendly(n)).collect();
        self.summary = if names.is_empty() { "Nothing to relaunch.".into() } else { format!("Relaunched {}.", join_names(&names)) };
        if !failed.is_empty() {
            self.summary.push_str(&format!(" {} didn't start; see the log.", failed.len()));
        }
        self.left_open.clear();
    }

    fn finish_ai(&mut self, r: Result<aimode::Outcome, String>) {
        self.busy = false;
        match r {
            Ok(o) => {
                let sep = ui::decimal_sep();
                let gb = |b: i64| format!("{:.1}", b.max(0) as f64 / (1u64 << 30) as f64).replace('.', &sep.to_string());
                self.summary = format!("Closed {} apps. Freed {} GB RAM, {} GB VRAM.", o.closed.len(), gb(o.freed_ram), gb(o.freed_vram));

                let closed: Vec<String> = o.closed.iter().map(|c| c.name.clone()).collect();
                self.log.line(&format!("AI Workload closed {} apps: {}", closed.len(), closed.join(", ")));
                if !o.left_open.is_empty() {
                    self.log.line(&format!("AI Workload left running: {}", o.left_open.join(", ")));
                }
                if !o.spared.is_empty() {
                    self.log.line(&format!("AI Workload spared: {}", o.spared.join(", ")));
                }
                if !o.failed.is_empty() {
                    self.log.line(&format!("AI Workload failed on: {}", o.failed.join(", ")));
                }
                self.left_open = o.left_open;
            }
            Err(e) => {
                // nothing (or only part) happened: back to where we were
                self.log.line(&format!("AI Workload stopped: {e}"));
                self.prefs.mode = self.before_ai;
                self.leave_ai();
                self.summary = format!("AI Workload stopped: {e}");
                self.save_prefs();
            }
        }
        self.apply();
        self.refresh_ui();
    }

    /// The bottom button and Ctrl+Alt+F12: in AI Workload, leave it (back to the mode before,
    /// relaunching what it closed); otherwise relaunch what is closed and wanted back.
    fn relaunch(&mut self) {
        if self.busy {
            return; // AI Workload is still closing: what starts now would escape it
        }
        if self.prefs.mode == prefs::Mode::Ai {
            self.set_mode(self.before_ai);
            return;
        }
        let (started, stayed, failed) = aimode::relaunch(&self.cfg, &self.prefs);
        let names: Vec<String> = started.iter().map(|n| ui::friendly(n)).collect();
        self.summary = match names.len() {
            0 if failed.is_empty() => "Nothing to relaunch.".into(),
            0 => String::new(),
            _ => format!("Relaunched {}.", join_names(&names)),
        };
        if !failed.is_empty() {
            self.summary.push_str(&format!(" {} didn't start; see the log.", failed.len()));
            for f in &failed {
                self.log.line(&format!("relaunch failed: {f}"));
            }
        }
        self.log.line(&format!("relaunched: {}; stayed closed: {}", started.join(", "), stayed.join(", ")));
        self.left_open.clear();
        self.apply();
        self.refresh_ui();
    }

    fn register_hotkeys(&self, on: bool) {
        unsafe {
            UnregisterHotKey(self.hwnd, HOTKEY_MODE);
            UnregisterHotKey(self.hwnd, HOTKEY_RELAUNCH);
        }
        // Ctrl+Alt (+ no auto-repeat): F9 switches the mode, F12 relaunches
        if on && unsafe { RegisterHotKey(self.hwnd, HOTKEY_MODE, 0x4003, 0x78) == 0 || RegisterHotKey(self.hwnd, HOTKEY_RELAUNCH, 0x4003, 0x7B) == 0 } {
            // another program owns the combination; the flyout still works
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(data_dir().join("agent.log"))
                .and_then(|mut f| writeln!(f, "hotkeys: Ctrl+Alt+F9/F12 already taken by another program"));
        }
    }

    fn toggle_setting(&mut self, k: usize) {
        match k {
            0 => {
                self.prefs.signin = !self.prefs.signin;
                let cmd = if self.prefs.signin {
                    std::env::current_exe().map(|p| format!("\"{}\"", p.display())).unwrap_or_default()
                } else {
                    String::new()
                };
                if let Err(e) = offload::run_at_signin(RUN_NAME, &cmd) {
                    self.log.line(&format!("start at sign-in: {e}"));
                }
            }
            1 => self.prefs.igpu = !self.prefs.igpu,
            2 => self.prefs.bloat = !self.prefs.bloat,
            3 => self.prefs.ai_closes_games = !self.prefs.ai_closes_games,
            4 => {
                self.prefs.hotkeys = !self.prefs.hotkeys;
                self.register_hotkeys(self.prefs.hotkeys);
            }
            _ => return,
        }
        self.save_prefs();
        self.apply();
        self.refresh_ui();
    }

    fn cycle_app(&mut self, idx: usize) {
        let Some(name) = self.apps_shown.get(idx).cloned() else { return };
        let next = self.prefs.choice(&self.cfg, &name).next();
        self.prefs.set_by_user(&name, next);
        self.save_prefs();
        self.refresh_ui();
    }

    /// Claude Opus reviews the apps through our MCP server, on a worker thread; the result
    /// comes back as `ui::WM_REVIEWDONE`.
    fn start_review(&mut self) {
        if self.reviewing {
            return;
        }
        let Ok(exe) = std::env::current_exe() else { return };
        self.reviewing = true;
        self.summary = "Claude is reviewing your apps\u{2026}".into();
        self.log.line("Claude review: started (Claude Code, Opus, via the opti MCP server)");
        let hwnd = self.hwnd;
        std::thread::spawn(move || {
            let r = crate::mcp::review(&exe);
            let b = Box::into_raw(Box::new(r));
            if unsafe { PostMessageW(hwnd, ui::WM_REVIEWDONE, 0, b as isize) } == 0 {
                // SAFETY: not posted, so the box is still ours.
                drop(unsafe { Box::from_raw(b) });
            }
        });
        self.refresh_ui();
    }

    fn finish_review(&mut self, r: Result<(String, Vec<crate::mcp::Decision>), String>) {
        self.reviewing = false;
        match r {
            Ok((said, decisions)) => {
                let changed = self.prefs.apply_review(&self.cfg, &decisions);
                self.save_prefs();
                for (exe, c, why) in &decisions {
                    self.log.line(&format!("Claude: {exe} -> {} ({why})", c.label()));
                }
                self.log.line(&format!("Claude review: {} decisions, {changed} changed. Claude: {said}", decisions.len()));
                self.summary = match changed {
                    0 => "Claude reviewed your apps; nothing needed changing.".into(),
                    1 => "Claude reviewed your apps and changed 1.".into(),
                    n => format!("Claude reviewed your apps and changed {n}."),
                };
            }
            Err(e) => {
                self.log.line(&format!("Claude review failed: {e}"));
                self.summary = e;
            }
        }
        self.refresh_ui();
    }

    /// Everything the flyout shows, built from current state.
    fn view(&mut self) -> ui::View {
        let t = &self.snap.t;
        let closed = aimode::recall();
        let relaunchable = closed.iter().filter(|c| aimode::relaunchable(&self.cfg, &self.prefs, t, c)).count();
        let mut rows: Vec<ui::Row> = Vec::new();
        for c in &closed {
            if !aimode::running(t, &c.name, &c.exe) {
                rows.push(ui::Row { name: ui::friendly(&c.name), state: "Closed".into(), killed: true, mb: c.mb });
            }
        }
        for n in &self.left_open {
            rows.push(ui::Row { name: ui::friendly(n), state: "Left running".into(), killed: false, mb: 0 });
        }
        // slowed apps, grouped by exe, biggest first
        let mut pids: Vec<u32> = self.throttled.iter().map(|th| th.pid).collect();
        pids.sort_unstable();
        let mut slowed: Vec<(String, u64)> = Vec::new();
        for i in 0..t.procs.len() {
            if pids.binary_search(&t.procs[i].pid).is_ok() {
                let name = String::from_utf16_lossy(t.name(i));
                match slowed.iter_mut().find(|s| s.0.eq_ignore_ascii_case(&name)) {
                    Some(s) => s.1 += t.procs[i].private,
                    None => slowed.push((name, t.procs[i].private)),
                }
            }
        }
        slowed.sort_by(|a, b| b.1.cmp(&a.1));
        let slowed_apps = slowed.len();
        for (name, bytes) in slowed {
            rows.push(ui::Row { name: ui::friendly(&name), state: "Slowed".into(), killed: false, mb: bytes >> 20 });
        }
        rows.truncate(64); // the full page shows as many as fit

        let mut apps: Vec<String> = Vec::new();
        if ui::wants_apps() {
            let mut add = |n: &str| {
                let n = n.to_ascii_lowercase();
                let w: Vec<u16> = n.encode_utf16().collect();
                if !apps.contains(&n) && !Config::listed(&self.cfg.ai, &w) {
                    apps.push(n);
                }
            };
            for n in aimode::user_apps(&self.cfg, t, &self.c, self.session) {
                add(&n);
            }
            for list in [&self.cfg.relaunch, &self.cfg.no_relaunch, &self.cfg.essential] {
                for n in list.iter() {
                    add(n);
                }
            }
            for (n, _) in &self.prefs.apps {
                add(n);
            }
            for c in &closed {
                add(&c.name);
            }
            apps.sort_by_key(|n| ui::friendly(n).to_ascii_lowercase());
            self.apps_shown = apps.clone();
            self.claude_exe = crate::mcp::find_claude();
        }
        let summary = if !self.summary.is_empty() {
            self.summary.clone()
        } else {
            match self.prefs.mode {
                prefs::Mode::Passive if self.prefs.bloat => "Unused bloat gets closed; nothing is slowed.".into(),
                prefs::Mode::Passive => "Only the iGPU move runs; nothing is slowed.".into(),
                prefs::Mode::Normal => format!("{slowed_apps} background apps slowed; the one in front runs free."),
                prefs::Mode::Aggressive => format!("{slowed_apps} apps slowed and trimmed; the front app runs free."),
                prefs::Mode::Ai => "Everything but Windows and your AI is closed.".into(),
            }
        };
        ui::View {
            mode: self.prefs.mode,
            busy: self.busy,
            caption: if slowed_apps > 0 { format!("{} \u{00B7} {} slowed", self.caption, slowed_apps) } else { self.caption.clone() },
            summary,
            rows,
            apps: apps.iter().map(|n| (n.clone(), self.prefs.choice(&self.cfg, n), self.prefs.by_claude(n).is_some())).collect(),
            review: if self.reviewing {
                2
            } else if self.claude_exe.is_some() {
                1
            } else {
                0
            },
            settings: [self.prefs.signin, self.prefs.igpu, self.prefs.bloat, self.prefs.ai_closes_games, self.prefs.hotkeys],
            relaunchable,
        }
    }

    fn tip(&self) -> String {
        let n = {
            let mut names: Vec<&str> = self.throttled.iter().map(|t| t.name.as_str()).collect();
            names.sort_unstable();
            names.dedup();
            names.len()
        };
        let busy = if self.busy { " \u{00B7} closing apps\u{2026}" } else { "" };
        format!("Opti-Loader \u{00B7} {} \u{00B7} {n} apps slowed{busy}", self.prefs.mode.label())
    }

    /// Tray icon and tooltip always; the flyout only while it is open.
    fn refresh_ui(&mut self) {
        ui::tray_set(self.hwnd, self.prefs.mode, &self.tip());
        if ui::visible() {
            let v = self.view();
            ui::set_view(v);
        }
    }

    fn on_cmd(&mut self, id: usize, arg: isize) {
        match id {
            ui::CMD_MODE_PASSIVE => self.set_mode(prefs::Mode::Passive),
            ui::CMD_MODE_NORMAL => self.set_mode(prefs::Mode::Normal),
            ui::CMD_MODE_AGGRESSIVE => self.set_mode(prefs::Mode::Aggressive),
            ui::CMD_MODE_AI => self.set_mode(prefs::Mode::Ai),
            ui::CMD_RELAUNCH => self.relaunch(),
            ui::CMD_REVIEW => self.start_review(),
            _ if (ui::CMD_SETTING..ui::CMD_SETTING + ui::SETTING_LABELS.len()).contains(&id) => {
                self.toggle_setting(id - ui::CMD_SETTING)
            }
            _ if id >= ui::CMD_APP => self.cycle_app(arg.max(0) as usize),
            _ => {
                // the flyout opened or changed page: show fresh state
                let _ = self.refresh();
                self.refresh_ui();
            }
        }
    }

    /// Everything back to normal (on exit, sign-out, or --stop). Entries that fail stay in
    /// the journal for the next start.
    fn release_all(&mut self) {
        let n = self.throttled.len();
        let all: Vec<Thr> = self.throttled.drain(..).collect();
        for th in all {
            match act::unthrottle_pid(th.pid, th.create, th.prio, th.memp) {
                Ok(()) | Err(OpenErr::Gone) => {}
                Err(_) => self.throttled.push(th),
            }
        }
        let kept = self.throttled.len();
        self.write_journal();
        self.log.line(&format!("released {} processes from efficiency mode ({kept} kept for retry)", n - kept));
    }
}

/// Undoes a journal left by an agent that crashed or was killed. Entries that fail stay.
fn restore_stale(journal: &PathBuf, log: &mut Log) {
    let Ok(text) = std::fs::read_to_string(journal) else { return };
    let (mut n, mut keep) = (0, String::new());
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 5 || f[0] != "T" {
            continue;
        }
        if let (Ok(pid), Ok(create), Ok(prio), Ok(memp)) = (f[1].parse(), f[2].parse(), f[3].parse::<u32>(), f[4].parse::<u32>()) {
            // older runs saved an inherited slowed state as "original"
            let (prio, memp) = if inherited((prio, memp)) { (NORMAL, 5) } else { (prio, memp) };
            match act::unthrottle_pid(pid, create, prio, memp) {
                Ok(()) => n += 1,
                Err(OpenErr::Gone) => {}
                Err(_) => {
                    keep.push_str(line);
                    keep.push('\n');
                }
            }
        }
    }
    if keep.is_empty() {
        let _ = std::fs::remove_file(journal);
    } else {
        let _ = std::fs::write(journal, keep);
    }
    log.line(&format!("released {n} processes left in efficiency mode by an earlier run"));
}

/// The owner of a UWP app's content: the first child window owned by another process.
fn uwp_child_pid(frame: isize, frame_pid: u32) -> Option<u32> {
    unsafe extern "system" fn each(w: isize, l: isize) -> i32 {
        // SAFETY: `l` points at the (frame pid, found pid) pair below, alive during the call.
        let st = unsafe { &mut *(l as *mut (u32, u32)) };
        let pid = act::window_pid(w);
        if pid != 0 && pid != st.0 {
            st.1 = pid;
            return 0;
        }
        1
    }
    let mut st = (frame_pid, 0u32);
    unsafe { EnumChildWindows(frame, each, &mut st as *mut (u32, u32) as isize) };
    (st.1 != 0).then_some(st.1)
}

unsafe extern "system" fn on_foreground(_hook: isize, _event: u32, hwnd: isize, _obj: i32, _child: i32, _thread: u32, _time: u32) {
    let pid = act::window_pid(hwnd);
    with_agent(|a| {
        // Alt-Tab and the taskbar briefly hand focus to the shell: not a real app switch
        let t = &a.snap.t;
        let shell = (0..t.procs.len()).any(|i| t.procs[i].pid == pid && eq_name(t.name(i), "explorer.exe"));
        if pid == 0 || shell {
            return;
        }
        a.pending_fg = pid;
        // one-shot: restarts the debounce on every change, fires once things settle
        unsafe { SetTimer(a.hwnd, TIMER_FG, FG_DEBOUNCE_MS, null()) };
    });
}

/// A command from the flyout, the tray menu or a hotkey. Menus and page switches run
/// outside the agent's borrow (a menu pumps messages while it is open).
fn command(h: isize, id: usize, arg: isize) {
    match id {
        ui::CMD_OPEN => ui::toggle(Some(1)),
        ui::CMD_PAGE_APPS | ui::CMD_PAGE_SETTINGS => ui::toggle(Some(id)),
        ui::CMD_EXIT => unsafe {
            DestroyWindow(h);
        },
        _ => with_agent(|a| a.on_cmd(id, arg)),
    }
}

unsafe extern "system" fn wnd_proc(h: isize, msg: u32, w: usize, l: isize) -> isize {
    let taskbar = TASKBAR_CREATED.with(|c| c.get());
    match msg {
        ui::WM_TRAY => {
            match ui::tray_event(l) {
                Some(true) => ui::toggle(None),
                Some(false) => {
                    let state = AGENT.with(|a| {
                        a.try_borrow().ok().and_then(|g| {
                            g.as_ref().map(|a| {
                                let relaunchable =
                                    aimode::recall().iter().filter(|c| aimode::relaunchable(&a.cfg, &a.prefs, &a.snap.t, c)).count();
                                (a.prefs.mode, if a.busy { 0 } else { relaunchable })
                            })
                        })
                    });
                    if let Some((mode, relaunchable)) = state {
                        let cmd = ui::tray_menu(h, mode, relaunchable);
                        if cmd != 0 {
                            command(h, cmd, 0);
                        }
                    }
                }
                None => {}
            }
            0
        }
        ui::WM_UICMD => {
            command(h, w, l);
            0
        }
        ui::WM_OPEN => {
            ui::toggle(Some(1));
            0
        }
        ui::WM_REVIEWDONE => {
            // SAFETY: the review thread boxed this result and posted it to us exactly once;
            // ownership moves into the closure only when the agent can take it.
            let p = l as *mut Result<(String, Vec<crate::mcp::Decision>), String>;
            if !with_agent_ok(|a| a.finish_review(*unsafe { Box::from_raw(p) })) {
                unsafe { PostMessageW(h, msg, w, l) }; // busy right now: try again shortly
            }
            0
        }
        ui::WM_AIDONE => {
            // SAFETY: as above, for the AI Workload worker's result.
            let p = l as *mut Result<aimode::Outcome, String>;
            if !with_agent_ok(|a| a.finish_ai(*unsafe { Box::from_raw(p) })) {
                unsafe { PostMessageW(h, msg, w, l) };
            }
            0
        }
        ui::WM_BLOATDONE => {
            // SAFETY: as above, for the idle-bloat worker's result.
            let p = l as *mut Result<aimode::Outcome, String>;
            if !with_agent_ok(|a| a.finish_bloat(*unsafe { Box::from_raw(p) })) {
                unsafe { PostMessageW(h, msg, w, l) };
            }
            0
        }
        WM_HOTKEY => {
            match w as i32 {
                HOTKEY_MODE => with_agent(|a| {
                    if a.hotkey_pending {
                        // second press within the window: AI Workload on, or off again
                        unsafe { KillTimer(h, TIMER_HOTKEY) };
                        a.hotkey_pending = false;
                        let next = if a.prefs.mode == prefs::Mode::Ai { a.before_ai } else { prefs::Mode::Ai };
                        a.set_mode(next);
                    } else {
                        a.hotkey_pending = true;
                        unsafe { SetTimer(h, TIMER_HOTKEY, DOUBLE_PRESS_MS, null()) };
                    }
                }),
                HOTKEY_RELAUNCH => with_agent(Agent::relaunch),
                _ => {}
            }
            0
        }
        WM_TIMER if w == TIMER_HOTKEY => {
            unsafe { KillTimer(h, TIMER_HOTKEY) };
            // a single press: Passive -> Normal -> Aggressive -> Passive (AI Workload ends)
            with_agent(|a| {
                a.hotkey_pending = false;
                let next = match a.prefs.mode {
                    prefs::Mode::Passive => prefs::Mode::Normal,
                    prefs::Mode::Normal => prefs::Mode::Aggressive,
                    prefs::Mode::Aggressive => prefs::Mode::Passive,
                    prefs::Mode::Ai => a.before_ai,
                };
                a.set_mode(next);
            });
            0
        }
        _ if taskbar != 0 && msg == taskbar => {
            // Explorer restarted: the tray icon is gone, add it again
            if !with_agent_ok(|a| ui::tray_add(a.hwnd, a.prefs.mode, &a.tip())) {
                unsafe { PostMessageW(h, msg, w, l) };
            }
            0
        }
        WM_TIMER if w == TIMER_SWEEP => {
            with_agent(Agent::tick);
            0
        }
        WM_TIMER if w == TIMER_FG => {
            unsafe { KillTimer(h, TIMER_FG) };
            with_agent(|a| {
                if a.pending_fg != 0 && a.pending_fg != a.fg {
                    a.fg = a.pending_fg;
                    a.apply();
                    a.note_fg();
                }
            });
            0
        }
        WM_TIMER if w == TIMER_STOP => {
            unsafe { DestroyWindow(h) };
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if w != 0 {
                with_agent(Agent::release_all);
            }
            0
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(h) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(h, msg, w, l) },
    }
}

fn agent_window() -> isize {
    let class = wide(CLASS);
    unsafe { FindWindowW(class.as_ptr(), null()) }
}

#[derive(PartialEq)]
enum Stop {
    NotRunning,
    Stopped,
    StillRunning,
}

/// Asks a running agent to release everything and exit, and waits for its process to end.
fn stop_running() -> Stop {
    let h = agent_window();
    if h == 0 {
        return Stop::NotRunning;
    }
    let pid = act::window_pid(h);
    let proc_ = if pid != 0 { unsafe { OpenProcess(0x0010_0000, 0, pid) } } else { 0 }; // SYNCHRONIZE
    unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
    let exited = if proc_ != 0 {
        let r = unsafe { WaitForSingleObject(proc_, 15_000) } == 0;
        unsafe { CloseHandle(proc_) };
        r
    } else {
        (0..150).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            agent_window() == 0
        })
    };
    if exited { Stop::Stopped } else { Stop::StillRunning }
}

/// The agent's message loop. `for_secs`: exit (releasing everything) after that long.
fn run_agent(for_secs: Option<u32>) -> Result<String, String> {
    let name = wide("Local\\OptiLoaderAgent");
    let mutex = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    if mutex == 0 || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok("already running".into());
    }
    // crisp at any DPI; per-monitor v2
    unsafe { SetProcessDpiAwarenessContext(-4) };
    let mut log = Log::open();
    let journal = data_dir().join("agent-journal.txt");
    restore_stale(&journal, &mut log);
    let mut prefs = Prefs::load();
    if prefs.mode == prefs::Mode::Ai {
        prefs.mode = prefs::Mode::Normal; // never close everything at sign-in
    }
    aimode::forget_all(); // a new session: what an earlier one closed isn't "closed" now
    let mut args = Vec::new();
    let (cfg, from) = crate::load_config(&mut args)?;
    let me = unsafe { sys::GetCurrentProcessId() };
    let mut snap = Snapshot::new();
    snap.refresh()?;
    let session = snap.t.procs.iter().find(|p| p.pid == me).map_or(1, |p| p.session);
    log.line(&format!("started (pid {me}, session {session}, config {from})"));
    if let Some(pkg) = offload::packaged_ancestor(&snap) {
        log.line(&format!("warning: running inside {pkg}; iGPU preferences it sets are only seen by that app"));
    }

    let class = wide(CLASS);
    let inst = unsafe { GetModuleHandleW(null()) };
    let wc = WndClass {
        style: 0,
        proc_: wnd_proc,
        cls_extra: 0,
        wnd_extra: 0,
        inst,
        icon: 0,
        cursor: 0,
        bg: 0,
        menu: null(),
        name: class.as_ptr(),
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err(format!("RegisterClassW failed: {}", unsafe { GetLastError() }));
    }
    let title = wide(APP);
    let hwnd = unsafe { CreateWindowExW(0, class.as_ptr(), title.as_ptr(), 0, 0, 0, 0, 0, 0, 0, inst, null()) };
    if hwnd == 0 {
        return Err(format!("CreateWindowExW failed: {}", unsafe { GetLastError() }));
    }

    ui::init(hwnd);
    let tb = wide("TaskbarCreated");
    TASKBAR_CREATED.with(|c| c.set(unsafe { RegisterWindowMessageW(tb.as_ptr()) }));
    ui::tray_add(hwnd, prefs.mode, "Opti-Loader");
    let fg = act::window_pid(unsafe { act::GetForegroundWindow() });
    AGENT.with(|a| {
        *a.borrow_mut() = Some(Agent {
            cfg,
            snap,
            c: Classifier::default(),
            path: Vec::new(),
            me,
            session,
            throttled: Vec::new(),
            skip: Vec::new(),
            fg,
            start: Instant::now(),
            passes: 1,
            last_discovery: Instant::now(),
            discovered: Vec::new(),
            log,
            journal,
            hwnd,
            pending_fg: 0,
            game_running: false,
            in_call: Vec::new(),
            sounding: Vec::new(),
            heard: Vec::new(),
            bluetooth: Vec::new(),
            last_spared: Vec::new(),
            game_launchers: Vec::new(),
            normalized: Vec::new(),
            prefs,
            busy: false,
            summary: String::new(),
            caption: String::new(),
            left_open: Vec::new(),
            apps_shown: Vec::new(),
            claude_exe: crate::mcp::find_claude(),
            reviewing: false,
            hotkey_pending: false,
            before_ai: prefs::Mode::Normal,
            fg_seen: Vec::new(),
            bloat_busy: false,
            ticks: 0,
            ai_started: None,
            cpu_prev: Vec::new(),
            cpu_at: Instant::now(),
            busy_names: Vec::new(),
            kills: Vec::new(),
            given_up: Vec::new(),
        })
    });
    // first thing: background GPU work to the iGPU, then efficiency mode
    with_agent(|a| {
        a.register_hotkeys(a.prefs.hotkeys);
        if a.prefs.igpu {
            a.igpu_pass();
        }
        a.note_sound();
        a.apply();
        a.note_fg();
    });

    let hook = unsafe { SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0, on_foreground, 0, 0, WINEVENT_SKIPOWNPROCESS) };
    unsafe { SetTimer(hwnd, TIMER_SWEEP, SWEEP_MS, null()) };
    if let Some(s) = for_secs {
        unsafe { SetTimer(hwnd, TIMER_STOP, s.saturating_mul(1000), null()) };
    }
    let mut msg: Msg = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
        if ui::dialog_message((&mut msg as *mut Msg).cast()) {
            continue; // Tab, Enter/Space and Esc inside the flyout
        }
        unsafe { DispatchMessageW(&msg) };
    }
    if hook != 0 {
        unsafe { UnhookWinEvent(hook) };
    }
    ui::tray_remove(hwnd);
    with_agent(|a| {
        a.register_hotkeys(false);
        a.release_all();
        a.log.line("stopped");
    });
    Ok("stopped".into())
}

/// Runs `args` again outside the packaged app we were started from (e.g. Claude Desktop),
/// where registry and AppData writes would land in that app's private copy.
fn run_outside(args: &str) -> Option<Result<String, String>> {
    if std::env::args().any(|a| a == "--outside") {
        return None; // already the relaunched copy: never relaunch again
    }
    let mut snap = Snapshot::new();
    snap.refresh().ok()?;
    let pkg = offload::packaged_ancestor(&snap)?;
    let exe = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    let r = act::launch_wait(&exe, &format!("\"{exe}\" {args} --quiet --outside"), &snap, 120_000);
    Some(match r {
        Ok(0) => Ok(format!("done outside {pkg}")),
        Ok(code) => Err(format!("failed outside {pkg} (exit code {code}); see {}", data_dir().join("agent.log").display())),
        Err(e) => Err(e),
    })
}

/// The app was called Opti-Offloader before: stops that agent (it releases everything as it
/// exits), removes its start-at-sign-in entry and its install folder. Best effort.
fn retire_old_name(log: &mut Log) -> Result<(), String> {
    let class = wide("OptiOffloaderAgent");
    let find = || unsafe { FindWindowW(class.as_ptr(), null()) };
    let h = find();
    if h != 0 {
        unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
        // its window goes as it exits (after releasing everything it slowed)
        let gone = (0..150).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            find() == 0
        });
        if !gone {
            return Err("the old Opti-Offloader agent didn't exit within 15 s; nothing was changed".into());
        }
        std::thread::sleep(Duration::from_millis(500)); // let its process finish exiting
        log.line("stopped the old Opti-Offloader agent");
    }
    let _ = offload::run_at_signin("OptiOffloader", ""); // gone already is fine
    if let Some(base) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        let old = base.join("Programs").join("Opti-Offloader");
        if old.exists() && std::fs::remove_dir_all(&old).is_ok() {
            log.line(&format!("removed {}", old.display()));
        }
    }
    Ok(())
}

fn install() -> Result<String, String> {
    if let Some(r) = run_outside("--install") {
        return r;
    }
    let mut log = Log::open();
    let src = std::env::current_exe().map_err(|e| e.to_string())?;
    let src_dir = src.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let dest = install_dir();
    std::fs::create_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    retire_old_name(&mut log)?;
    if stop_running() == Stop::StillRunning {
        return Err("the running agent didn't exit within 15 s; nothing was changed".into());
    }
    let agent = dest.join("opti-loader.exe");
    let same = |a: &std::path::Path, b: &std::path::Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    };
    let copy = |from: &std::path::Path, to: &std::path::Path| -> Result<(), String> {
        if !same(from, to) {
            std::fs::copy(from, to).map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        }
        Ok(())
    };
    copy(&src, &agent)?;
    let cli = src_dir.join("kill-optimizer.exe");
    if cli.exists() {
        copy(&cli, &dest.join("kill-optimizer.exe"))?;
    }
    // config: the one beside the installer, else the current folder's, else built-in;
    // an existing different config is kept as config.txt.bak
    let cfg_src = [src_dir.join("config.txt"), PathBuf::from("config.txt")].into_iter().find(|p| p.exists());
    let new_cfg = match &cfg_src {
        Some(p) => std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?,
        None => crate::DEFAULT_CONFIG.to_string(),
    };
    crate::rules::parse(&new_cfg)?;
    let cfg_dst = dest.join("config.txt");
    if let Ok(old) = std::fs::read_to_string(&cfg_dst) {
        if old != new_cfg {
            let _ = std::fs::write(dest.join("config.txt.bak"), old);
        }
    }
    std::fs::write(&cfg_dst, &new_cfg).map_err(|e| format!("{}: {e}", cfg_dst.display()))?;
    let agent_s = agent.to_string_lossy().into_owned();
    offload::run_at_signin(RUN_NAME, &format!("\"{agent_s}\""))?;
    let mut snap = Snapshot::new();
    snap.refresh()?;
    let pid = act::launch(&agent_s, &format!("\"{agent_s}\""), &snap, None)?;
    log.line(&format!("installed to {} (starts at sign-in); agent started, pid {pid}", dest.display()));
    Ok(format!("Installed to {}.\nIt starts at every sign-in and is running now (pid {pid}).", dest.display()))
}

fn uninstall() -> Result<String, String> {
    if let Some(r) = run_outside("--uninstall") {
        return r;
    }
    let mut log = Log::open();
    let st = stop_running();
    if st == Stop::NotRunning {
        restore_stale(&data_dir().join("agent-journal.txt"), &mut log);
    }
    offload::run_at_signin(RUN_NAME, "")?;
    log.line("uninstalled: removed from sign-in");
    Ok(format!(
        "Removed from sign-in{}. iGPU preferences stay (undo with: kill-optimizer offload --undo). Files: {}",
        match st {
            Stop::Stopped => " and stopped (everything released)",
            Stop::StillRunning => "; the agent didn't exit within 15 s, stop it in Task Manager",
            Stop::NotRunning => "",
        },
        install_dir().display()
    ))
}

const USAGE: &str = "opti-loader            run the agent (normally started at sign-in)
opti-loader --install  copy to %LOCALAPPDATA%\\Programs\\Opti-Loader, start at sign-in, start now
opti-loader --uninstall  stop it and remove it from sign-in
opti-loader --stop     stop the running agent (releases everything)
opti-loader --for <s>  run for <s> seconds, then release everything and exit (testing)
opti-loader --open     open the running agent's flyout
opti-loader --ai-dry-run  list what AI Workload would close (ai-dry-run.txt)
opti-loader --ai-test <exe>  AI Workload limited to one app, e.g. notepad.exe (testing)
opti-loader --relaunch   relaunch what AI Workload closed
opti-loader --mcp        MCP server over stdio (Claude's app review uses it)
opti-loader --review-dry-run  run Claude's app review without applying it (review-dry-run.txt)
add --quiet to skip the message box";

/// AI Workload outside the agent, for testing: `dry` lists, `only` limits it to one app.
fn ai_cli(dry: bool, only: Option<&str>) -> Result<String, String> {
    let mut args = Vec::new();
    let (cfg, _) = crate::load_config(&mut args)?;
    let prefs = Prefs::load();
    let me = unsafe { sys::GetCurrentProcessId() };
    let o = aimode::close_all(&cfg, &prefs, me, dry, only)?;
    let verb = if dry { "would" } else { "did" };
    let mut s = format!("AI Workload {verb} close {} apps\n", o.closed.len());
    for c in &o.closed {
        let back = if prefs.relaunches(&cfg, &c.name, c.had_window) { "relaunch" } else { "stays closed" };
        s.push_str(&format!("  close  {:<32} {:>6} MB  window:{}  -> {back}\n", c.name, c.mb, c.had_window as u8));
    }
    for n in &o.left_open {
        s.push_str(&format!("  left running: {n}\n"));
    }
    for n in &o.failed {
        s.push_str(&format!("  could not close: {n}\n"));
    }
    if !dry {
        s.push_str(&format!("freed RAM {} MB, VRAM {} MB\n", o.freed_ram >> 20, o.freed_vram >> 20));
    }
    let file = data_dir().join(if dry { "ai-dry-run.txt" } else { "ai-test.txt" });
    let _ = std::fs::create_dir_all(data_dir());
    std::fs::write(&file, &s).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(s)
}

/// Entry point of opti-loader.exe. Returns the process exit code.
pub fn main(mut args: Vec<String>) -> i32 {
    if args.first().map(String::as_str) == Some("--mcp") {
        return crate::mcp::serve(); // Claude Code talks to us over stdin/stdout
    }
    let quiet = match args.iter().position(|a| a == "--quiet") {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    };
    let (r, show) = match args.first().map(String::as_str) {
        None => (run_agent(None), false),
        Some("--for") => (args.get(1).and_then(|s| s.parse().ok()).map(|s| run_agent(Some(s))).unwrap_or_else(|| Err(USAGE.into())), false),
        Some("--open") => (
            if agent_window() != 0 {
                // we were started by you, so we may hand the agent the right to come to front
                unsafe {
                    AllowSetForegroundWindow(act::window_pid(agent_window()));
                    PostMessageW(agent_window(), ui::WM_OPEN, 0, 0);
                }
                Ok("opened".into())
            } else {
                Err("Opti-Loader isn't running.".into())
            },
            false,
        ),
        Some("--ai-dry-run") => (ai_cli(true, None), true),
        Some("--ai-test") => (
            match args.get(1) {
                Some(exe) => ai_cli(false, Some(exe.as_str())),
                None => Err(USAGE.into()),
            },
            true,
        ),
        Some("--relaunch") => {
            let mut a = Vec::new();
            let r = crate::load_config(&mut a).map(|(cfg, _)| {
                let (s, k, f) = aimode::relaunch(&cfg, &Prefs::load());
                format!("relaunched: {}\nstayed closed: {}\nfailed: {}", s.join(", "), k.join(", "), f.join(", "))
            });
            (r, true)
        }
        Some("--audio") => {
            // audio levels per app, 20 readings over 4 s (audio.txt), to set the audible threshold
            let mut snap = Snapshot::new();
            let _ = snap.refresh();
            let mut s = String::from("reading  pid  app  peak\n");
            for k in 0..20 {
                for (pid, peak) in crate::audio::session_peaks() {
                    let name = (0..snap.t.procs.len()).find(|&i| snap.t.procs[i].pid == pid).map(|i| String::from_utf16_lossy(snap.t.name(i))).unwrap_or_default();
                    s.push_str(&format!("{k:>2}  {pid}  {name}  {peak:.5}\n"));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            for pid in crate::audio::bluetooth_pids() {
                let name = (0..snap.t.procs.len()).find(|&i| snap.t.procs[i].pid == pid).map(|i| String::from_utf16_lossy(snap.t.name(i))).unwrap_or_default();
                s.push_str(&format!("bluetooth  {pid}  {name}\n"));
            }
            let file = data_dir().join("audio.txt");
            let _ = std::fs::create_dir_all(data_dir());
            (std::fs::write(&file, &s).map(|_| s).map_err(|e| e.to_string()), true)
        }
        Some("--review-dry-run") => {
            // Claude's review without applying it, for testing (written to review-dry-run.txt)
            let r = std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| crate::mcp::review(&exe)).and_then(|(said, d)| {
                let mut s = format!("Claude: {said}\n{} decisions\n", d.len());
                for (exe, c, why) in &d {
                    s.push_str(&format!("  {exe:<32} {:<12} {why}\n", c.label()));
                }
                let file = data_dir().join("review-dry-run.txt");
                let _ = std::fs::create_dir_all(data_dir());
                std::fs::write(&file, &s).map_err(|e| format!("{}: {e}", file.display()))?;
                Ok(s)
            });
            (r, true)
        }
        Some("--install") => (install(), true),
        Some("--uninstall") => (uninstall(), true),
        Some("--stop") => (
            match stop_running() {
                Stop::Stopped => Ok("Stopped; everything released.".into()),
                Stop::StillRunning => Err("The agent didn't exit within 15 s.".into()),
                Stop::NotRunning => {
                    // a crashed agent may have left processes slowed: put them back
                    restore_stale(&data_dir().join("agent-journal.txt"), &mut Log::open());
                    Ok("Not running (anything a crashed run left slowed was released).".into())
                }
            },
            true,
        ),
        Some(_) => (Err(USAGE.into()), true),
    };
    let (text, icon, code) = match &r {
        Ok(t) => (t.clone(), MB_ICONINFORMATION, 0),
        Err(e) => (e.clone(), MB_ICONERROR, 1),
    };
    if code != 0 {
        Log::open().line(&format!("error: {text}"));
    }
    if show && !quiet {
        let (t, c) = (wide(&text), wide(APP));
        unsafe { MessageBoxW(0, t.as_ptr(), c.as_ptr(), icon) };
    }
    code
}
