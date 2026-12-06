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
use std::time::Duration;

#[link(name = "kernel32")]
unsafe extern "system" {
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
    /// Apps still showing a window after being asked to quit (probably asking to save).
    pub left_open: Vec<String>,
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

/// Decides what AI Mode closes and, unless `dry`, closes it. `only`: restrict to one exe
/// name and what it started (for testing on a harmless app).
pub fn close_all(cfg: &Config, prefs: &Prefs, me: u32, dry: bool, only: Option<&str>) -> Result<Outcome, String> {
    let (ram0, _) = act::mem();
    let vram0 = vram_used();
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
    let keep_games = !prefs.ai_closes_games;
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
    let mut out = Outcome::default();
    let mut apps: Vec<(usize, Vec<usize>, bool)> = Vec::new(); // (root, members, had_window)
    for r in 0..n {
        if !cand[r] || root_of[r] != r {
            continue;
        }
        let members: Vec<usize> = (0..n).filter(|&i| root_of[i] == r).collect();
        let had_window = members.iter().any(|&i| windowed(i));
        let p = t.procs[r];
        let cmd = act::open(p.pid, p.create, 0).ok().and_then(|h| act::cmdline(h.0)).unwrap_or_default();
        out.closed.push(Closed {
            name: String::from_utf16_lossy(t.name(r)),
            exe: dos_path(p.pid).unwrap_or_default(),
            aumid: aumid_of(p.pid, p.create),
            cmd,
            had_window,
            mb: members.iter().map(|&i| t.procs[i].private).sum::<u64>() >> 20,
        });
        apps.push((r, members, had_window));
    }
    if dry || apps.is_empty() {
        return Ok(out);
    }
    // recorded before anything closes: if we're stopped midway, Relaunch still knows
    remember(&out.closed);

    // 1. ask every process of every app to quit, as a sign-out would
    let mut tops: Vec<Option<act::H>> = Vec::with_capacity(apps.len());
    let mut rm: Vec<RmUniqueProcess> = Vec::new();
    for (r, members, _) in &apps {
        let p = t.procs[*r];
        tops.push(act::open(p.pid, p.create, SYNCHRONIZE | PROCESS_TERMINATE).ok());
        for &i in members {
            let q = t.procs[i];
            rm.push(RmUniqueProcess { pid: q.pid, start_low: q.create as u32, start_high: (q.create >> 32) as u32 });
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
    for (k, (r, members, _)) in apps.iter().enumerate() {
        let gone = tops[k].as_ref().is_none_or(|h| unsafe { WaitForSingleObject(h.0, 0) } == 0);
        if !gone && members.iter().any(|&i| act::has_window(&wins_after, t.procs[i].pid)) {
            kept[k] = true;
            out.left_open.push(String::from_utf16_lossy(t.name(*r)));
            continue;
        }
        // deepest first, so nothing respawns a child mid-close
        let mut order: Vec<(u32, usize)> = members
            .iter()
            .map(|&i| {
                let (mut k2, mut d) = (i, 0u32);
                while k2 != *r && d < 64 {
                    match c.parent(t, k2) {
                        Some(p) => {
                            k2 = p;
                            d += 1;
                        }
                        None => break,
                    }
                }
                (d, i)
            })
            .collect();
        order.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        for (_, i) in order {
            let p = t.procs[i];
            match act::open(p.pid, p.create, PROCESS_TERMINATE) {
                Ok(h) => {
                    if unsafe { TerminateProcess(h.0, 1) } == 0 && i == *r {
                        out.failed.push(String::from_utf16_lossy(t.name(i)));
                    }
                }
                Err(OpenErr::Gone) => {}
                Err(_) if i == *r => out.failed.push(String::from_utf16_lossy(t.name(i))),
                Err(_) => {}
            }
        }
    }
    let mut k = 0;
    out.closed.retain(|_| {
        let keep = !kept[k];
        k += 1;
        keep
    });
    // what stayed open isn't closed: Relaunch must not start a second copy
    if !out.left_open.is_empty() {
        let mut all = recall();
        all.retain(|x| !out.left_open.iter().any(|n| n.eq_ignore_ascii_case(&x.name)) || out.closed.iter().any(|c| c.exe.eq_ignore_ascii_case(&x.exe)));
        write_all(&all);
    }

    std::thread::sleep(Duration::from_millis(1500));
    let (ram1, _) = act::mem();
    out.freed_ram = ram1 - ram0;
    out.freed_vram = match (vram0, vram_used()) {
        (Some(a), Some(b)) => a - b,
        _ => 0,
    };
    Ok(out)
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
}
