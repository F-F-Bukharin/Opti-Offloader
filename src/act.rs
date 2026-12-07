//! Real actions: kill (whole tree, children first), freeze, throttle, stop services;
//! the restore journal; and restore.
//!
//! Every process is opened by (pid, create time), so a reused pid is never touched.
//! Each change is written to the journal *before* it is made, so a crash can never
//! leave something frozen or throttled without a record to undo it.

use crate::gpu::{Luid, Vram};
use crate::rules::{Act, Classifier, Config, Mode, Via, eq_name};
use crate::sys::{Handle, Snapshot, Table, dos_path, wide};
use std::ffi::c_void;
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::Duration;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn TerminateProcess(h: Handle, code: u32) -> i32;
    fn GetProcessTimes(h: Handle, create: *mut i64, exit: *mut i64, kernel: *mut i64, user: *mut i64) -> i32;
    fn GetPriorityClass(h: Handle) -> u32;
    fn SetPriorityClass(h: Handle, class: u32) -> i32;
    fn GetProcessInformation(h: Handle, class: i32, info: *mut c_void, size: u32) -> i32;
    fn SetProcessInformation(h: Handle, class: i32, info: *const c_void, size: u32) -> i32;
    fn K32EmptyWorkingSet(h: Handle) -> i32;
    fn GlobalMemoryStatusEx(m: *mut MemStatus) -> i32;
    fn GetLastError() -> u32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
    fn CreateProcessW(
        app: *const u16, cmd: *mut u16, pa: *const c_void, ta: *const c_void, inherit: i32, flags: u32,
        env: *const c_void, cwd: *const u16, si: *const StartupInfoEx, pi: *mut ProcInfo,
    ) -> i32;
    fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
    fn UpdateProcThreadAttribute(
        list: *mut c_void, flags: u32, attr: usize, value: *const c_void, size: usize, prev: *mut c_void, ret: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(h: Handle, access: u32, token: *mut Handle) -> i32;
    fn OpenSCManagerW(machine: *const u16, db: *const u16, access: u32) -> Handle;
    fn OpenServiceW(scm: Handle, name: *const u16, access: u32) -> Handle;
    fn QueryServiceStatus(svc: Handle, st: *mut SvcStatus) -> i32;
    fn ControlService(svc: Handle, ctl: u32, st: *mut SvcStatus) -> i32;
    fn StartServiceW(svc: Handle, argc: u32, argv: *const *const u16) -> i32;
    fn CloseServiceHandle(h: Handle) -> i32;
}

#[link(name = "userenv")]
unsafe extern "system" {
    fn CreateEnvironmentBlock(env: *mut *mut c_void, token: Handle, inherit: i32) -> i32;
    fn DestroyEnvironmentBlock(env: *mut c_void) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSuspendProcess(h: Handle) -> i32;
    fn NtResumeProcess(h: Handle) -> i32;
    fn NtQueryInformationProcess(h: Handle, class: u32, buf: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

#[repr(C)]
struct MemStatus {
    len: u32,
    load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_pf: u64,
    avail_pf: u64,
    total_virt: u64,
    avail_virt: u64,
    avail_ext: u64,
}

#[repr(C)]
struct SvcStatus {
    ty: u32,
    state: u32,
    accepted: u32,
    exit: u32,
    svc_exit: u32,
    checkpoint: u32,
    wait_hint: u32,
}

/// STARTUPINFOEXW (x64).
#[repr(C)]
struct StartupInfoEx {
    cb: u32,
    reserved: *const u16,
    desktop: *const u16,
    title: *const u16,
    xywh_counts_fill_flags: [u32; 8],
    show: u16,
    cb2: u16,
    reserved2: *const u8,
    stdin: Handle,
    stdout: Handle,
    stderr: Handle,
    attrs: *mut c_void,
}
const _: () = assert!(size_of::<StartupInfoEx>() == 112);

#[repr(C)]
struct ProcInfo {
    process: Handle,
    thread: Handle,
    pid: u32,
    tid: u32,
}

#[repr(C)]
struct UStr {
    len: u16,
    max: u16,
    buf: *const u16,
}

#[repr(C)]
struct PowerThrottling {
    version: u32,
    control: u32,
    state: u32,
}

const PROCESS_TERMINATE: u32 = 0x0001;
const PROCESS_CREATE_PROCESS: u32 = 0x0080;
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_SET_INFORMATION: u32 = 0x0200;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const TOKEN_DUPLICATE: u32 = 0x0002;
const TOKEN_QUERY: u32 = 0x0008;
const NORMAL_PRIORITY_CLASS: u32 = 0x0020;
const IDLE_PRIORITY_CLASS: u32 = 0x0040;
const STILL_ACTIVE: u32 = 259;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
const PROCESS_MEMORY_PRIORITY: i32 = 0;
const PROCESS_POWER_THROTTLING: i32 = 4;
const MEMORY_PRIORITY_LOW: u32 = 2;
const MEMORY_PRIORITY_NORMAL: u32 = 5;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
const PROC_THREAD_ATTRIBUTE_PARENT_PROCESS: usize = 0x0002_0000;
const SC_MANAGER_CONNECT: u32 = 0x0001;
const SERVICE_QUERY_STATUS: u32 = 0x0004;
const SERVICE_START: u32 = 0x0010;
const SERVICE_STOP: u32 = 0x0020;
const SERVICE_CONTROL_STOP: u32 = 1;
const SERVICE_RUNNING: u32 = 4;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const STATUS_BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;
const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
const MB: i64 = 1 << 20;

/// Owned process or token handle.
pub(crate) struct H(pub(crate) Handle);
impl Drop for H {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Owned service-manager handle.
struct Sc(Handle);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

pub(crate) enum OpenErr {
    /// Exited, or the pid now belongs to another process.
    Gone,
    Denied,
    Other(u32),
}

impl OpenErr {
    pub(crate) fn text(&self) -> String {
        match self {
            OpenErr::Gone => "already closed".into(),
            OpenErr::Denied => "access denied (needs admin: one-time install not done yet)".into(),
            OpenErr::Other(e) => format!("error {e}"),
        }
    }
}

/// Opens a process only if it is still the one the snapshot saw (pid + create time).
pub(crate) fn open(pid: u32, create: i64, access: u32) -> Result<H, OpenErr> {
    let h = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h == 0 {
        return Err(match unsafe { GetLastError() } {
            ERROR_ACCESS_DENIED => OpenErr::Denied,
            87 => OpenErr::Gone, // ERROR_INVALID_PARAMETER: no such pid
            e => OpenErr::Other(e),
        });
    }
    let h = H(h);
    let (mut c, mut e, mut k, mut u) = (0i64, 0i64, 0i64, 0i64);
    if unsafe { GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u) } == 0 || c != create || e != 0 {
        return Err(OpenErr::Gone);
    }
    Ok(h)
}

/// The process's command line (NtQueryInformationProcess, ProcessCommandLineInformation).
pub(crate) fn cmdline(h: Handle) -> Option<String> {
    let mut buf = vec![0u64; 1024];
    for _ in 0..3 {
        let mut ret = 0u32;
        let st = unsafe { NtQueryInformationProcess(h, 60, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut ret) };
        if st == STATUS_INFO_LENGTH_MISMATCH || st == STATUS_BUFFER_OVERFLOW || st == STATUS_BUFFER_TOO_SMALL {
            buf.resize(ret as usize / 8 + 2, 0);
            continue;
        }
        if st < 0 {
            return None;
        }
        // SAFETY: on success buf starts with a UNICODE_STRING pointing into buf.
        let us: UStr = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
        if us.buf.is_null() {
            return None;
        }
        return Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(us.buf, us.len as usize / 2) }));
    }
    None
}

