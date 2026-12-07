//! AI Mode: close every app in your session except Windows itself, [protect] (anti-cheat,
//! audio, input hooks, capture) and everything they started, the AI apps (Bionic / LM
//! Studio / llama-server) and everything they started, your essentials, and this tool.
//!
//! Closing is graceful first: Windows' Restart Manager asks each app to quit the way an
//! installer or a sign-out does (WM_QUERYENDSESSION/ENDSESSION to all its windows, hidden
//! tray windows included), so apps save their state. An app that is still showing a window
//! afterwards is probably asking to save: it is left open and reported. Only the rest are
//! terminated. "Relaunch apps" brings back what you want back.

use crate::act::{self, OpenErr};
use crate::prefs::{Choice, Prefs};
use crate::rules::{Classifier, Config, Mode, Session, contains, eq_name};
use crate::sys::{Handle, Snapshot, Table, dos_path, image_path, wide};
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Duration;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemTimeAsFileTime(ft: *mut i64);
    fn QueryDosDeviceW(name: *const u16, target: *mut u16, max: u32) -> u32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn GetApplicationUserModelId(h: Handle, len: *mut u32, id: *mut u16) -> i32;
}

#[link(name = "rstrtmgr")]
unsafe extern "system" {
    fn RmStartSession(session: *mut u32, flags: u32, key: *mut u16) -> u32;
    fn RmRegisterResources(
        session: u32, nfiles: u32, files: *const *const u16, napps: u32, apps: *const RmUniqueProcess, nsvc: u32,
        svcs: *const *const u16,
    ) -> u32;
    fn RmShutdown(session: u32, flags: u32, status: *const c_void) -> u32;
    fn RmEndSession(session: u32) -> u32;
}

/// RM_UNIQUE_PROCESS: pid + start time, so a reused pid is never asked to quit.
#[repr(C)]
struct RmUniqueProcess {
    pid: u32,
    start_low: u32,
    start_high: u32,
}
const _: () = assert!(size_of::<RmUniqueProcess>() == 12);

const PROCESS_TERMINATE: u32 = 0x0001;
const SYNCHRONIZE: u32 = 0x0010_0000;

/// One app AI Mode closed (its top process), with what "Relaunch apps" needs.
#[derive(Clone)]
pub struct Closed {
    pub name: String,
    pub exe: String,
    /// Packaged (Store/MSIX) apps relaunch through their AppUserModelID.
    pub aumid: String,
    pub cmd: String,
    pub had_window: bool,
    pub mb: u64,
}

#[derive(Default)]
pub struct Outcome {
    pub closed: Vec<Closed>,
    /// Apps left running: still showing a window after being asked to quit (probably asking
    /// to save), in a call, or owning the clipboard.
    pub left_open: Vec<String>,
    /// Apps AI Workload paused (suspended), by app name.
    pub paused: Vec<String>,
    pub failed: Vec<String>,
    /// Available RAM gained and discrete-GPU dedicated memory released, in bytes.
    pub freed_ram: i64,
    pub freed_vram: i64,
}

/// NT path of the Windows folder, lowercase UTF-16 with a trailing backslash
/// ("\device\harddiskvolume3\windows\"), to match `image_path` without opening processes.
fn windows_nt_prefix() -> Vec<u16> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let (drive, rest) = root.split_at(2.min(root.len()));
    let d = wide(drive);
    let mut buf = vec![0u16; 512];
    let n = unsafe { QueryDosDeviceW(d.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    let dev = if n > 0 { String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]) } else { String::new() };
    format!("{dev}{rest}\\").to_ascii_lowercase().encode_utf16().collect()
}

fn starts_ci(s: &[u16], lower_prefix: &[u16]) -> bool {
    s.len() >= lower_prefix.len()
        && s.iter().zip(lower_prefix).all(|(&a, &b)| (if (65..=90).contains(&a) { a + 32 } else { a }) == b)
}

fn vram_used() -> Option<i64> {
    crate::gpu::read().ok().map(|v| v.adapter_used as i64)
}

