//! AI Workload: close every app in your session except Windows itself, [protect] (anti-cheat,
//! audio, input hooks, capture) and everything they started, the AI apps (Bionic / LM
//! Studio / llama-server) and everything they started, your "Never close" apps, this tool,
//! and anything a kept app was started from (Steam stays while a kept game runs).
//!
//! Apps are killed, never paused: a paused app can freeze the desktop (a paused Steam hung a
//! running game; a paused app with a global mouse hook lags every mouse move). Closing asks
//! nicely first: Windows' Restart Manager asks each app to quit the way a sign-out does, so
//! apps save their state; whatever still runs after a short grace is terminated, deepest
//! process first. "Relaunch apps" brings back what you want back.

use crate::act::{self, OpenErr};
use crate::prefs::{Choice, Prefs};
use crate::rules::{Classifier, Config, Mode, Session, contains, eq_name};
use crate::sys::{Handle, Snapshot, Table, dos_path, image_path, wide};
use std::time::{Duration, Instant};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemTimeAsFileTime(ft: *mut i64);
    fn QueryDosDeviceW(name: *const u16, target: *mut u16, max: u32) -> u32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn GetApplicationUserModelId(h: Handle, len: *mut u32, id: *mut u16) -> i32;
}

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
    /// Apps left running on purpose (a "Save changes?" prompt is up).
    pub left_open: Vec<String>,
    /// Sweeps: big apps (200 MB+) the mode would kill but that are in use, with why.
    pub spared: Vec<String>,
    pub failed: Vec<String>,
    /// Available RAM gained and discrete-GPU dedicated memory released, in bytes.
    pub freed_ram: i64,
    pub freed_vram: i64,
}

/// NT path of the Windows folder, lowercase UTF-16 with a trailing backslash
/// ("\device\harddiskvolume3\windows\"), to match `image_path` without opening processes.
pub(crate) fn windows_nt_prefix() -> Vec<u16> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let (drive, rest) = root.split_at(2.min(root.len()));
    let d = wide(drive);
    let mut buf = vec![0u16; 512];
    let n = unsafe { QueryDosDeviceW(d.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    let dev = if n > 0 { String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]) } else { String::new() };
    format!("{dev}{rest}\\").to_ascii_lowercase().encode_utf16().collect()
}

pub(crate) fn starts_ci(s: &[u16], lower_prefix: &[u16]) -> bool {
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
    use std::io::Read;
    let mut buf = [0u8; 4096];
    let Ok(n) = std::fs::File::open(path).and_then(|mut f| f.read(&mut buf)) else {
        return false;
    };
    let b = &buf[..n];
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
    /// A game (closed before everything else, with more time to save).
    game: bool,
    /// Started from Explorer or a shell you typed into: you opened it by hand.
    by_hand: bool,
    mb: u64,
    root_age_s: u64,
}

/// Current time as a FILETIME (100 ns ticks since 1601).
fn filetime_now() -> i64 {
    let mut t = 0i64;
    unsafe { GetSystemTimeAsFileTime(&mut t) };
    t
}

/// Terminals and shells: they and everything they started are command-line work, never closed.
pub(crate) const CONSOLE: [&str; 9] =
    ["windowsterminal.exe", "openconsole.exe", "conhost.exe", "cmd.exe", "powershell.exe", "pwsh.exe", "bash.exe", "sh.exe", "wsl.exe"];