/// (available physical RAM, committed memory) in bytes.
pub fn mem() -> (i64, i64) {
    let mut m: MemStatus = unsafe { zeroed() };
    m.len = size_of::<MemStatus>() as u32;
    unsafe { GlobalMemoryStatusEx(&mut m) };
    (m.avail_phys as i64, (m.total_pf - m.avail_pf) as i64)
}

pub fn journal_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("Kill-Optimizer").join("journal.txt")
}

/// Append-only, one tab-separated entry per line, written before each change.
struct Journal(std::fs::File);

impl Journal {
    fn open() -> Result<Journal, String> {
        let p = journal_path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map(Journal)
            .map_err(|e| format!("{}: {e}", p.display()))
    }

    fn add(&mut self, fields: &[&str]) -> Result<(), String> {
        let line: Vec<String> = fields.iter().map(|f| f.replace(['\t', '\r', '\n'], " ")).collect();
        writeln!(self.0, "{}", line.join("\t")).map_err(|e| format!("journal write failed: {e}"))
    }
}

/// Efficiency mode for one process: EcoQoS, below-normal priority, low memory priority
/// (Windows trims its pages first), and its working set trimmed now when `trim`.
/// Returns the previous (priority class, memory priority) so it can be put back exactly.
pub(crate) fn throttle_pid(pid: u32, create: i64, trim: bool) -> Result<(u32, u32), OpenErr> {
    // the working-set trim needs PROCESS_SET_QUOTA: ask for it only then, so the plain
    // throttle never fails on a process that grants less
    let quota = if trim { PROCESS_SET_QUOTA } else { 0 };
    let h = open(pid, create, PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION | quota)?;
    let prio = unsafe { GetPriorityClass(h.0) };
    let mut memp = MEMORY_PRIORITY_NORMAL;
    unsafe { GetProcessInformation(h.0, PROCESS_MEMORY_PRIORITY, (&mut memp as *mut u32).cast(), 4) };
    let eco = PowerThrottling { version: 1, control: 1, state: 1 };
    let low = MEMORY_PRIORITY_LOW;
    // never raise a process the user or the app already set to idle
    // never idle priority from us: an idle-priority app that hooks the mouse or keyboard
    // starves under a game's load and lags every input event (researched)
    let lower = if prio == IDLE_PRIORITY_CLASS { IDLE_PRIORITY_CLASS } else { BELOW_NORMAL_PRIORITY_CLASS };
    let ok = unsafe {
        SetProcessInformation(h.0, PROCESS_POWER_THROTTLING, (&eco as *const PowerThrottling).cast(), 12) != 0
            && SetPriorityClass(h.0, lower) != 0
            && SetProcessInformation(h.0, PROCESS_MEMORY_PRIORITY, (&low as *const u32).cast(), 4) != 0
    };
    if !ok {
        return Err(OpenErr::Other(unsafe { GetLastError() }));
    }
    if trim {
        unsafe { K32EmptyWorkingSet(h.0) }; // best effort: pages go to standby, not lost
    }
    Ok((prio, memp))
}

/// Undoes `throttle_pid`: EcoQoS back to Windows' own choice, the saved priorities back.
pub(crate) fn unthrottle_pid(pid: u32, create: i64, prio: u32, memp: u32) -> Result<(), OpenErr> {
    let h = open(pid, create, PROCESS_SET_INFORMATION)?;
    let prio = if prio == 0 { NORMAL_PRIORITY_CLASS } else { prio };
    let auto = PowerThrottling { version: 1, control: 0, state: 0 };
    let ok = unsafe {
        SetProcessInformation(h.0, PROCESS_POWER_THROTTLING, (&auto as *const PowerThrottling).cast(), 12) != 0
            && SetPriorityClass(h.0, prio) != 0
            && SetProcessInformation(h.0, PROCESS_MEMORY_PRIORITY, (&memp as *const u32).cast(), 4) != 0
    };
    if ok { Ok(()) } else { Err(OpenErr::Other(unsafe { GetLastError() })) }
}

pub(crate) const HIGH_PRIORITY_CLASS: u32 = 0x0080;
const REALTIME_PRIORITY_CLASS: u32 = 0x0100;