/// The packaged app's AppUserModelID ("Claude_pzs8sxrjxfjjc!Claude"), if it has one.
fn aumid_of(pid: u32, create: i64) -> String {
    let Ok(h) = act::open(pid, create, 0) else { return String::new() };
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    if unsafe { GetApplicationUserModelId(h.0, &mut len, buf.as_mut_ptr()) } != 0 {
        return String::new();
    }
    let n = (len as usize).saturating_sub(1).min(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Whether an exe is a console (command-line) program: those are never relaunched.
fn is_console_exe(path: &str) -> bool {
    let Ok(b) = std::fs::read(path).map(|mut v| {
        v.truncate(4096);
        v
    }) else {
        return false;
    };
    let pe = b.get(0x3C..0x40).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]) as usize).unwrap_or(0);
    // PE signature (4) + COFF header (20); Subsystem is at offset 68 of the optional header
    matches!(b.get(pe + 24 + 68), Some(&3)) && b.get(pe..pe + 4) == Some(b"PE\0\0")
}

/// An app you or the config name explicitly (rules, lists, your choices): always an app.
fn named_app(cfg: &Config, prefs: &Prefs, name: &[u16]) -> bool {
    cfg.rule(name).is_some()
        || Config::listed(&cfg.relaunch, name)
        || Config::listed(&cfg.no_relaunch, name)
        || cfg.igpu.iter().any(|(x, _)| eq_name(name, x))
        || prefs.user_choice(&String::from_utf16_lossy(name)).is_some()
}

/// One app the plan selected: its processes and what "Relaunch apps" needs.
struct App {
    info: Closed,
    root: (u32, i64),
    /// (pid, create time, depth under the root), shallowest first (the root is first).
    members: Vec<(u32, i64, u32)>,
    /// Lowercase exe names of every member.
    names: Vec<String>,
    /// You started it, not another app: its parent is gone, part of Windows (Explorer, a
    /// shell) or a service. Not when the parent is any app, kept ones included (Claude.exe
    /// above this tool, Steam above a game): their helpers are theirs.
    top_level: bool,
    mb: u64,
    /// Bytes of dedicated discrete-GPU memory held by all members (0 unless asked for).
    vram: u64,
    root_age_s: u64,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClipboardOwner() -> isize;
}

/// Current time as a FILETIME (100 ns ticks since 1601).
fn filetime_now() -> i64 {
    let mut t = 0i64;
    unsafe { GetSystemTimeAsFileTime(&mut t) };
    t
}