/// Decides which apps AI Mode would act on: every user app except Windows, [protect], the AI
/// apps, your "Never close" apps, this tool and its parents; games too unless `keep_games`.
/// `only`: restrict to one exe name and what it started (for testing on a harmless app).
/// The result owns its data (no borrows of the snapshot).
fn plan(cfg: &Config, prefs: &Prefs, me: u32, keep_games: bool, only: Option<&str>) -> Result<Vec<App>, String> {
    let mut snap = Snapshot::new();
    snap.refresh()?;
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
    // Git Bash / MSYS2 / Cygwin tools (tail, awk, grep...): their parent shell is often gone
    // (fork emulation), so the terminal rule below can't see them; they are command-line work
    let mut unix_tool = vec![false; n];
    // [essential] install folders (Helium, whose exe name chrome.exe is shared with Chrome)
    let mut kept_path = vec![false; n];
    if det.facts.len() == n {
        // `detect` just read these paths (once per process, see tick::facts): the same four tests
        for (i, f) in det.facts.iter().enumerate() {
            in_windows[i] = f.in_windows;
            kept_path[i] = f.kept_path;
            packaged[i] = f.packaged;
            unix_tool[i] = f.unix_tool;
        }
    } else {
        for i in 0..n {
            if image_path(t.procs[i].pid, &mut path) {
                in_windows[i] = starts_ci(&path, &win);
                kept_path[i] = cfg.essential_paths.iter().any(|x| contains(&path, x));
                packaged[i] = contains(&path, r"\windowsapps\");
                unix_tool[i] = [r"\git\usr\bin\", r"\git\mingw64\bin\", r"\msys64\", r"\cygwin"].iter().any(|d| contains(&path, d));
            }
        }
    }
    let wins = act::top_windows();
    let windowed = |i: usize| act::has_window(&wins, t.procs[i].pid);
    // kept because an app above it is kept: your essentials, or a [protect] app that isn't
    // part of Windows (OBS's recorder, PowerToys' modules, NVIDIA Broadcast's helpers)
    // command-line work (CONSOLE): a terminal or shell, and whatever runs in it (a build, a
    // script, Claude Code's tools), is something you started and are waiting on
    let kept_by_ancestor = |i: usize| -> bool {
        let mut k = i;
        for _ in 0..16 {
            let name = String::from_utf16_lossy(t.name(k));
            if prefs.choice(cfg, &name) == Choice::NeverClose
                || kept_path[k]
                || (Config::listed(&cfg.protect, t.name(k)) && !in_windows[k])
                || CONSOLE.iter().any(|s| eq_name(t.name(k), s))
            {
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
    // the launchers a kept, running game was started from (Steam for Deadlock, Epic for
    // Fortnite): their helpers (steamwebhelper: Steam's UI and overlay) stay; other launchers'
    // helpers don't
    let mut game_launcher = vec![false; n];
    if keep_games {
        for &g in &det.games {
            let mut k = g;
            for _ in 0..16 {
                let Some(p) = c.parent(t, k) else { break };
                if Config::listed(&cfg.launchers, t.name(p)) {
                    game_launcher[p] = true;
                }
                k = p;
            }
        }
    }
    let mut cand = vec![false; n];
    for i in 0..n {
        let p = t.procs[i];
        if p.pid <= 4 || p.session != session || c.protected[i] || in_windows[i] {
            continue; // services, protected, or part of Windows (shell, input, search...)
        }
        let name = t.name(i);
        if ["opti-loader.exe", "opti-offloader.exe", "kill-optimizer.exe"].iter().any(|s| eq_name(name, s)) {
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
        if kept_by_ancestor(i) || !under_only(i) || unix_tool[i] {
            continue;
        }
        if c.parent(t, i).is_some_and(|pi| game_launcher[pi]) {
            continue; // a kept game's launcher helper (steamwebhelper: Steam's UI and overlay)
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
    // never close what a kept game or a kept console program was started from: a game dies
    // or hangs without its launcher (Steam), Claude Code dies with its terminal. A kept app
    // with its own window doesn't need its parent (Zen opened from a Discord link must not
    // keep Discord alive).
    let anchors: Vec<usize> = (0..n)
        .filter(|&i| {
            let p = t.procs[i];
            let kept_game = keep_games && det.games.contains(&i);
            let kept_console = (c.protected[i] || kept_by_ancestor(i)) && !windowed(i) && !in_windows[i] && p.session == session && p.pid > 4;
            !cand[i] && (kept_game || kept_console)
        })
        .collect();
    for i in anchors {
        let mut k = i;
        for _ in 0..16 {
            match c.parent(t, k) {
                Some(pk) => {
                    cand[pk] = false;
                    k = pk;
                }
                None => break,
            }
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
        let mb = private >> 20;
        apps.push(App {
            info: Closed { name: String::from_utf16_lossy(t.name(r)), exe: String::new(), aumid: String::new(), cmd: String::new(), had_window, mb },
            root: (p.pid, p.create),
            members,
            names,
            top_level: c.parent(t, r).is_none_or(|pi| in_windows[pi] || t.procs[pi].session != session),
            game: det.games.iter().any(|&g| root_of.get(g) == Some(&r)),
            by_hand: {
                // started from Explorer or a shell, directly or through apps that were
                let shell = |pi: usize| ["explorer.exe", "cmd.exe", "powershell.exe", "pwsh.exe", "windowsterminal.exe", "openconsole.exe"].iter().any(|s| eq_name(t.name(pi), s));
                let (mut k, mut hand) = (r, false);
                for _ in 0..16 {
                    match c.parent(t, k) {
                        Some(pi) if shell(pi) => {
                            hand = true;
                            break;
                        }
                        Some(pi) if cand[pi] => k = pi,
                        _ => break,
                    }
                }
                hand
            },
            mb,
            root_age_s: (now - p.create).max(0) as u64 / 10_000_000,
        });
    }
    Ok(apps)
}

/// Fills what Relaunch needs (path, app id, command line): it opens each process, so only
/// for the apps that will really be closed.
fn describe(apps: &mut [App]) {
    for a in apps {
        let (pid, create) = a.root;
        a.info.exe = dos_path(pid).unwrap_or_default();
        a.info.aumid = aumid_of(pid, create);
        a.info.cmd = act::open(pid, create, 0).ok().and_then(|h| act::cmdline(h.0)).unwrap_or_default();
    }
}

/// How long apps get to quit when asked before they are killed; games get a little longer
/// to save and exit. (Researched practice: 3 s, 5 s for games.)
const GRACE: Duration = Duration::from_secs(3);
const GAME_GRACE: Duration = Duration::from_secs(5);
const WM_CLOSE: u32 = 0x0010;

#[link(name = "user32")]
unsafe extern "system" {
    fn PostMessageW(h: isize, msg: u32, w: usize, l: isize) -> i32;
    fn IsWindowEnabled(h: isize) -> i32;
}

/// Closes apps, reliably. Games first, then the rest, so a game never loses its launcher
/// (Steam) while it still runs. Failures go to `out.failed`.
fn close(apps: &[App], since: i64, out: &mut Outcome) {
    let (games, rest): (Vec<&App>, Vec<&App>) = apps.iter().partition(|a| a.game);
    close_group(&games, GAME_GRACE, since, out);
    close_group(&rest, GRACE, since, out);
}

/// 1. asks: WM_CLOSE to every visible top-level window of every process (what clicking X
///    does; not Restart Manager, an installer tool where one app saying no cancels all);
/// 2. waits up to `grace` for every app's top process to exit;
/// 3. kills what still runs: the top process first (Chromium/Electron apps respawn their
///    helpers only while it lives), then its helpers deepest first;
/// 4. sweeps twice, 300 ms apart, for helpers started meanwhile (after `since`, the plan's
///    time: anything older was there when we decided, and was kept on purpose).
/// An app still showing a disabled window (a modal "Save changes?" is up) is left running
/// and reported in `out.left_open`: that is your unsaved work.
fn close_group(apps: &[&App], grace: Duration, since: i64, out: &mut Outcome) {
    if apps.is_empty() {
        return;
    }
    let wins = act::top_windows();
    let mut tops: Vec<Option<act::H>> = Vec::with_capacity(apps.len());
    for a in apps {
        tops.push(act::open(a.root.0, a.root.1, SYNCHRONIZE | PROCESS_TERMINATE).ok());
        for &(pid, _, _) in &a.members {
            let from = wins.partition_point(|w| w.0 < pid);
            for &(_, w) in wins[from..].iter().take_while(|w| w.0 == pid) {
                unsafe { PostMessageW(w, WM_CLOSE, 0, 0) };
            }
        }
    }
    let t0 = Instant::now();
    while t0.elapsed() < grace {
        if tops.iter().all(|h| h.as_ref().is_none_or(|h| unsafe { WaitForSingleObject(h.0, 0) } == 0)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let kill = |pid: u32, create: i64| -> Result<(), ()> {
        match act::open(pid, create, PROCESS_TERMINATE | SYNCHRONIZE) {
            Ok(h) => {
                if unsafe { TerminateProcess(h.0, 1) } != 0 || unsafe { WaitForSingleObject(h.0, 0) } == 0 {
                    Ok(())
                } else {
                    Err(())
                }
            }
            Err(OpenErr::Gone) => Ok(()),
            Err(_) => Err(()),
        }
    };
    let wins_after = act::top_windows();
    let mut asked: Vec<bool> = vec![false; apps.len()];
    for (k, a) in apps.iter().enumerate() {
        let alive = tops[k].as_ref().is_some_and(|h| unsafe { WaitForSingleObject(h.0, 0) } != 0);
        asked[k] = alive
            && a.members.iter().any(|m| {
                let from = wins_after.partition_point(|w| w.0 < m.0);
                wins_after[from..].iter().take_while(|w| w.0 == m.0).any(|w| unsafe { IsWindowEnabled(w.1) } == 0)
            });
        if asked[k] {
            out.left_open.push(a.info.name.clone());
        }
    }
    for (k, a) in apps.iter().enumerate() {
        if asked[k] {
            continue;
        }
        if kill(a.root.0, a.root.1).is_err() {
            out.failed.push(a.info.name.clone());
        }
        for &(pid, create, _) in a.members.iter().rev() {
            if (pid, create) != a.root {
                let _ = kill(pid, create);
            }
        }
    }
    // helpers a dying app started after the plan: children of any process we closed
    let mut killed: Vec<(u32, i64)> =
        apps.iter().zip(&asked).filter(|(_, a)| !**a).flat_map(|(a, _)| a.members.iter().map(|m| (m.0, m.1))).collect();
    killed.sort_unstable();
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(300));
        let mut snap = Snapshot::new();
        if snap.refresh().is_err() {
            break;
        }
        let mut found = Vec::new();
        for p in &snap.t.procs {
            let from = killed.partition_point(|k| k.0 < p.ppid);
            // a child is younger than its parent; an older process just reuses a dead pid
            if p.create > since && killed[from..].iter().take_while(|k| k.0 == p.ppid).any(|k| p.create > k.1) {
                found.push((p.pid, p.create));
            }
        }
        if found.is_empty() {
            break;
        }
        for &(pid, create) in &found {
            let _ = kill(pid, create);
        }
        killed.extend(found);
        killed.sort_unstable();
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

/// AI Workload: decides what to close and, unless `dry`, closes it. `only`: restrict to one exe
/// name and what it started (for testing on a harmless app).
pub fn close_all(cfg: &Config, prefs: &Prefs, me: u32, dry: bool, only: Option<&str>) -> Result<Outcome, String> {
    let (ram0, _) = act::mem();
    let vram0 = vram_used();
    let since = filetime_now();
    let mut apps = plan(cfg, prefs, me, !prefs.ai_closes_games, only)?;
    let mut out = Outcome::default();
    // an app with audio open on a Bluetooth device stays: closing it makes the headset switch
    // profiles and drop
    let bt = crate::audio::bluetooth_pids();
    apps.retain(|a| {
        let listener = a.names.iter().any(|n| cfg.listens.iter().any(|l| **l == **n));
        let keep = !listener && a.members.iter().any(|m| bt.binary_search(&m.0).is_ok());
        if keep {
            out.spared.push(format!("{} (Bluetooth audio)", a.info.name));
        }
        !keep
    });
    describe(&mut apps);
    out.closed = apps.iter().map(|a| a.info.clone()).collect();
    if dry || apps.is_empty() {
        return Ok(out);
    }
    // recorded before anything closes: if we're stopped midway, Relaunch still knows
    remember(&out.closed);
    close(&apps, since, &mut out);
    out.closed.retain(|c| !out.left_open.contains(&c.name));
    measure(&mut out, ram0, vram0);
    Ok(out)
}

/// What one sweep may kill, among the apps you aren't using (see `prefs::Mode::sweep`).
pub struct Sweep<'a> {
    /// (lowercase exe name, seconds since it was last the app in front).
    pub used: &'a [(String, u64)],
    /// Lowercase exe names that count as in use whatever `used` says: audible, busy on the
    /// CPU (a download, a build, Claude working), the running game's launcher and helpers.
    pub busy: &'a [String],
    /// "Stay closed" apps: killed after this many seconds unused, from this many MB.
    pub bloat_idle_s: u64,
    pub bloat_min_mb: u64,
    /// Aggressive: any other app (Auto or Relaunch) unused this long.
    pub apps_idle_s: Option<u64>,
    /// AI Workload: seconds since it began. An app started since then that you didn't open
    /// (never in front, not started from Explorer or a shell) is killed.
    pub ai_since_s: Option<u64>,
    /// How long the agent has been watching: an app it never saw in front counts as unused
    /// for at most this long (after a restart, "never seen" doesn't mean "never used").
    pub observed_s: u64,
}

/// One sweep: kills the apps `s` allows, never a game, an app in a call or playing sound, or
/// anything another app started (its helpers go with it). Apps you may want back (all but
/// "Stay closed") are recorded for Relaunch.
pub fn close_idle(cfg: &Config, prefs: &Prefs, me: u32, s: &Sweep) -> Result<Outcome, String> {
    let since = filetime_now();
    let mut apps = plan(cfg, prefs, me, true, None)?;
    // fresh, never the 5 s cache (review 2026-12-12): this list spares apps from a kill, and the
    // sweep runs once a minute off the UI thread, so the extra registry read is cheap.
    let calls = crate::offload::apps_in_call_now();
    let mut spared: Vec<String> = Vec::new();
    apps.retain(|a| {
        if a.game {
            return false;
        }
        // seconds since any of its processes was in front; never in front = its whole life
        let last = a.names.iter().filter_map(|n| s.used.iter().find(|(u, _)| u == n).map(|(_, t)| *t)).min();
        let idle = last.unwrap_or(a.root_age_s.min(s.observed_s));
        let unused_for = |secs: u64| idle >= secs && a.root_age_s >= secs;
        let choice = prefs.choice(cfg, &a.info.name);
        let bloat = choice == Choice::StayClosed && a.top_level && unused_for(s.bloat_idle_s) && a.mb >= s.bloat_min_mb;
        let unused = s.apps_idle_s.is_some_and(|t| matches!(choice, Choice::Auto | Choice::Relaunch) && a.top_level && unused_for(t));
        // never in front since it started (whole seconds: in front within its first second counts)
        let stray = s.ai_since_s.is_some_and(|t| a.root_age_s < t && last.is_none_or(|i| i > a.root_age_s) && !a.by_hand);
        if !(bloat || unused || stray) {
            return false;
        }
        let why = if a.names.iter().any(|n| calls.contains(n)) {
            Some("in a call")
        } else {
            a.names.iter().find(|n| s.busy.contains(n)).map(|_| "in use: audible, busy or the game's launcher")
        };
        if let Some(why) = why {
            if a.mb >= 200 {
                spared.push(format!("{} ({why})", a.info.name));
            }
            return false;
        }
        true
    });
    // the app in front now is in use, whatever the list said a moment ago
    let fg = act::window_pid(unsafe { act::GetForegroundWindow() });
    apps.retain(|a| !a.members.iter().any(|m| m.0 == fg));
    let mut out = Outcome { spared, ..Outcome::default() };
    if apps.is_empty() {
        return Ok(out);
    }
    describe(&mut apps);
    out.closed = apps.iter().map(|a| a.info.clone()).collect();
    let back: Vec<Closed> = apps.iter().filter(|a| prefs.choice(cfg, &a.info.name) != Choice::StayClosed).map(|a| a.info.clone()).collect();
    if !back.is_empty() {
        remember(&back); // before closing: if we're stopped midway, Relaunch still knows
    }
    close(&apps, since, &mut out);
    out.closed.retain(|c| !out.left_open.contains(&c.name));
    Ok(out)
}
fn closed_path() -> std::path::PathBuf {
    act::journal_path().with_file_name("closed.txt")
}

/// closed.txt is read-modify-written by the sweep's and AI Workload's workers and by Relaunch
/// on the UI thread: one at a time.
static CLOSED_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Adds closed apps to the list "Relaunch apps" works from (one line per exe).
fn remember(closed: &[Closed]) {
    let _g = CLOSED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
/// Whether this closed app comes back: by its choice, except that a game with no choice of
/// yours stays closed (you meant to stop playing), and console programs never do.
fn wanted_back(cfg: &Config, prefs: &Prefs, c: &Closed) -> bool {
    let game = prefs.choice(cfg, &c.name) == Choice::Auto && cfg.is_game(&wide(&c.exe));
    prefs.relaunches(cfg, &c.name, c.had_window) && !game && (!c.aumid.is_empty() || !is_console_exe(&c.exe))
}

pub fn relaunchable(cfg: &Config, prefs: &Prefs, t: &Table, c: &Closed) -> bool {
    wanted_back(cfg, prefs, c) && !running(t, &c.name, &c.exe)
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
    let _g = CLOSED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut keep = Vec::new();
    for c in recall() {
        if !wanted_back(cfg, prefs, &c) {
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
}