/// Top priority for a game or AI process: High priority class, EcoQoS forced off, normal
/// memory priority. Never Realtime: without admin Windows silently makes it High anyway, and
/// a realtime game or LLM saturating the P-cores starves input, audio and the compositor.
/// Returns the previous (priority class, memory priority) for `unthrottle_pid`; None when the
/// process already runs at Realtime (left alone). If a step fails after an earlier one took
/// effect, the earlier ones are put back before the Err: the caller records only successes, so
/// nothing else would ever undo them.
pub(crate) fn boost_pid(pid: u32, create: i64) -> Result<Option<(u32, u32)>, OpenErr> {
    let h = open(pid, create, PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION)?;
    let prio = unsafe { GetPriorityClass(h.0) };
    if prio == REALTIME_PRIORITY_CLASS {
        return Ok(None);
    }
    let mut memp = MEMORY_PRIORITY_NORMAL;
    unsafe { GetProcessInformation(h.0, PROCESS_MEMORY_PRIORITY, (&mut memp as *mut u32).cast(), 4) };
    // EcoQoS as it is now; unreadable: Windows' own choice, like `unthrottle_pid`
    let mut eco = PowerThrottling { version: 1, control: 0, state: 0 };
    if unsafe { GetProcessInformation(h.0, PROCESS_POWER_THROTTLING, (&mut eco as *mut PowerThrottling).cast(), 12) } == 0 {
        eco = PowerThrottling { version: 1, control: 0, state: 0 };
    }
    eco.version = 1;
    let fast = PowerThrottling { version: 1, control: 1, state: 0 };
    let normal = MEMORY_PRIORITY_NORMAL;
    unsafe {
        if SetProcessInformation(h.0, PROCESS_POWER_THROTTLING, (&fast as *const PowerThrottling).cast(), 12) == 0 {
            return Err(OpenErr::Other(GetLastError())); // nothing changed yet
        }
        let undo_eco = || SetProcessInformation(h.0, PROCESS_POWER_THROTTLING, (&eco as *const PowerThrottling).cast(), 12);
        if SetPriorityClass(h.0, HIGH_PRIORITY_CLASS) == 0 {
            let e = GetLastError(); // read before the undo calls overwrite it
            undo_eco();
            return Err(OpenErr::Other(e));
        }
        if SetProcessInformation(h.0, PROCESS_MEMORY_PRIORITY, (&normal as *const u32).cast(), 4) == 0 {
            let e = GetLastError();
            SetPriorityClass(h.0, prio);
            undo_eco();
            return Err(OpenErr::Other(e));
        }
    }
    Ok(Some((prio, memp)))
}

/// The process's (priority class, memory priority), if it can be read.
pub(crate) fn priorities_of(pid: u32, create: i64) -> Option<(u32, u32)> {
    let h = open(pid, create, PROCESS_QUERY_INFORMATION).ok()?;
    let prio = unsafe { GetPriorityClass(h.0) };
    let mut memp = MEMORY_PRIORITY_NORMAL;
    unsafe { GetProcessInformation(h.0, PROCESS_MEMORY_PRIORITY, (&mut memp as *mut u32).cast(), 4) };
    (prio != 0).then_some((prio, memp))
}

#[derive(Default)]
struct Tally {
    killed: u32,
    frozen: u32,
    throttled: u32,
    stopped: u32,
    failed: Vec<String>,
}

#[inline]
fn lower16(c: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c }
}

fn starts_with_ci(s: &[u16], pre: &[u16]) -> bool {
    s.len() >= pre.len() && s.iter().zip(pre).all(|(&a, &b)| lower16(a) == lower16(b))
}