/// Decides which apps AI Mode would act on: every user app except Windows, [protect], the AI
/// apps, your "Never close" apps, this tool and its parents; games too unless `keep_games`.
/// `only`: restrict to one exe name and what it started (for testing on a harmless app).
/// The result owns its data (no borrows of the snapshot).
fn plan(cfg: &Config, prefs: &Prefs, me: u32, keep_games: bool, only: Option<&str>, want_vram: bool) -> Result<Vec<App>, String> {
    let mut snap = Snapshot::new();
    snap.refresh()?;
    let vram = if want_vram { crate::gpu::read().ok() } else { None };
    let t = &snap.t;
    let n = t.procs.len();
    let session = t.procs.iter().find(|p| p.pid == me).map_or(1, |p| p.session);
    let mut path = Vec::new();
    let det = crate::detect(cfg, &snap, &mut path);

    // AI apps and their trees (not Claude: AI Mode closes it), games if you keep them,
    // [protect], this tool and its parents
    let mut ai_cfg = cfg.clone();
    ai_cfg.ai_protect.clear();
    let root: Vec<bool> = if keep_games { det.root.clone() } else { vec![false; n] };
    let mut c = Classifier::default();
    c.run(&ai_cfg, t, Mode::Passive, Session { game: keep_games, ai: true }, &root, me);

    let win = windows_nt_prefix();
    let mut in_windows = vec![false; n];
    let mut packaged = vec![false; n];
    for i in 0..n {
        if image_path(t.procs[i].pid, &mut path) {
            in_windows[i] = starts_ci(&path, &win);
            packaged[i] = contains(&path, r"\windowsapps\");
        }
    }
    let wins = act::top_windows();
    let windowed = |i: usize| act::has_window(&wins, t.procs[i].pid);
    // kept because an app above it is kept: your essentials, or a [protect] app that isn't
    // part of Windows (OBS's recorder, PowerToys' modules, NVIDIA Broadcast's helpers)
    let kept_by_ancestor = |i: usize| -> bool {
        let mut k = i;
        for _ in 0..16 {
            let name = String::from_utf16_lossy(t.name(k));
            if prefs.choice(cfg, &name) == Choice::NeverClose || (Config::listed(&cfg.protect, t.name(k)) && !in_windows[k]) {
                return true;
            }
            match c.parent(t, k) {
                Some(p) => k = p,
                None => return false,
            }
        }
        false
    };
    let under_only = |i: usize| -> bool {
        let Some(o) = only else { return true };
        let o = o.to_ascii_lowercase();
        let mut k = i;
        for _ in 0..64 {
            if eq_name(t.name(k), &o) {
                return true;
            }
            match c.parent(t, k) {
                Some(p) => k = p,
                None => return false,
            }
        }
        false
    };
    let mut cand = vec![false; n];
    for i in 0..n {
        let p = t.procs[i];
        if p.pid <= 4 || p.session != session || c.protected[i] || in_windows[i] {
            continue; // services, protected, or part of Windows (shell, input, search...)
        }
        let name = t.name(i);
        if eq_name(name, "opti-offloader.exe") || eq_name(name, "kill-optimizer.exe") {
            continue;
        }
        let user_facing = windowed(i) || packaged[i] || named_app(cfg, prefs, name);
        if let Some(pi) = c.parent(t, i) {
            // started by a service or by a Windows component (not Explorer or a shell you
            // typed into), and nothing says it is an app of yours: it belongs to the system
            let shell = ["explorer.exe", "cmd.exe", "powershell.exe", "pwsh.exe"].iter().any(|s| eq_name(t.name(pi), s));
            let by_system = t.procs[pi].session != session || (in_windows[pi] && !shell);
            if by_system && !user_facing {
                continue;
            }
        }
        if kept_by_ancestor(i) || !under_only(i) {
            continue;
        }
        cand[i] = true;
    }
    // a helper whose same-named parent stays open belongs to that app: keep it too
    loop {
        let mut changed = false;
        for i in 0..n {
            if let (true, Some(pi)) = (cand[i], c.parent(t, i)) {
                if !cand[pi] && t.name(pi) == t.name(i) {
                    cand[i] = false;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // group into apps. An app's top process: its parent isn't closed, or it is a different
    // app started from one (Zen opened from a Discord link), so each relaunches on its own.
    let is_root = |i: usize| -> bool {
        cand[i]
            && match c.parent(t, i) {
                Some(p) if cand[p] => t.name(p) != t.name(i) && (windowed(i) || named_app(cfg, prefs, t.name(i))),
                _ => true,
            }
    };
    let mut root_of = vec![usize::MAX; n];
    for i in 0..n {
        if !cand[i] {
            continue;
        }
        let mut k = i;
        for _ in 0..64 {
            if is_root(k) {
                root_of[i] = k;
                break;
            }
            match c.parent(t, k) {
                Some(p) if cand[p] => k = p,
                _ => break,
            }
        }
    }
    let now = filetime_now();
    let mut apps: Vec<App> = Vec::new();
    for r in 0..n {
        if !cand[r] || root_of[r] != r {
            continue;
        }
        let mut members: Vec<(u32, i64, u32)> = (0..n)
            .filter(|&i| root_of[i] == r)
            .map(|i| {
                let (mut k2, mut d) = (i, 0u32);
                while k2 != r && d < 64 {
                    match c.parent(t, k2) {
                        Some(p) => {
                            k2 = p;
                            d += 1;
                        }
                        None => break,
                    }
                }
                (t.procs[i].pid, t.procs[i].create, d)
            })
            .collect();
        members.sort_unstable_by_key(|m| (m.2, m.0));
        let mut names: Vec<String> = Vec::new();
        let mut had_window = false;
        let mut private = 0u64;
        for i in (0..n).filter(|&i| root_of[i] == r) {
            let nm = String::from_utf16_lossy(t.name(i)).to_ascii_lowercase();
            if !names.contains(&nm) {
                names.push(nm);
            }
            had_window |= windowed(i);
            private += t.procs[i].private;
        }
        let p = t.procs[r];
        let cmd = act::open(p.pid, p.create, 0).ok().and_then(|h| act::cmdline(h.0)).unwrap_or_default();
        let mb = private >> 20;
        apps.push(App {
            info: Closed {
                name: String::from_utf16_lossy(t.name(r)),
                exe: dos_path(p.pid).unwrap_or_default(),
                aumid: aumid_of(p.pid, p.create),
                cmd,
                had_window,
                mb,
            },
            root: (p.pid, p.create),
            vram: vram.as_ref().map_or(0, |v| members.iter().map(|m| v.of(m.0)).sum()),
            members,
            names,
            top_level: c.parent(t, r).is_none_or(|pi| in_windows[pi] || t.procs[pi].session != session),
            mb,
            root_age_s: (now - p.create).max(0) as u64 / 10_000_000,
        });
    }
    Ok(apps)
}

/// Gracefully closes apps: asks every process of every app to quit (Restart Manager, as a
/// sign-out would), leaves alone any that still show a window (probably asking to save:
/// reported in `out.left_open`), terminates the rest deepest first. Returns, per app, whether
/// it was left open. Failures go to `out.failed`.
fn close(apps: &[App], out: &mut Outcome) -> Vec<bool> {
    // 1. ask every process of every app to quit, as a sign-out would
    let mut tops: Vec<Option<act::H>> = Vec::with_capacity(apps.len());
    let mut rm: Vec<RmUniqueProcess> = Vec::new();
    for a in apps {
        tops.push(act::open(a.root.0, a.root.1, SYNCHRONIZE | PROCESS_TERMINATE).ok());
        for &(pid, create, _) in &a.members {
            rm.push(RmUniqueProcess { pid, start_low: create as u32, start_high: (create >> 32) as u32 });
        }
    }
    let mut sess = 0u32;
    let mut key = [0u16; 33];
    if unsafe { RmStartSession(&mut sess, 0, key.as_mut_ptr()) } == 0 {
        unsafe {
            RmRegisterResources(sess, 0, std::ptr::null(), rm.len() as u32, rm.as_ptr(), 0, std::ptr::null());
            RmShutdown(sess, 0, std::ptr::null()); // graceful only; refusals are handled below
            RmEndSession(sess);
        }
    }
    std::thread::sleep(Duration::from_millis(500));

    // 2. still showing a window: asking to save, leave it. The rest: terminate.
    let wins_after = act::top_windows();
    let mut kept = vec![false; apps.len()];
    for (k, a) in apps.iter().enumerate() {
        let gone = tops[k].as_ref().is_none_or(|h| unsafe { WaitForSingleObject(h.0, 0) } == 0);
        if !gone && a.members.iter().any(|m| act::has_window(&wins_after, m.0)) {
            kept[k] = true;
            out.left_open.push(a.info.name.clone());
            continue;
        }
        // deepest first, so nothing respawns a child mid-close
        for &(pid, create, _) in a.members.iter().rev() {
            let is_root = pid == a.root.0 && create == a.root.1;
            match act::open(pid, create, PROCESS_TERMINATE) {
                Ok(h) => {
                    if unsafe { TerminateProcess(h.0, 1) } == 0 && is_root {
                        out.failed.push(a.info.name.clone());
                    }
                }
                Err(OpenErr::Gone) => {}
                Err(_) if is_root => out.failed.push(a.info.name.clone()),
                Err(_) => {}
            }
        }
    }
    kept
}

/// After `close` (apps and `out.closed` in the same order): what stayed open isn't closed.
/// Drops it from `out.closed` and, if `record`, from closed.txt so Relaunch starts no second copy.
fn settle(kept: &[bool], out: &mut Outcome, record: bool) {
    let mut k = 0;
    out.closed.retain(|_| {
        let keep = !kept[k];
        k += 1;
        keep
    });
    if record && kept.iter().any(|&x| x) {
        let mut all = recall();
        all.retain(|x| !out.left_open.iter().any(|n| n.eq_ignore_ascii_case(&x.name)) || out.closed.iter().any(|c| c.exe.eq_ignore_ascii_case(&x.exe)));
        write_all(&all);
    }
}

/// Waits for Windows to reclaim memory, then fills `freed_ram` and `freed_vram`.
fn measure(out: &mut Outcome, ram0: i64, vram0: Option<i64>) {
    std::thread::sleep(Duration::from_millis(1500));
    let (ram1, _) = act::mem();
    out.freed_ram = ram1 - ram0;
    out.freed_vram = match (vram0, vram_used()) {
        (Some(a), Some(b)) => a - b,
        _ => 0,
    };
}

/// Decides what AI Mode closes and, unless `dry`, closes it. `only`: restrict to one exe
/// name and what it started (for testing on a harmless app).
pub fn close_all(cfg: &Config, prefs: &Prefs, me: u32, dry: bool, only: Option<&str>) -> Result<Outcome, String> {
    let (ram0, _) = act::mem();
    let vram0 = vram_used();
    let apps = plan(cfg, prefs, me, !prefs.ai_closes_games, only, false)?;
    let mut out = Outcome::default();
    out.closed = apps.iter().map(|a| a.info.clone()).collect();
    if dry || apps.is_empty() {
        return Ok(out);
    }
    // recorded before anything closes: if we're stopped midway, Relaunch still knows
    remember(&out.closed);
    let kept = close(&apps, &mut out);
    settle(&kept, &mut out, true);
    measure(&mut out, ram0, vram0);
    Ok(out)
}

/// AI Workload bytes of discrete-GPU memory above which an app is closed, not paused: a
/// paused app keeps its VRAM and the AI model needs it.
const VRAM_CLOSE_BYTES: u64 = 200 << 20;

/// Serializes every read-modify-write of paused.txt inside this process, and keeps
/// pause_all's journal-then-suspend and resume_all from interleaving.
static PAUSED_LOCK: Mutex<()> = Mutex::new(());

/// AI Workload: pauses (suspends and trims) every app AI Mode would close. Apps over 200 MiB
/// of discrete-GPU memory and [no-pause] apps are closed instead (recorded in closed.txt, so
/// leaving AI Workload relaunches them by their choice). Apps in a call and the clipboard
/// owner (a paused one hangs every paste) keep running and are reported in `left_open`.
/// Every pause is journaled in paused.txt before anything is suspended.
pub fn pause_all(cfg: &Config, prefs: &Prefs, me: u32, dry: bool, only: Option<&str>) -> Result<Outcome, String> {
    let (ram0, _) = act::mem();
    let vram0 = vram_used();
    let apps = plan(cfg, prefs, me, !prefs.ai_closes_games, only, true)?;
    let calls = crate::offload::apps_in_call();
    let clip = act::window_pid(unsafe { GetClipboardOwner() });
    let already: Vec<(u32, i64)> = read_paused().iter().map(|l| (l.pid, l.create)).collect();
    let mut out = Outcome::default();
    let (mut to_close, mut to_pause): (Vec<App>, Vec<App>) = (Vec::new(), Vec::new());
    for a in apps {
        if a.names.iter().any(|n| calls.contains(n)) || (clip != 0 && a.members.iter().any(|m| m.0 == clip)) {
            out.left_open.push(a.info.name.clone());
        } else if already.contains(&a.root) {
            // paused by an earlier run: suspending again would need two resumes
        } else if a.vram > VRAM_CLOSE_BYTES || a.names.iter().any(|n| cfg.no_pause.iter().any(|x| **x == **n)) {
            to_close.push(a);
        } else {
            to_pause.push(a);
        }
    }
    out.closed = to_close.iter().map(|a| a.info.clone()).collect();
    if dry {
        out.paused = to_pause.iter().map(|a| a.info.name.clone()).collect();
        return Ok(out);
    }
    if to_close.is_empty() && to_pause.is_empty() {
        return Ok(out);
    }
    // journal everything before touching anything: a crash can never leave an app suspended
    // without a line that resume_all can undo. The lock is held until every pause is done, so
    // a resume_all on another thread (sign-out, exit) can't drop a line before its pause.
    let guard = PAUSED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // only what this run journals is suspended: a process already in paused.txt is paused
    // already, and a second suspend would outlast resume_all's single resume
    let mut mine: Vec<(u32, i64)> = Vec::new();
    if !to_pause.is_empty() {
        let mut all = read_paused();
        for a in &to_pause {
            for &(pid, create, _) in &a.members {
                if !all.iter().any(|l| l.pid == pid && l.create == create) {
                    let root = (pid, create) == a.root;
                    all.push(PausedLine { pid, create, name: a.info.name.clone(), mb: if root { a.mb } else { 0 } });
                    mine.push((pid, create));
                }
            }
        }
        write_paused(&all).map_err(|e| format!("paused.txt: {e} (nothing was paused)"))?;
    }
    if !to_close.is_empty() {
        remember(&out.closed);
    }

    let mut unpaused: Vec<(u32, i64)> = Vec::new();
    for a in &to_pause {
        let (mut root_ok, mut skip) = (false, false);
        for &(pid, create, _) in &a.members {
            if !mine.contains(&(pid, create)) {
                continue;
            }
            if skip {
                unpaused.push((pid, create));
                continue;
            }
            let is_root = (pid, create) == a.root;
            match act::pause_pid(pid, create) {
                Ok(()) => root_ok |= is_root,
                Err(OpenErr::Gone) => unpaused.push((pid, create)),
                Err(e) => {
                    out.failed.push(format!("{}: pause failed: {}", a.info.name, e.text()));
                    unpaused.push((pid, create));
                    skip = is_root; // a root that won't pause: leave its helpers running too
                }
            }
        }
        if root_ok {
            out.paused.push(a.info.name.clone());
        }
    }
    // what wasn't suspended leaves paused.txt: resume_all must not resume what nobody paused,
    // nor fail on it at every call (an elevated app denies the resume as it denied the pause)
    if !unpaused.is_empty() {
        let mut rest = read_paused();
        rest.retain(|l| !unpaused.contains(&(l.pid, l.create)));
        if let Err(e) = write_paused(&rest) {
            out.failed.push(format!("paused.txt: {e}"));
        }
    }
    drop(guard);
    if !to_close.is_empty() {
        let kept = close(&to_close, &mut out);
        settle(&kept, &mut out, true);
    }
    measure(&mut out, ram0, vram0);
    Ok(out)
}

/// Closes idle bloat, in every mode: top-level apps whose choice is "Stay closed", not used in
/// the last `idle_s` seconds (`recent`: lowercase exe names used since, root alive that long),
/// holding at least `min_mb` MB and not in a call. Games are always kept. They are not
/// recorded for Relaunch: they stay closed. Apps asking to save are left open and reported.
pub fn close_bloat(cfg: &Config, prefs: &Prefs, me: u32, recent: &[String], idle_s: u64, min_mb: u64) -> Result<Outcome, String> {
    let mut apps = plan(cfg, prefs, me, true, None, false)?;
    let calls = crate::offload::apps_in_call();
    apps.retain(|a| {
        let lower = a.info.name.to_ascii_lowercase();
        prefs.choice(cfg, &a.info.name) == Choice::StayClosed
            && a.top_level
            && !recent.contains(&lower)
            && a.root_age_s >= idle_s
            && a.mb >= min_mb
            && !a.names.iter().any(|n| calls.contains(n))
    });
    let mut out = Outcome::default();
    if apps.is_empty() {
        return Ok(out);
    }
    out.closed = apps.iter().map(|a| a.info.clone()).collect();
    let kept = close(&apps, &mut out);
    settle(&kept, &mut out, false);
    Ok(out)
}

/// One process AI Workload suspended: `pid\tcreate\tappname\tmb` in paused.txt.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PausedLine {
    pid: u32,
    create: i64,
    name: String,
    /// The app's memory on its root's line, 0 on its helpers' lines.
    mb: u64,
}

fn paused_path() -> std::path::PathBuf {
    act::journal_path().with_file_name("paused.txt")
}

fn format_paused(l: &PausedLine) -> String {
    format!("{}\t{}\t{}\t{}\n", l.pid, l.create, l.name.replace(['\t', '\r', '\n'], " "), l.mb)
}

fn parse_paused(line: &str) -> Option<PausedLine> {
    let mut f = line.splitn(4, '\t');
    Some(PausedLine { pid: f.next()?.parse().ok()?, create: f.next()?.parse().ok()?, name: f.next()?.into(), mb: f.next()?.trim().parse().ok()? })
}

fn read_paused() -> Vec<PausedLine> {
    let Ok(text) = std::fs::read_to_string(paused_path()) else { return Vec::new() };
    text.lines().filter_map(parse_paused).collect()
}

/// Rewrites paused.txt atomically (tmp + rename); removes it when there is nothing left.
fn write_paused(all: &[PausedLine]) -> Result<(), String> {
    let p = paused_path();
    if all.is_empty() {
        return match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        };
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let s: String = all.iter().map(format_paused).collect();
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, s).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
}

/// An app that is paused now.
pub struct Paused {
    pub name: String,
    pub mb: u64,
}

fn group_paused(lines: &[PausedLine]) -> Vec<Paused> {
    let mut out: Vec<Paused> = Vec::new();
    for l in lines {
        match out.iter_mut().find(|p| p.name.eq_ignore_ascii_case(&l.name)) {
            Some(p) => p.mb += l.mb,
            None => out.push(Paused { name: l.name.clone(), mb: l.mb }),
        }
    }
    out
}

/// The apps AI Workload paused and nothing resumed yet, grouped by app name.
pub fn paused() -> Vec<Paused> {
    group_paused(&read_paused())
}

/// Resumes every journaled process once (one that is gone counts as done). Lines that failed
/// stay in paused.txt for another try; the file goes when empty. Safe to call any time.
/// Returns (resumed app names, failures as "name: reason").
pub fn resume_all() -> (Vec<String>, Vec<String>) {
    let (mut resumed, mut failed) = (Vec::new(), Vec::new());
    // first, and held throughout: pause_all journals and suspends under this lock, so a line
    // is never dropped here while its process is still about to be suspended there
    let _g = PAUSED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let lines = read_paused();
    if lines.is_empty() {
        return (resumed, failed);
    }
    let mut done: Vec<(u32, i64)> = Vec::new();
    let mut seen: Vec<(u32, i64)> = Vec::new();
    for l in &lines {
        let key = (l.pid, l.create);
        if seen.contains(&key) {
            continue; // a duplicate line: never resume the same process twice
        }
        seen.push(key);
        match act::resume_pid(l.pid, l.create) {
            Ok(()) => {
                done.push(key);
                if !resumed.contains(&l.name) {
                    resumed.push(l.name.clone());
                }
            }
            Err(OpenErr::Gone) => done.push(key),
            Err(e) => failed.push(format!("{}: {}", l.name, e.text())),
        }
    }
    // re-read: anything journaled since (by another process) stays
    let mut rest = read_paused();
    rest.retain(|l| !done.contains(&(l.pid, l.create)));
    if let Err(e) = write_paused(&rest) {
        failed.push(format!("paused.txt: {e}"));
    }
    (resumed, failed)
}


fn closed_path() -> std::path::PathBuf {
    act::journal_path().with_file_name("closed.txt")
}

/// Adds closed apps to the list "Relaunch apps" works from (one line per exe).
fn remember(closed: &[Closed]) {
    let mut all = recall();
    for c in closed {
        if c.exe.is_empty() {
            continue;
        }
        all.retain(|x| !x.exe.eq_ignore_ascii_case(&c.exe));
        all.push(c.clone());
    }
    write_all(&all);
}

/// Rewrites closed.txt atomically (tmp + rename).
fn write_all(all: &[Closed]) {
    let p = closed_path();
    if all.is_empty() {
        let _ = std::fs::remove_file(p);
        return;
    }
    let clean = |v: &str| v.replace(['\t', '\r', '\n'], " ");
    let mut s = String::new();
    for c in all {
        s.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            clean(&c.name),
            c.had_window as u8,
            c.mb,
            clean(&c.exe),
            clean(&c.aumid),
            clean(&c.cmd)
        ));
    }
    let tmp = p.with_extension("tmp");
    if std::fs::write(&tmp, s).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// The apps AI Mode closed and nothing relaunched yet.
pub fn recall() -> Vec<Closed> {
    let Ok(text) = std::fs::read_to_string(closed_path()) else { return Vec::new() };
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(6, '\t').collect();
            (f.len() == 6).then(|| Closed {
                name: f[0].into(),
                had_window: f[1] == "1",
                mb: f[2].parse().unwrap_or(0),
                exe: f[3].into(),
                aumid: f[4].into(),
                cmd: f[5].into(),
            })
        })
        .collect()
}