#[link(name = "user32")]
unsafe extern "system" {
    pub(crate) fn GetForegroundWindow() -> isize;
    fn GetShellWindow() -> isize;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn EnumWindows(cb: unsafe extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn GetWindow(hwnd: isize, cmd: u32) -> isize;
    fn PostMessageW(hwnd: isize, msg: u32, w: usize, l: isize) -> i32;
}

const GW_OWNER: u32 = 4;
const WM_CLOSE: u32 = 0x0010;
const WAIT_OBJECT_0: u32 = 0;

/// Pid owning a window (0 if none).
pub(crate) fn window_pid(w: isize) -> u32 {
    let mut pid = 0u32;
    if w != 0 {
        unsafe { GetWindowThreadProcessId(w, &mut pid) };
    }
    pid
}

/// Visible, unowned top-level windows as (owner pid, window), sorted by pid.
pub(crate) fn top_windows() -> Vec<(u32, isize)> {
    unsafe extern "system" fn add(w: isize, l: isize) -> i32 {
        // SAFETY: `l` is the &mut Vec passed to EnumWindows below, alive for the whole call.
        let v = unsafe { &mut *(l as *mut Vec<(u32, isize)>) };
        if unsafe { IsWindowVisible(w) != 0 && GetWindow(w, GW_OWNER) == 0 } {
            v.push((window_pid(w), w));
        }
        1
    }
    let mut v: Vec<(u32, isize)> = Vec::new();
    unsafe { EnumWindows(add, &mut v as *mut Vec<(u32, isize)> as isize) };
    v.sort_unstable();
    v
}

pub(crate) fn has_window(wins: &[(u32, isize)], pid: u32) -> bool {
    wins.binary_search_by_key(&pid, |e| e.0).is_ok()
}

/// A separate app inside a tree: the user has a rule for it that this mode doesn't kill
/// (e.g. Zen opened from a Discord link), or it is another program with its own window
/// (e.g. Notepad opened from a download).
fn separate_app(cfg: &Config, t: &Table, c: &Classifier, wins: &[(u32, isize)], r: usize, k: usize) -> bool {
    let name = t.name(k);
    // the app's own helpers share its exe name (Zen's tabs, Discord's renderers)
    if c.acts[k] == Act::Kill || name == t.name(r) {
        return false;
    }
    cfg.rule(name).is_some()
        || cfg.igpu.iter().any(|(x, _)| eq_name(name, x))
        || (name != t.name(r) && has_window(wins, t.procs[k].pid))
}

/// The folder of `r`'s image (NT path, with its trailing backslash).
fn app_dir(t: &Table, r: usize) -> Option<Vec<u16>> {
    let mut p = Vec::new();
    if !crate::sys::image_path(t.procs[r].pid, &mut p) {
        return None;
    }
    let cut = p.iter().rposition(|&ch| ch == b'\\' as u16)?;
    p.truncate(cut + 1);
    Some(p)
}

/// Depth of `i` below `r` if `i` belongs to `r`'s app: a descendant reached without
/// passing a protected process or a separate app. With `own` (the app's folder), also only
/// `r`'s exe name or images inside that folder, so restarting an app takes down only it.
fn in_app(
    cfg: &Config, t: &Table, c: &Classifier, wins: &[(u32, isize)], r: usize, i: usize, own: Option<&[u16]>,
    buf: &mut Vec<u16>,
) -> Option<u32> {
    let (mut k, mut depth) = (i, 0u32);
    while k != r {
        if depth == 64 || c.protected[k] || separate_app(cfg, t, c, wins, r, k) {
            return None;
        }
        k = c.parent(t, k)?;
        depth += 1;
    }
    if let Some(dir) = own {
        let same_exe = t.name(i) == t.name(r);
        if !same_exe && !(crate::sys::image_path(t.procs[i].pid, buf) && starts_with_ci(buf, dir)) {
            return None;
        }
    }
    Some(depth)
}

/// Terminates one process of the snapshot (if it is still that process). `quiet`: it may
/// already be exiting on its own (its app closed cleanly), so a refusal is not a failure.
fn kill_one(t: &Table, i: usize, out: &mut Tally, quiet: bool) {
    let p = t.procs[i];
    let name = || String::from_utf16_lossy(t.name(i));
    match open(p.pid, p.create, PROCESS_TERMINATE) {
        Ok(h) => {
            if unsafe { TerminateProcess(h.0, 1) } != 0 {
                out.killed += 1;
            } else if !quiet {
                out.failed.push(format!("kill {} ({}): error {}", name(), p.pid, unsafe { GetLastError() }));
            }
        }
        Err(OpenErr::Gone) => {}
        Err(_) if quiet => {}
        Err(e) => out.failed.push(format!("kill {} ({}): {}", name(), p.pid, e.text())),
    }
}

/// Kills `r` and every unprotected process of its app (see `in_app`).
/// - `restart: None` (a mode's kill): deepest first, so parents can't respawn children.
/// - `restart: Some(graceful)`: `r` is opened first, so nothing is touched unless it can be
///   killed. A graceful app with one window gets WM_CLOSE and up to 10 s to quit cleanly
///   (Firefox saves its session and doesn't count a crash); otherwise `r` is terminated
///   first (its helpers then can't be respawned) and the rest after. Returns true only once
///   `r` has really exited, so a single-instance app can be started again at once.
fn kill_tree(
    cfg: &Config, t: &Table, c: &Classifier, wins: &[(u32, isize)], r: usize, own: Option<&[u16]>,
    order: &mut Vec<(u32, usize)>, out: &mut Tally, restart: Option<bool>,
) -> bool {
    order.clear();
    let mut buf = Vec::new();
    for i in 0..t.procs.len() {
        if i != r && !c.protected[i] {
            if let Some(d) = in_app(cfg, t, c, wins, r, i, own, &mut buf) {
                order.push((d, i));
            }
        }
    }
    order.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let Some(graceful) = restart else {
        for &(_, i) in order.iter() {
            kill_one(t, i, out, false);
        }
        kill_one(t, r, out, false);
        return true;
    };
    let p = t.procs[r];
    let name = String::from_utf16_lossy(t.name(r));
    let h = match open(p.pid, p.create, PROCESS_TERMINATE | SYNCHRONIZE) {
        Ok(h) => h,
        Err(OpenErr::Gone) => {
            for &(_, i) in order.iter() {
                kill_one(t, i, out, true);
            }
            return true;
        }
        Err(e) => {
            out.failed.push(format!("restart {name}: {}", e.text()));
            return false;
        }
    };
    let mine: Vec<isize> = wins.iter().filter(|e| e.0 == p.pid).map(|e| e.1).collect();
    let closed = graceful
        && mine.len() == 1
        && unsafe { PostMessageW(mine[0], WM_CLOSE, 0, 0) } != 0
        && unsafe { WaitForSingleObject(h.0, 10_000) } == WAIT_OBJECT_0;
    if !closed && unsafe { TerminateProcess(h.0, 1) } == 0 {
        out.failed.push(format!("restart {name}: kill failed, error {}", unsafe { GetLastError() }));
        return false;
    }
    out.killed += 1;
    for &(_, i) in order.iter() {
        kill_one(t, i, out, closed);
    }
    if closed || unsafe { WaitForSingleObject(h.0, 5000) } == WAIT_OBJECT_0 {
        return true;
    }
    out.failed.push(format!("restart {name}: still exiting after 5 s; not started again"));
    false
}

/// Applies the classifier's decisions. Call only after restoring any previous session.
/// `base` is (available RAM, committed, discrete-GPU dedicated) from before the session
/// started changing things, so the printed effect includes any iGPU restarts.
pub fn apply(cfg: &Config, snap: &Snapshot, c: &Classifier, mode: Mode, base: (i64, i64, Option<i64>)) -> Result<(), String> {
    let t = &snap.t;
    let n = t.procs.len();
    let name = |i: usize| String::from_utf16_lossy(t.name(i));
    let (ram0, commit0, vram0) = base;
    let mut j = Journal::open()?;
    let mut out = Tally::default();

    // Kill: each root (a killed process whose parent is not killed) goes with its whole tree.
    let killed = |i: usize| c.acts[i] == Act::Kill;
    let mut order: Vec<(u32, usize)> = Vec::new();
    let wins = top_windows();
    for r in 0..n {
        if !killed(r) || c.parent(t, r).is_some_and(killed) {
            continue;
        }
        let p = t.procs[r];
        let norestart = cfg.rule(t.name(r)).is_some_and(|x| x.norestart);
        let exe = dos_path(p.pid).unwrap_or_default();
        let cmd = open(p.pid, p.create, 0).ok().and_then(|h| cmdline(h.0)).unwrap_or_default();
        let relaunch = if norestart || exe.is_empty() { "0" } else { "1" };
        j.add(&["K", &p.pid.to_string(), &p.create.to_string(), relaunch, &exe, &cmd])?;
        kill_tree(cfg, t, c, &wins, r, None, &mut order, &mut out, None);
    }

    for i in 0..n {
        let p = t.procs[i];
        match c.acts[i] {
            Act::Freeze => {
                match open(p.pid, p.create, PROCESS_SUSPEND_RESUME | PROCESS_SET_QUOTA | PROCESS_QUERY_INFORMATION) {
                    Ok(h) => {
                        j.add(&["F", &p.pid.to_string(), &p.create.to_string(), &name(i)])?;
                        let st = unsafe { NtSuspendProcess(h.0) };
                        if st < 0 {
                            out.failed.push(format!("freeze {} ({}): 0x{:08X}", name(i), p.pid, st as u32));
                            continue;
                        }
                        unsafe { K32EmptyWorkingSet(h.0) }; // best effort: pages go to standby, not lost
                        out.frozen += 1;
                    }
                    Err(OpenErr::Gone) => {}
                    Err(e) => out.failed.push(format!("freeze {} ({}): {}", name(i), p.pid, e.text())),
                }
            }
            Act::Throttle => {
                // journal first: read the current priorities, record them, then change
                let Some((prio, memp)) = priorities_of(p.pid, p.create) else {
                    continue; // gone or unreadable: nothing to change
                };
                j.add(&["T", &p.pid.to_string(), &p.create.to_string(), &prio.to_string(), &memp.to_string(), &name(i)])?;
                match throttle_pid(p.pid, p.create, false) {
                    Ok(_) => out.throttled += 1,
                    Err(OpenErr::Gone) => {}
                    Err(e) => out.failed.push(format!("throttle {} ({}): {}", name(i), p.pid, e.text())),
                }
            }
            _ => {}
        }
    }

    let services: Vec<&str> = cfg.services.iter().filter(|s| s.1[mode as usize]).map(|s| &*s.0).collect();
    if !services.is_empty() {
        let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
        if scm == 0 {
            out.failed.push(format!("services: cannot open the service manager (error {})", unsafe { GetLastError() }));
        } else {
            let scm = Sc(scm);
            for s in services {
                let w = wide(s);
                let svc = unsafe { OpenServiceW(scm.0, w.as_ptr(), SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS) };
                if svc == 0 {
                    let e = unsafe { GetLastError() };
                    let why = if e == ERROR_ACCESS_DENIED { OpenErr::Denied.text() } else { format!("error {e}") };
                    out.failed.push(format!("stop {s}: {why}"));
                    continue;
                }
                let svc = Sc(svc);
                let mut st: SvcStatus = unsafe { zeroed() };
                if unsafe { QueryServiceStatus(svc.0, &mut st) } != 0 && st.state == SERVICE_RUNNING {
                    j.add(&["S", s])?;
                    if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } != 0 {
                        out.stopped += 1;
                    } else {
                        out.failed.push(format!("stop {s}: error {}", unsafe { GetLastError() }));
                    }
                }
            }
        }
    }
    drop(j);

    // Measure the effect instead of trusting the estimate.
    std::thread::sleep(Duration::from_millis(1500));
    let (ram1, commit1) = mem();
    let vram1 = crate::gpu::read().ok().map(|v| v.adapter_used as i64);
    println!();
    println!(
        "applied ({}): killed {} processes, froze {}, throttled {}, stopped {} services",
        mode.label(), out.killed, out.frozen, out.throttled, out.stopped
    );
    for f in &out.failed {
        println!("  failed: {f}");
    }
    let vram = match (vram0, vram1) {
        (Some(a), Some(b)) => format!(", GPU dedicated {:+} MB", (b - a) / MB),
        _ => String::new(),
    };
    println!(
        "measured after 1.5 s: available RAM {:+} MB, committed {:+} MB{vram}",
        (ram1 - ram0) / MB,
        (commit1 - commit0) / MB
    );
    println!("journal {} (undo with: kill-optimizer restore)", journal_path().display());
    Ok(())
}

/// A running [igpu] app (its top process) and what its own processes hold per GPU.
pub struct Move {
    pub root: usize,
    pub procs: u32,
    pub dgpu: u64,
    pub igpu: u64,
    pub via: Via,
    /// Why it is left alone, if it is.
    pub skip: Option<&'static str>,
}

/// Below this on the discrete GPU an app is not worth a restart.
pub const MIN_DGPU: u64 = 16 << 20;

/// An app counts as on the iGPU once it holds more there than on the discrete GPU (a moved
/// app keeps ~20-30 MB of presentation surfaces on the GPU that drives the monitor), or
/// holds too little on the discrete GPU to matter.
pub fn moved(dgpu: u64, igpu: u64) -> bool {
    dgpu < MIN_DGPU || igpu > dgpu
}

/// The [igpu] apps running now, with their own processes' dedicated VRAM on each GPU and
/// whether a restart onto the iGPU applies.
pub fn igpu_moves(cfg: &Config, t: &Table, c: &Classifier, v: &Vram, luid: Luid) -> Vec<Move> {
    let n = t.procs.len();
    let fg = window_pid(unsafe { GetForegroundWindow() });
    let wins = top_windows();
    let sw = luid_switch(luid);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    for r in 0..n {
        let name = t.name(r);
        let Some(&(_, via)) = cfg.igpu.iter().find(|(x, _)| eq_name(name, x)) else { continue };
        // only the app's top process: its helpers share its exe name
        if c.parent(t, r).is_some_and(|p| t.name(p) == name) {
            continue;
        }
        let own = app_dir(t, r);
        let (mut procs, mut dgpu, mut igpu, mut focused) = (0u32, 0u64, 0u64, false);
        for i in 0..n {
            if in_app(cfg, t, c, &wins, r, i, own.as_deref(), &mut buf).is_some() {
                let pid = t.procs[i].pid;
                procs += 1;
                dgpu += v.of(pid);
                igpu += v.off(pid);
                focused |= pid == fg;
            }
        }
        let p = t.procs[r];
        let skip = if c.protected[r] {
            Some("protected in this session")
        } else if c.acts[r] == Act::Kill {
            Some("killed by this mode")
        } else if moved(dgpu, igpu) {
            Some(if igpu > 0 { "already on the iGPU" } else { "not using a GPU" })
        } else if own.is_none() {
            Some("its folder is unknown, so its own processes can't be told apart")
        } else if via == Via::Switch
            && open(p.pid, p.create, 0).ok().and_then(|h| cmdline(h.0)).is_some_and(|cl| cl.contains(&sw))
        {
            Some("ignores the adapter switch (already started with it)")
        } else if dos_path(p.pid).is_some_and(|x| crate::offload::in_call(&x)) {
            Some("in a call (microphone or camera in use)")
        } else if focused {
            Some("in use (it has the foreground window)")
        } else {
            None
        };
        out.push(Move { root: r, procs, dgpu, igpu, via, skip });
    }
    out
}

const LUID_SWITCH: &str = "--use-adapter-luid=";

/// `s` without any --use-adapter-luid switch (e.g. one from a previous boot), whitespace normalized.
fn strip_luid(s: &str) -> String {
    s.split_whitespace().filter(|a| !a.starts_with(LUID_SWITCH)).collect::<Vec<_>>().join(" ")
}

fn luid_switch(luid: Luid) -> String {
    format!("{LUID_SWITCH}{},{}", luid.0, luid.1)
}

/// Splits a Windows command line into raw arguments, quotes kept.
fn tokens(cmd: &str) -> Vec<&str> {
    let b = cmd.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        let mut quoted = false;
        while i < b.len() && (quoted || !b[i].is_ascii_whitespace()) {
            quoted ^= b[i] == b'"';
            i += 1;
        }
        if i > start {
            out.push(&cmd[start..i]);
        }
    }
    out
}