/// Forgets what an earlier session closed (the agent starts fresh after a sign-in).
pub fn forget_all() {
    let _ = std::fs::remove_file(closed_path());
}

/// Whether this exact program (by full path) is running.
pub fn running(t: &Table, name: &str, exe: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    (0..t.procs.len()).any(|i| {
        eq_name(t.name(i), &lower) && (exe.is_empty() || dos_path(t.procs[i].pid).is_some_and(|p| p.eq_ignore_ascii_case(exe)))
    })
}

/// Whether "Relaunch apps" would start this entry now.
pub fn relaunchable(cfg: &Config, prefs: &Prefs, t: &Table, c: &Closed) -> bool {
    prefs.relaunches(cfg, &c.name, c.had_window) && (!c.aumid.is_empty() || !is_console_exe(&c.exe)) && !running(t, &c.name, &c.exe)
}

/// Starts again every closed app you want back (Explorer as parent; packaged apps through
/// their app ID; one-shot arguments dropped; never console programs). Bloat stays closed
/// and leaves the list; failures stay for another try. Returns (started, stayed closed,
/// failed) app names.
pub fn relaunch(cfg: &Config, prefs: &Prefs) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (mut started, mut stayed, mut failed) = (Vec::new(), Vec::new(), Vec::new());
    let mut snap = Snapshot::new();
    if snap.refresh().is_err() {
        return (started, stayed, failed);
    }
    let mut keep = Vec::new();
    for c in recall() {
        if !prefs.relaunches(cfg, &c.name, c.had_window) || (c.aumid.is_empty() && is_console_exe(&c.exe)) {
            stayed.push(c.name.clone());
            continue;
        }
        if running(&snap.t, &c.name, &c.exe) {
            started.push(c.name.clone()); // already back
            continue;
        }
        let r = if !c.aumid.is_empty() {
            let explorer = std::env::var("SystemRoot").map(|r| format!(r"{r}\explorer.exe")).unwrap_or_else(|_| r"C:\Windows\explorer.exe".into());
            act::launch(&explorer, &format!("\"{explorer}\" shell:AppsFolder\\{}", c.aumid), &snap, None)
        } else {
            act::launch(&c.exe, &act::restart_line(&c.cmd, &c.exe, None), &snap, None)
        };
        match r {
            Ok(_) => started.push(c.name.clone()),
            Err(e) => {
                failed.push(format!("{}: {e}", c.name));
                keep.push(c);
            }
        }
    }
    write_all(&keep);
    (started, stayed, failed)
}

/// Exe names (lowercase) of the user apps in a process table: in your session, not part of
/// Windows, not protected, not a service's helper. For the Apps page.
pub fn user_apps(cfg: &Config, t: &Table, c: &Classifier, session: u32) -> Vec<String> {
    let win = windows_nt_prefix();
    let mut path = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for i in 0..t.procs.len() {
        let p = t.procs[i];
        if p.pid <= 4 || p.session != session || c.protected[i] {
            continue;
        }
        if image_path(p.pid, &mut path) && starts_ci(&path, &win) {
            continue;
        }
        if c.parent(t, i).is_some_and(|pi| t.procs[pi].session != session) {
            continue;
        }
        let name = String::from_utf16_lossy(t.name(i)).to_ascii_lowercase();
        if !out.contains(&name) && !Config::listed(&cfg.ai, t.name(i)) {
            out.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_programs_are_recognised() {
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        assert!(is_console_exe(&format!(r"{sysroot}\System32\cmd.exe")));
        assert!(!is_console_exe(&format!(r"{sysroot}\explorer.exe")));
        assert!(!is_console_exe(r"C:\does\not\exist.exe"));
    }

    #[test]
    fn paused_line_round_trip() {
        let l = PausedLine { pid: 4242, create: 133_800_000_000_000_000, name: "Visual Studio Code.exe".into(), mb: 812 };
        let s = format_paused(&l);
        assert!(s.ends_with('\n'));
        assert_eq!(parse_paused(s.trim_end_matches('\n')), Some(l));
        assert_eq!(parse_paused("12\tnot-a-number\tx\t1"), None);
        // tabs in a name cannot break the format
        let t = PausedLine { pid: 1, create: 2, name: "a\tb".into(), mb: 0 };
        assert_eq!(parse_paused(format_paused(&t).trim_end()).unwrap().name, "a b");
    }

    #[test]
    fn paused_apps_group_by_name() {
        let line = |pid, name: &str, mb| PausedLine { pid, create: 1, name: name.into(), mb };
        let g = group_paused(&[line(1, "Zen.exe", 500), line(2, "Spotify.exe", 90), line(3, "zen.exe", 0), line(4, "Zen.exe", 120)]);
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].name.as_str(), g[0].mb), ("Zen.exe", 620));
        assert_eq!((g[1].name.as_str(), g[1].mb), ("Spotify.exe", 90));
    }
}