/// The command line to restart an app with: the exe, then `extra` right after it (Chromium
/// stops reading switches at "--"), then the original arguments minus one-shot ones:
/// everything from "--" on, URLs ("scheme://..."), Firefox's -osint and -url <link>, and any
/// old --use-adapter-luid. So a restart never reopens the link the app was started with.
pub(crate) fn restart_line(cmd: &str, exe: &str, extra: Option<&str>) -> String {
    let trimmed = cmd.trim_start();
    // An unquoted exe path can contain spaces, so match it by the known path first.
    let rest = if trimmed.len() >= exe.len() && trimmed[..exe.len()].eq_ignore_ascii_case(exe) {
        &trimmed[exe.len()..]
    } else {
        tokens(trimmed).first().map_or("", |a0| &trimmed[a0.len()..])
    };
    let mut out = format!("\"{exe}\"");
    if let Some(x) = extra {
        out.push(' ');
        out.push_str(x);
    }
    let mut it = tokens(rest).into_iter();
    while let Some(a) = it.next() {
        let bare = a.trim_matches('"');
        if bare == "--" {
            break;
        }
        if bare.eq_ignore_ascii_case("-url") || bare.eq_ignore_ascii_case("--url") {
            it.next();
            continue;
        }
        if bare.eq_ignore_ascii_case("-osint") || bare.contains("://") || bare.starts_with(LUID_SWITCH) {
            continue;
        }
        out.push(' ');
        out.push_str(a);
    }
    out
}

/// A copy of a Windows environment block (NAME=VALUE\0 ... \0\0) with `name` set to `value`,
/// appended to any value it already had. Entries stay sorted by name, as Windows expects.
fn env_with(block: &[u16], name: &str, value: &str) -> Vec<u16> {
    let key: Vec<u16> = format!("{name}=").encode_utf16().collect();
    let mut entries: Vec<&[u16]> = block.split(|&ch| ch == 0).take_while(|e| !e.is_empty()).collect();
    let mut old = String::new();
    entries.retain(|e| {
        let hit = starts_with_ci(e, &key);
        if hit {
            old = String::from_utf16_lossy(&e[key.len()..]);
        }
        !hit
    });
    let kept = strip_luid(&old);
    let val = if kept.is_empty() { value.to_string() } else { format!("{kept} {value}") };
    let mine: Vec<u16> = format!("{name}={val}").encode_utf16().collect();
    let upper = |e: &[u16]| -> Vec<u16> {
        let end = e.iter().skip(1).position(|&ch| ch == b'=' as u16).map_or(e.len(), |p| p + 1);
        e[..end].iter().map(|&ch| if (b'a' as u16..=b'z' as u16).contains(&ch) { ch - 32 } else { ch }).collect()
    };
    let me = upper(&mine);
    let at = entries.iter().position(|e| e.first() != Some(&(b'=' as u16)) && upper(e) > me).unwrap_or(entries.len());
    entries.insert(at, &mine);
    let mut out = Vec::with_capacity(block.len() + mine.len() + 2);
    for e in entries {
        out.extend_from_slice(e);
        out.push(0);
    }
    out.push(0);
    out
}

/// Restarts each movable app on the iGPU: journal "I", close or kill the app's own
/// processes, wait for it to exit, start it again pointed at the iGPU, then journal "i"
/// (done) so `restore` won't start it again if you close it later. Returns the exe names.
pub fn igpu_restart(
    cfg: &Config, snap: &Snapshot, c: &Classifier, moves: &[Move], luid: Luid, report: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let t = &snap.t;
    let wins = top_windows();
    let sw = luid_switch(luid);
    let mut j = Journal::open()?;
    let mut out = Tally::default();
    let mut order = Vec::new();
    let mut done = Vec::new();
    for m in moves.iter().filter(|m| m.skip.is_none()) {
        let p = t.procs[m.root];
        let name = String::from_utf16_lossy(t.name(m.root));
        let (Some(exe), Some(own)) = (dos_path(p.pid), app_dir(t, m.root)) else {
            out.failed.push(format!("restart {name}: path unknown"));
            continue;
        };
        let cmd = match open(p.pid, p.create, 0) {
            Ok(h) => cmdline(h.0).unwrap_or_default(),
            Err(OpenErr::Gone) => continue,
            Err(e) => {
                out.failed.push(format!("restart {name}: {}", e.text()));
                continue;
            }
        };
        // Non-Chromium apps move through the Windows preference instead.
        if m.via == Via::Plain {
            match crate::offload::ensure(&exe) {
                Ok(crate::offload::Ensured::Set) => {
                    // the same trail discover keeps, so the preference can be undone
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(journal_path().with_file_name("agent-igpu.txt"))
                        .and_then(|mut f| writeln!(f, "{exe}"));
                }
                Ok(crate::offload::Ensured::Already) => {}
                Ok(crate::offload::Ensured::UserChoice) => {
                    out.failed.push(format!("restart {name}: you chose another GPU for it in Windows settings; left alone"));
                    continue;
                }
                Err(e) => {
                    out.failed.push(format!("restart {name}: {e}"));
                    continue;
                }
            }
        }
        let line = restart_line(&cmd, &exe, (m.via == Via::Switch).then_some(sw.as_str()));
        let env = (m.via == Via::QtEnv).then_some(("QTWEBENGINE_CHROMIUM_FLAGS", sw.as_str()));
        let (pid, create) = (p.pid.to_string(), p.create.to_string());
        j.add(&["I", &pid, &create, "1", &exe, &line])?;
        if !kill_tree(cfg, t, c, &wins, m.root, Some(&own), &mut order, &mut out, Some(m.via == Via::Plain)) {
            continue; // not gone: starting it again would only hand off to the old instance
        }
        match launch(&exe, &line, snap, env) {
            Ok(new) => {
                j.add(&["i", &pid, &create])?;
                report.push(format!("iGPU      {name}: restarted as pid {new} (held {} MB on the discrete GPU)", m.dgpu >> 20));
                done.push(name);
            }
            Err(e) => out.failed.push(format!("restart {name}: {e} (restore starts it again)")),
        }
    }
    for f in &out.failed {
        report.push(format!("  failed: {f}"));
    }
    Ok(done)
}

fn num<T: std::str::FromStr>(f: &[&str], i: usize) -> Result<T, String> {
    f.get(i).and_then(|s| s.parse().ok()).ok_or_else(|| format!("bad journal line: {}", f.join(" ")))
}

fn resume(f: &[&str]) -> Result<String, String> {
    let (pid, create, name) = (num(f, 1)?, num(f, 2)?, f.get(3).copied().unwrap_or("?"));
    match open(pid, create, PROCESS_SUSPEND_RESUME) {
        Ok(h) => {
            let st = unsafe { NtResumeProcess(h.0) };
            if st < 0 { Err(format!("resume {name}: 0x{:08X}", st as u32)) } else { Ok(format!("resumed   {name}")) }
        }
        Err(OpenErr::Gone) => Ok(format!("gone      {name} (closed while frozen)")),
        Err(e) => Err(format!("resume {name}: {}", e.text())),
    }
}

fn unthrottle(f: &[&str]) -> Result<String, String> {
    let (pid, create, prio, memp): (u32, i64, u32, u32) = (num(f, 1)?, num(f, 2)?, num(f, 3)?, num(f, 4)?);
    let name = f.get(5).copied().unwrap_or("?");
    match unthrottle_pid(pid, create, prio, memp) {
        Ok(()) => Ok(format!("restored  {name}")),
        Err(OpenErr::Gone) => Ok(format!("gone      {name} (closed while throttled)")),
        Err(e) => Err(format!("unthrottle {name}: {}", e.text())),
    }
}

fn relaunch(f: &[&str], snap: &Snapshot) -> Result<String, String> {
    let exe = f.get(4).copied().unwrap_or("");
    let file = exe.rsplit('\\').next().unwrap_or(exe);
    if f.get(3) != Some(&"1") {
        return Ok(format!("left shut {}", if file.is_empty() { "(unknown app)" } else { file }));
    }
    let lower = file.to_ascii_lowercase();
    if (0..snap.t.procs.len()).any(|i| eq_name(snap.t.name(i), &lower)) {
        return Ok(format!("running   {file} (already back)"));
    }
    let cmd = f.get(5).copied().unwrap_or("");
    // An "I" line whose restart failed: start it plainly (its LUID may be from another boot).
    let cmd = if f[0] == "I" { restart_line(cmd, exe, None) } else { cmd.to_string() };
    launch(exe, &cmd, snap, None).map(|pid| format!("started   {file} (pid {pid})"))
}

/// Starts an app as the desktop user: explorer.exe is the parent, so the new process gets
/// the shell's token and environment, never ours (which may be elevated later). `set` adds
/// one variable to that environment.
pub(crate) fn launch(exe: &str, cmd: &str, snap: &Snapshot, set: Option<(&str, &str)>) -> Result<u32, String> {
    spawn(exe, cmd, snap, set, None, false)
}

/// Like `launch`, then waits up to `ms` for the child and returns its exit code.
pub(crate) fn launch_wait(exe: &str, cmd: &str, snap: &Snapshot, ms: u32) -> Result<u32, String> {
    let mut code = STILL_ACTIVE;
    // the point is to leave our process tree, so never fall back to a plain child
    spawn(exe, cmd, snap, None, Some((ms, &mut code)), true)?;
    if code == STILL_ACTIVE { Err(format!("{exe} still running after {} s", ms / 1000)) } else { Ok(code) }
}

fn spawn(
    exe: &str, cmd: &str, snap: &Snapshot, set: Option<(&str, &str)>, wait: Option<(u32, &mut u32)>,
    need_shell_parent: bool,
) -> Result<u32, String> {
    let app = wide(exe);
    let line = if cmd.is_empty() { format!("\"{exe}\"") } else { cmd.to_string() };
    let mut cmdw = wide(&line);
    let cwd = std::path::Path::new(exe).parent().map(|d| wide(&d.to_string_lossy()));

    // The desktop's own shell process (not a folder window's explorer.exe or another session's).
    let shell_pid = window_pid(unsafe { GetShellWindow() });
    let shell = (0..snap.t.procs.len())
        .find(|&i| snap.t.procs[i].pid == shell_pid)
        .or_else(|| (0..snap.t.procs.len()).find(|&i| eq_name(snap.t.name(i), "explorer.exe")))
        .map(|i| snap.t.procs[i]);
    let parent = shell.and_then(|p| open(p.pid, p.create, PROCESS_CREATE_PROCESS).ok());
    let parent_handle: Handle = parent.as_ref().map_or(0, |h| h.0);
    if need_shell_parent && parent_handle == 0 {
        return Err("the desktop shell (explorer.exe) can't be opened as parent".into());
    }

    let mut env: *mut c_void = null_mut();
    if parent_handle != 0 {
        let mut tok: Handle = 0;
        if unsafe { OpenProcessToken(parent_handle, TOKEN_QUERY | TOKEN_DUPLICATE, &mut tok) } != 0 {
            let tok = H(tok);
            unsafe { CreateEnvironmentBlock(&mut env, tok.0, 0) };
        }
    }

    let mut si: StartupInfoEx = unsafe { zeroed() };
    si.cb = size_of::<StartupInfoEx>() as u32;
    let mut attrs: Vec<u64> = Vec::new();
    if parent_handle != 0 {
        let mut size = 0usize;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        attrs.resize(size / 8 + 1, 0);
        let list: *mut c_void = attrs.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } != 0 {
            let set = unsafe {
                UpdateProcThreadAttribute(
                    list, 0, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, (&parent_handle as *const Handle).cast(),
                    size_of::<Handle>(), null_mut(), null_mut(),
                )
            };
            if set != 0 {
                si.attrs = list;
            } else {
                unsafe { DeleteProcThreadAttributeList(list) };
            }
        }
    }

    // The shell's block with one variable added, if asked; kept alive across CreateProcessW.
    let merged: Option<Vec<u16>> = match (set, env.is_null()) {
        (Some((name, value)), false) => {
            // SAFETY: CreateEnvironmentBlock returns NAME=VALUE\0...\0\0; scan to the double NUL.
            let mut len = 0;
            while unsafe { *(env as *const u16).add(len) != 0 || *(env as *const u16).add(len + 1) != 0 } {
                len += 1;
            }
            Some(env_with(unsafe { std::slice::from_raw_parts(env as *const u16, len + 2) }, name, value))
        }
        (Some(_), true) => {
            if !env.is_null() {
                unsafe { DestroyEnvironmentBlock(env) };
            }
            if !attrs.is_empty() && !si.attrs.is_null() {
                unsafe { DeleteProcThreadAttributeList(si.attrs) };
            }
            return Err(format!("start {exe}: no shell environment to add the iGPU setting to"));
        }
        _ => None,
    };
    let block: *const c_void = merged.as_ref().map_or(env as *const c_void, |m| m.as_ptr().cast());
    let mut flags = EXTENDED_STARTUPINFO_PRESENT;
    if !block.is_null() {
        flags |= CREATE_UNICODE_ENVIRONMENT;
    }
    let mut pi: ProcInfo = unsafe { zeroed() };
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(), cmdw.as_mut_ptr(), null(), null(), 0, flags, block,
            cwd.as_ref().map_or(null(), |c| c.as_ptr()), &si, &mut pi,
        )
    };
    let err = unsafe { GetLastError() };
    if !si.attrs.is_null() {
        unsafe { DeleteProcThreadAttributeList(si.attrs) };
    }
    if !env.is_null() {
        unsafe { DestroyEnvironmentBlock(env) };
    }
    if ok == 0 {
        return Err(format!("start {exe}: error {err}"));
    }
    if let Some((ms, code)) = wait {
        unsafe {
            WaitForSingleObject(pi.process, ms);
            GetExitCodeProcess(pi.process, code);
        }
    }
    unsafe {
        CloseHandle(pi.thread);
        CloseHandle(pi.process);
    }
    Ok(pi.pid)
}

fn start_service(f: &[&str]) -> Result<String, String> {
    let s = f.get(1).copied().unwrap_or("");
    let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
    if scm == 0 {
        return Err(format!("start {s}: cannot open the service manager (error {})", unsafe { GetLastError() }));
    }
    let scm = Sc(scm);
    let w = wide(s);
    let svc = unsafe { OpenServiceW(scm.0, w.as_ptr(), SERVICE_START) };
    if svc == 0 {
        return Err(format!("start {s}: error {}", unsafe { GetLastError() }));
    }
    let svc = Sc(svc);
    if unsafe { StartServiceW(svc.0, 0, null()) } != 0 {
        return Ok(format!("started   service {s}"));
    }
    match unsafe { GetLastError() } {
        ERROR_SERVICE_ALREADY_RUNNING => Ok(format!("running   service {s}")),
        e => Err(format!("start {s}: error {e}")),
    }
}

/// Undoes the journal: resume frozen, unthrottle, relaunch killed apps, start services.
/// Entries that fail stay in the journal for the next attempt.
pub fn restore() -> Result<(), String> {
    let path = journal_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("nothing to restore");
            return Ok(());
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut snap = Snapshot::new();
    snap.refresh()?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut keep: Vec<&str> = Vec::new();
    // "I" lines whose restart on the iGPU completed ("i" pid create): nothing to undo.
    let done: Vec<&str> = lines.iter().filter_map(|l| l.strip_prefix("i\t")).collect();
    // Frozen apps first: they are the ones that hurt if left behind.
    for kind in ["F", "T", "K", "I", "S"] {
        for line in lines.iter().filter(|l| l.split('\t').next() == Some(kind)) {
            let f: Vec<&str> = line.split('\t').collect();
            if kind == "I" && f.len() > 2 && done.iter().any(|d| *d == format!("{}\t{}", f[1], f[2])) {
                continue;
            }
            let r = match kind {
                "F" => resume(&f),
                "T" => unthrottle(&f),
                "K" | "I" => relaunch(&f, &snap),
                _ => start_service(&f),
            };
            match r {
                Ok(msg) => println!("{msg}"),
                Err(e) => {
                    println!("failed    {e}");
                    keep.push(line);
                }
            }
        }
    }
    if keep.is_empty() {
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("restore complete");
    } else {
        let mut body = keep.join("\n");
        body.push('\n');
        std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("{} entries kept in {} for the next restore", keep.len(), path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{env_with, restart_line};

    const EXE: &str = r"C:\App\app.exe";
    const SW: Option<&str> = Some("--use-adapter-luid=0,91401");

    #[test]
    fn switch_goes_right_after_the_exe() {
        assert_eq!(restart_line("", EXE, SW), r#""C:\App\app.exe" --use-adapter-luid=0,91401"#);
        assert_eq!(
            restart_line(r#""C:\App\app.exe" --minimized"#, EXE, SW),
            r#""C:\App\app.exe" --use-adapter-luid=0,91401 --minimized"#
        );
        // an old switch from a previous boot is replaced, not duplicated
        assert_eq!(
            restart_line(r#""C:\App\app.exe" --use-adapter-luid=0,1234 --minimized"#, EXE, Some("--use-adapter-luid=1,7")),
            r#""C:\App\app.exe" --use-adapter-luid=1,7 --minimized"#
        );
        // unquoted exe path with spaces
        assert_eq!(
            restart_line(r"C:\Program Files\Zen Browser\zen.exe", r"C:\Program Files\Zen Browser\zen.exe", None),
            r#""C:\Program Files\Zen Browser\zen.exe""#
        );
    }

    #[test]
    fn one_shot_arguments_are_dropped() {
        // Chromium stops reading switches at "--"; protocol links must not reopen on restart
        assert_eq!(restart_line(r#""C:\App\app.exe" --url -- "discord://x/y""#, EXE, SW), r#""C:\App\app.exe" --use-adapter-luid=0,91401"#);
        assert_eq!(restart_line(r#""C:\App\app.exe" "curseforge://install?a=1""#, EXE, None), r#""C:\App\app.exe""#);
        assert_eq!(
            restart_line(r#""C:\App\app.exe" -osint -url "https://example.com/a b" -private"#, EXE, None),
            r#""C:\App\app.exe" -private"#
        );
        // quoted arguments keep their inner spaces
        assert_eq!(restart_line(r#""C:\App\app.exe" --dir "C:\a  b""#, EXE, None), r#""C:\App\app.exe" --dir "C:\a  b""#);
    }

    fn block(vars: &[&str]) -> Vec<u16> {
        let mut b: Vec<u16> = Vec::new();
        for v in vars {
            b.extend(v.encode_utf16());
            b.push(0);
        }
        b.push(0);
        b
    }

    #[test]
    fn env_var_is_added_sorted_and_merged() {
        let got = env_with(&block(&["=C:=C:\\", "PATH=x", "TEMP=t"]), "QTWEBENGINE_CHROMIUM_FLAGS", "--use-adapter-luid=0,5");
        assert_eq!(got, block(&["=C:=C:\\", "PATH=x", "QTWEBENGINE_CHROMIUM_FLAGS=--use-adapter-luid=0,5", "TEMP=t"]));
        // an existing value keeps its flags; an old LUID is replaced
        let got = env_with(
            &block(&["QTWEBENGINE_CHROMIUM_FLAGS=--foo --use-adapter-luid=0,1"]),
            "QTWEBENGINE_CHROMIUM_FLAGS",
            "--use-adapter-luid=0,5",
        );
        assert_eq!(got, block(&["QTWEBENGINE_CHROMIUM_FLAGS=--foo --use-adapter-luid=0,5"]));
    }
}
