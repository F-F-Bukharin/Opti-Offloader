//! AI Workload stops the background services in [ai-services], except the `if game ...` ones
//! (anti-cheat) while a game is running. Aggressive stops each one
//! unless its condition holds right now (`if xbox GamingServices`: kept while an Xbox/Store
//! game runs), so a service lives only while the game in front of you uses it; the agent runs
//! the task again whenever a game starts or exits. Any other mode starts them again. Stopping a
//! service needs admin, and the agent isn't elevated, so the work runs in one scheduled task
//! registered once as admin (`kill-optimizer ai-services install`) with highest privileges;
//! the agent only runs it (`schtasks /run`, no UAC prompt). The agent tells the task which mode
//! is live through ai-services-mode.txt (`set_live_mode`): settings.txt can't say, because it
//! keeps the mode from before AI Workload.
//! What was stopped is written to ai-services.txt before each stop, so a crash or reboot can't
//! lose it.

use crate::prefs::{Mode, Prefs};
use crate::rules::Config;
use crate::sys::{Snapshot, wide};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};

type Handle = isize;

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

/// ENUM_SERVICE_STATUSW: the names point into the same buffer, after the array.
#[repr(C)]
struct EnumSvc {
    name: *const u16,
    #[allow(dead_code)] // part of the layout; only the name is read
    display: *const u16,
    #[allow(dead_code)]
    st: SvcStatus,
}
const _: () = assert!(std::mem::size_of::<SvcStatus>() == 28);
const _: () = assert!(std::mem::offset_of!(EnumSvc, st) == 2 * std::mem::size_of::<usize>());

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenSCManagerW(machine: *const u16, db: *const u16, access: u32) -> Handle;
    fn OpenServiceW(scm: Handle, name: *const u16, access: u32) -> Handle;
    fn QueryServiceStatus(svc: Handle, st: *mut SvcStatus) -> i32;
    fn ControlService(svc: Handle, ctl: u32, st: *mut SvcStatus) -> i32;
    fn StartServiceW(svc: Handle, argc: u32, argv: *const *const u16) -> i32;
    fn EnumDependentServicesW(
        svc: Handle, state: u32, out: *mut EnumSvc, size: u32, needed: *mut u32, returned: *mut u32,
    ) -> i32;
    fn CloseServiceHandle(h: Handle) -> i32;
    fn RegOpenKeyExW(key: isize, sub: *const u16, options: u32, sam: u32, out: *mut isize) -> i32;
    fn RegEnumKeyExW(
        key: isize, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, class: *mut u16,
        class_len: *mut u32, last_write: *mut i64,
    ) -> i32;
    fn RegCloseKey(key: isize) -> i32;
}

#[link(name = "xinput")] // xinput.lib imports xinput1_4.dll
unsafe extern "system" {
    fn XInputGetState(user: u32, state: *mut [u8; 16]) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> isize;
    fn CloseHandle(h: isize) -> i32;
    fn TerminateProcess(h: isize, code: u32) -> i32;
}

const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
const KEY_READ: u32 = 0x20019;
const SC_MANAGER_CONNECT: u32 = 0x0001;
const SERVICE_QUERY_STATUS: u32 = 0x0004;
const SERVICE_ENUMERATE_DEPENDENTS: u32 = 0x0008;
const SERVICE_START: u32 = 0x0010;
const SERVICE_STOP: u32 = 0x0020;
const SERVICE_CONTROL_STOP: u32 = 1;
const SERVICE_ACTIVE: u32 = 1;
const SERVICE_STATE_ALL: u32 = 3;
/// SERVICE_WIN32_OWN_PROCESS | SERVICE_WIN32_SHARE_PROCESS; the rest are drivers.
const SERVICE_WIN32: u32 = 0x30;
const SERVICE_STOPPED: u32 = 1;
const SERVICE_START_PENDING: u32 = 2;
const SERVICE_STOP_PENDING: u32 = 3;
const SERVICE_RUNNING: u32 = 4;
const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
const ERROR_SERVICE_DISABLED: u32 = 1058;
const ERROR_MORE_DATA: u32 = 234;
const SYNCHRONIZE: u32 = 0x0010_0000;
const ERROR_SERVICE_ALREADY_RUNNING: u32 = 1056;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const TASK_SYNC: &str = "Opti-Loader AI services";

struct Sc(Handle);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn state_file() -> PathBuf {
    crate::act::journal_path().with_file_name("ai-services.txt")
}

fn mode_file() -> PathBuf {
    state_file().with_file_name("ai-services-mode.txt")
}

/// True while services stopped by AI Workload haven't been started again.
pub fn pending() -> bool {
    state_file().exists()
}

/// The services recorded as stopped. A missing file is an empty record; a file that exists but
/// can't be read is an error, so nobody overwrites it (and forgets what it says).
fn read_record() -> Result<Vec<String>, String> {
    match std::fs::read(state_file()) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", state_file().display())),
    }
}

/// Replaces the record (no names: deletes it). Written aside and renamed, so a crash leaves
/// the old record whole.
fn write_record(list: &[String]) -> Result<(), String> {
    let p = state_file();
    if list.is_empty() {
        return match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", p.display())),
            _ => Ok(()),
        };
    }
    write_aside(&p, &(list.join("\n") + "\n"))
}

fn write_aside(p: &std::path::Path, text: &str) -> Result<(), String> {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
}

/// Records `name` before it is stopped. Ok(true): newly added.
fn note(stopped: &mut Vec<String>, name: &str) -> Result<bool, String> {
    if stopped.iter().any(|o| o.eq_ignore_ascii_case(name)) {
        return Ok(false);
    }
    stopped.push(name.to_string());
    match write_record(stopped) {
        Ok(()) => Ok(true),
        Err(e) => {
            stopped.pop();
            Err(e)
        }
    }
}

fn mode_key(m: Mode) -> &'static str {
    match m {
        Mode::Passive => "passive",
        Mode::Normal => "normal",
        Mode::Aggressive => "aggressive",
        Mode::Ai => "ai",
    }
}

fn parse_mode(s: &str) -> Option<Mode> {
    [Mode::Passive, Mode::Normal, Mode::Aggressive, Mode::Ai].into_iter().find(|&m| mode_key(m) == s.trim())
}

/// The agent calls this each time the mode it is running changes (and once at start): the task
/// reads it, because settings.txt keeps the mode from before AI Workload while it is on.
pub fn set_live_mode(mode: Mode) -> Result<(), String> {
    write_aside(&mode_file(), &format!("{}\n", mode_key(mode)))
}

/// The mode the agent is running. Without the file (or when it can't be read) the saved
/// mode is the best guess.
fn live_mode() -> Mode {
    std::fs::read_to_string(mode_file()).ok().and_then(|t| parse_mode(&t)).unwrap_or_else(|| Prefs::load().mode)
}

/// Every installed service name (HKLM\SYSTEM\CurrentControlSet\Services subkeys).
fn installed() -> Vec<String> {
    let mut out = Vec::new();
    let sub = wide(r"SYSTEM\CurrentControlSet\Services");
    let mut k = 0isize;
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub.as_ptr(), 0, KEY_READ, &mut k) } != 0 {
        return out;
    }
    let mut name = [0u16; 260];
    for i in 0.. {
        let mut len = name.len() as u32;
        let r = unsafe {
            RegEnumKeyExW(k, i, name.as_mut_ptr(), &mut len, std::ptr::null_mut(), std::ptr::null_mut(),
                std::ptr::null_mut(), std::ptr::null_mut())
        };
        if r != 0 {
            break;
        }
        out.push(String::from_utf16_lossy(&name[..len as usize]));
    }
    unsafe { RegCloseKey(k) };
    out
}

/// What the conditions look at, read when the task runs (as you, in your session).
pub struct Ctx {
    /// Image paths of the games running now, lowercase.
    games: Vec<String>,
    /// Every running exe name, lowercase.
    running: Vec<String>,
    /// An XInput controller is connected.
    controller: bool,
    /// A running process belongs to a Store/Xbox game package (see `store_game_running`).
    store_game: bool,
}

fn controller_connected() -> bool {
    (0..4).any(|i| {
        let mut st = [0u8; 16];
        unsafe { XInputGetState(i, &mut st) == 0 }
    })
}

/// Reads the games, processes and controllers now. Paths come from the kernel by pid, so no
/// game process (or its anti-cheat) is ever opened. Fails when the process list can't be read:
/// an empty look would say "no game running" and Aggressive would stop what the game needs.
pub fn context(cfg: &Config) -> Result<Ctx, String> {
    let mut snap = Snapshot::new();
    snap.refresh().map_err(|e| format!("process list: {e}"))?;
    let mut path = Vec::new();
    let det = crate::detect(cfg, &snap, &mut path);
    context_from(cfg, &snap, &det.games, &det.facts, &mut path)
}

/// `context` over a snapshot the caller already has: `games` are the indices of its game
/// processes (`Detected::games`), `facts` the path facts of its processes (`Detected::facts`,
/// empty when they weren't read: every path is then read here).
pub fn context_from(
    cfg: &Config, snap: &Snapshot, games: &[usize], facts: &[crate::tick::PathFacts], path: &mut Vec<u16>,
) -> Result<Ctx, String> {
    let mut c = Ctx { games: Vec::new(), running: Vec::new(), controller: controller_connected(), store_game: false };
    for &g in games {
        if crate::sys::image_path(snap.t.procs[g].pid, path) {
            c.games.push(String::from_utf16_lossy(path).to_ascii_lowercase());
        }
    }
    c.running = (0..snap.t.procs.len()).map(|i| String::from_utf16_lossy(snap.t.name(i)).to_ascii_lowercase()).collect();
    // only the `xbox` condition looks at it, and it walks every process
    if cfg.ai_services.iter().any(|(_, k)| k.as_deref().is_some_and(|k| k.split('|').any(|o| o == "xbox"))) {
        c.store_game = store_game_running(snap, facts, path);
    }
    Ok(c)
}

/// Store games live in Program Files\WindowsApps, which [game-paths] doesn't list, so detect()
/// misses them. Every GDK game package carries a MicrosoftGame.config (beside the exe or above
/// it); other Store apps don't. True when a running process's package has one. Paths come by
/// pid from the kernel (NT paths, no handle on the process); the file test goes through
/// \\?\GLOBALROOT, which opens an NT path as it is.
fn store_game_running(snap: &Snapshot, facts: &[crate::tick::PathFacts], path: &mut Vec<u16>) -> bool {
    const APPS: &str = r"\windowsapps\";
    let mut no: Vec<String> = Vec::new(); // packages already checked without one
    for (i, p) in snap.t.procs.iter().enumerate().filter(|(_, p)| p.pid > 4) {
        // the path facts already say it isn't under \windowsapps\: nothing to read or test
        if facts.get(i).is_some_and(|f| !f.packaged) {
            continue;
        }
        if !crate::sys::image_path(p.pid, path) {
            continue;
        }
        let exe = String::from_utf16_lossy(path).to_ascii_lowercase();
        let Some(at) = exe.find(APPS) else { continue };
        let from = at + APPS.len();
        // ...\windowsapps\<package>\...; the alias folder in your profile has files here instead
        let Some(len) = exe[from..].find('\\') else { continue };
        let pkg = &exe[..from + len];
        if no.iter().any(|n| n == pkg) {
            continue;
        }
        let mut dir = &exe[..exe.rfind('\\').unwrap_or(pkg.len())];
        loop {
            if std::fs::metadata(format!(r"\\?\GLOBALROOT{dir}\microsoftgame.config")).is_ok() {
                return true;
            }
            if dir.len() <= pkg.len() {
                break;
            }
            dir = &dir[..dir.rfind('\\').unwrap_or(pkg.len())];
        }
        no.push(pkg.to_string());
    }
    false
}

/// The tree each condition walks:
///   game          any game is running
///   xbox          a running game is a Microsoft Store / Xbox app (needs Gaming Services, Xbox sign-in)
///   controller    an Xbox-style controller is connected (needs the input services)
///   running:<exe> that exe is running (a service only its app uses)
///   a|b           either holds (`if xbox|controller XboxService`)
pub fn holds(cond: &str, c: &Ctx) -> bool {
    cond.split('|').any(|one| holds_one(one, c))
}

/// The Xbox app and the launcher a Game Pass game starts through: they need Gaming
/// Services before the game's own exe exists.
const XBOX_LAUNCH: [&str; 3] = ["gamelaunchhelper.exe", "xboxpcapp.exe", "xboxapp.exe"];

fn holds_one(cond: &str, c: &Ctx) -> bool {
    match cond {
        "game" => !c.games.is_empty(),
        "xbox" => {
            c.store_game
                || c.games.iter().any(|g| g.contains(r"\windowsapps\") || g.contains(r"\xboxgames\"))
                || c.running.iter().any(|r| XBOX_LAUNCH.contains(&r.as_str()))
        }
        "controller" => c.controller,
        _ => cond.strip_prefix("running:").is_some_and(|n| c.running.iter().any(|r| r.eq_ignore_ascii_case(n))),
    }
}

/// Which conditions hold now, one per conditional entry: the agent re-syncs when it changes.
pub fn signature(cfg: &Config, c: &Ctx) -> Vec<bool> {
    cfg.ai_services.iter().filter_map(|(_, cond)| cond.as_deref().map(|k| holds(k, c))).collect()
}

/// A note when the elevated copy in Program Files no longer matches the installed exe or
/// config.txt in `dir` (the task would act on the old list until `ai-services install`).
pub fn stale_copy(dir: &std::path::Path) -> Option<String> {
    let copy = secure_dir();
    if !copy.join("opti-loader.exe").exists() {
        return None;
    }
    let differs = |f: &str| std::fs::read(dir.join(f)).ok() != std::fs::read(copy.join(f)).ok();
    (differs("config.txt") || differs("opti-loader.exe")).then(|| {
        "AI services: the elevated copy is out of date (config or exe changed); run kill-optimizer ai-services install again".to_string()
    })
}

/// Which [ai-services] entries a stop takes.
#[derive(Clone, Copy)]
enum Plan<'a> {
    /// Every entry, conditions ignored (`ai-services stop`, and what start may restart).
    All,
    /// AI Workload: every entry, except one that needs a game (`if game ...`, `if
    /// game|running:x ...`: the anti-cheat services) while a game is running. AI Workload keeps
    /// running games alive; stopping their anti-cheat would get you kicked. Other conditions
    /// (xbox, controller, running:) don't spare anything here.
    Ai(&'a Ctx),
    /// Aggressive: the entries whose condition doesn't hold now.
    Aggressive(&'a Ctx),
}

/// Whether the plan leaves an entry with this condition running.
fn spared(plan: Plan, cond: Option<&str>) -> bool {
    match (plan, cond) {
        (Plan::Aggressive(c), Some(k)) => holds(k, c),
        (Plan::Ai(c), Some(k)) => !c.games.is_empty() && k.split('|').any(|one| one == "game"),
        _ => false,
    }
}

/// [ai-services] entries made concrete: `Name*` matches every service starting with Name.
fn targets(cfg: &Config, plan: Plan) -> Vec<String> {
    let all = if cfg.ai_services.iter().any(|s| s.0.ends_with('*')) { installed() } else { Vec::new() };
    let mut out: Vec<String> = Vec::new();
    for (s, cond) in &cfg.ai_services {
        if spared(plan, cond.as_deref()) {
            continue;
        }
        let found: Vec<String> = match s.strip_suffix('*') {
            // `*` or `Ab*` would take half the machine; the parser refuses it as well
            Some(p) if p.chars().count() < 3 => Vec::new(),
            Some(p) => {
                let p = p.to_ascii_lowercase();
                all.iter().filter(|n| n.to_ascii_lowercase().starts_with(&p)).cloned().collect()
            }
            None => vec![s.to_string()],
        };
        for f in found {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&f)) {
                out.push(f);
            }
        }
    }
    out
}

/// A NUL-terminated UTF-16 name the service manager wrote into a buffer.
fn wstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: p is a name inside the buffer EnumDependentServicesW filled, NUL-terminated
    let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

/// Names of the services that depend on `svc` (opened with SERVICE_ENUMERATE_DEPENDENTS), in
/// the order they must be stopped. `state`: SERVICE_ACTIVE or SERVICE_STATE_ALL.
fn dependents(svc: Handle, state: u32) -> Result<Vec<String>, u32> {
    // two calls: the first one says how big the list is (ERROR_MORE_DATA). The list can grow
    // in between, so ask again a few times.
    let mut buf: Vec<u64> = Vec::new(); // u64: the entries want 8-byte alignment
    for _ in 0..4 {
        let (mut need, mut count) = (0u32, 0u32);
        let out = if buf.is_empty() { null_mut() } else { buf.as_mut_ptr().cast::<EnumSvc>() };
        let ok = unsafe { EnumDependentServicesW(svc, state, out, (buf.len() * 8) as u32, &mut need, &mut count) };
        if ok != 0 {
            if count == 0 {
                return Ok(Vec::new());
            }
            // SAFETY: on success the call wrote `count` entries at the start of buf
            let list = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<EnumSvc>(), count as usize) };
            return Ok(list.iter().map(|e| wstr(e.name)).collect());
        }
        let e = unsafe { GetLastError() };
        if e != ERROR_MORE_DATA {
            return Err(e);
        }
        buf = vec![0u64; (need as usize).div_ceil(8).max(1)];
    }
    Err(ERROR_MORE_DATA)
}

/// Every service that depends on one of `names` (running or not).
fn dependents_of(scm: Handle, names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        let w = wide(n);
        let svc = unsafe { OpenServiceW(scm, w.as_ptr(), SERVICE_ENUMERATE_DEPENDENTS) };
        if svc == 0 {
            continue;
        }
        let svc = Sc(svc);
        out.extend(dependents(svc.0, SERVICE_STATE_ALL).unwrap_or_default());
    }
    out
}

/// Waits (up to 10 s) for the service to reach STOPPED.
fn wait_stopped(svc: Handle, st: &mut SvcStatus) -> bool {
    for _ in 0..100 {
        if unsafe { QueryServiceStatus(svc, st) } == 0 {
            return false;
        }
        if st.state == SERVICE_STOPPED {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

/// Stops one running Win32 service, its running dependents first (Windows refuses with 1051
/// while one is up: SSDPSRV with upnphost, XblAuthManager with XblGameSave, WSearch...). Each
/// service is written to the record before its stop is sent. `dependent`: this is one of
/// those dependents; it is waited for, because its parent can't stop until it is gone.
fn stop_service(scm: Handle, s: &str, stopped: &mut Vec<String>, report: &mut Vec<String>, dependent: bool) -> Result<(), String> {
    let w = wide(s);
    let access = SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_ENUMERATE_DEPENDENTS;
    let svc = unsafe { OpenServiceW(scm, w.as_ptr(), access) };
    if svc == 0 {
        let e = unsafe { GetLastError() };
        if e != ERROR_SERVICE_DOES_NOT_EXIST {
            // 1060: not installed on this PC, nothing to say
            report.push(format!("stop {s}: error {e}"));
        }
        return Ok(());
    }
    let svc = Sc(svc);
    let mut st: SvcStatus = unsafe { std::mem::zeroed() };
    if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0 {
        return Ok(());
    }
    // `Name*` also matches drivers; they aren't ours to stop
    let live = if dependent { st.state != SERVICE_STOPPED } else { st.state == SERVICE_RUNNING };
    if st.ty & SERVICE_WIN32 == 0 || !live {
        return Ok(());
    }
    match dependents(svc.0, SERVICE_ACTIVE) {
        Ok(list) => {
            for d in list {
                stop_service(scm, &d, stopped, report, true)?;
            }
        }
        Err(e) => report.push(format!("stop {s}: can't list what depends on it (error {e})")),
    }
    if st.state != SERVICE_STOP_PENDING {
        let added = note(stopped, s)?;
        if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } != 0 {
            report.push(format!("stopped {s}{}", if dependent { " (it depends on a service being stopped)" } else { "" }));
        } else {
            report.push(format!("stop {s}: error {}", unsafe { GetLastError() }));
            if added {
                // still running: nothing to start again later
                stopped.retain(|o| !o.eq_ignore_ascii_case(s));
                let _ = write_record(stopped);
            }
        }
    }
    if dependent && !wait_stopped(svc.0, &mut st) {
        report.push(format!("{s} is still stopping after 10 s; what it depends on may refuse to stop"));
    }
    Ok(())
}

/// Stops every running [ai-services] service (and what depends on it); records each one before
/// stopping it. `ctx` None: every entry. Some: Aggressive, the entries whose condition doesn't
/// hold now. Needs admin. Does nothing at all when the record exists but can't be read.
pub fn stop(cfg: &Config, ctx: Option<&Ctx>) -> Result<Vec<String>, String> {
    stop_plan(cfg, ctx.map_or(Plan::All, Plan::Aggressive))
}

fn stop_plan(cfg: &Config, plan: Plan) -> Result<Vec<String>, String> {
    let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
    if scm == 0 {
        return Err(format!("cannot open the service manager (error {})", unsafe { GetLastError() }));
    }
    let scm = Sc(scm);
    let mut stopped = read_record().map_err(|e| format!("{e} (can't read what was stopped before; nothing stopped)"))?;
    let mut report = Vec::new();
    for s in targets(cfg, plan) {
        if let Err(e) = stop_service(scm.0, &s, &mut stopped, &mut report, false) {
            report.push(format!("ai-services.txt: {e} (not written; stopping ends here)"));
            return Err(report.join("\n"));
        }
    }
    Ok(report)
}

/// Starts again what `stop` recorded, except the services in `keep`. Only names in
/// [ai-services] are started, and the services that depend on them (stop had to stop those
/// too): the record lives in your user folder and the task is elevated. A recorded name
/// outside both is reported and dropped, and so is a disabled service. A service still stopping
/// is waited for; anything else not confirmed started stays recorded. Needs admin.
pub fn start(cfg: &Config, keep: &[String]) -> Result<Vec<String>, String> {
    let record = read_record()?;
    if record.is_empty() {
        write_record(&record)?; // an empty file left behind counts as pending
        return Ok(Vec::new());
    }
    let allowed = targets(cfg, Plan::All);
    let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
    if scm == 0 {
        return Err(format!("cannot open the service manager (error {})", unsafe { GetLastError() }));
    }
    let scm = Sc(scm);
    let mut report = Vec::new();
    let mut left: Vec<String> = Vec::new();
    // looked up only when the record has a name that isn't an entry itself
    let mut under_allowed: Option<Vec<String>> = None;
    let mut under_keep: Option<Vec<String>> = None;
    let has = |l: &[String], s: &str| l.iter().any(|a| a.eq_ignore_ascii_case(s));
    for s in &record {
        let s = s.as_str();
        if has(keep, s) {
            left.push(s.to_string());
            continue;
        }
        if !has(&allowed, s) {
            if !has(under_allowed.get_or_insert_with(|| dependents_of(scm.0, &allowed)), s) {
                report.push(format!("{s} is no longer in [ai-services]; not started (start it yourself: sc start {s})"));
                continue;
            }
            // starting it would start the service it depends on, which is meant to stay stopped
            if has(under_keep.get_or_insert_with(|| dependents_of(scm.0, keep)), s) {
                left.push(s.to_string());
                continue;
            }
        }
        let w = wide(s);
        let svc = unsafe { OpenServiceW(scm.0, w.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS) };
        if svc == 0 {
            let e = unsafe { GetLastError() };
            if e != ERROR_SERVICE_DOES_NOT_EXIST {
                report.push(format!("start {s}: error {e}"));
                left.push(s.to_string());
            }
            continue;
        }
        let svc = Sc(svc);
        // stopped a moment ago: StartService fails while it is still stopping
        let mut st: SvcStatus = unsafe { std::mem::zeroed() };
        for _ in 0..50 {
            if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0 || st.state != SERVICE_STOP_PENDING {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if unsafe { StartServiceW(svc.0, 0, null()) } != 0 {
            report.push(format!("started {s}"));
            continue;
        }
        let e = unsafe { GetLastError() };
        if e == ERROR_SERVICE_DISABLED {
            // it can't be started and never will be until you enable it: don't keep it recorded
            report.push(format!("{s} is disabled; not started, dropped from the record (enable it in services.msc to use it)"));
            continue;
        }
        let running = unsafe { QueryServiceStatus(svc.0, &mut st) } != 0
            && (st.state == SERVICE_RUNNING || st.state == SERVICE_START_PENDING);
        if !(e == ERROR_SERVICE_ALREADY_RUNNING && running) {
            report.push(format!("start {s}: error {e}"));
            left.push(s.to_string());
        }
    }
    if let Err(e) = write_record(&left) {
        report.push(e);
    }
    Ok(report)
}

/// The agent is running in this session (its mutex exists). When it isn't (you quit it, or
/// it crashed), the services are started again, as in Normal mode.
fn agent_running() -> bool {
    let name = wide("Local\\OptiLoaderAgent");
    let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
    if h == 0 {
        return false;
    }
    unsafe { CloseHandle(h) };
    true
}

/// Dedicated VRAM on the discrete GPU above which `dwm.exe` is considered leaked and
/// worth flushing when entering AI Workload (healthy 3-monitor desktop sits around 300-700 MB;
/// multi-hour leaks reach 2.5-3.5 GB and push local LLMs into PCIe shared memory).
pub const DWM_FLUSH_THRESHOLD: u64 = 1200 << 20;

/// Whether AI Workload should restart `dwm.exe` to reclaim leaked discrete VRAM.
/// Never flushes while a game is running unless `force` is set.
pub fn dwm_should_flush(dwm_dgpu_bytes: u64, game_running: bool, force: bool) -> bool {
    if game_running && !force {
        return false;
    }
    force || dwm_dgpu_bytes >= DWM_FLUSH_THRESHOLD
}

/// Restarts `dwm.exe` when its dedicated VRAM on the discrete GPU exceeds `DWM_FLUSH_THRESHOLD`
/// (or always when `force` is true). Windows (`winlogon.exe`) respawns DWM automatically within
/// ~0.5 s without closing any user apps. Needs admin (runs inside the elevated AI services task).
pub fn flush_dwm(force: bool) -> Result<Vec<String>, String> {
    let mut snap = Snapshot::new();
    snap.refresh().map_err(|e| format!("dwm flush process list: {e}"))?;
    let v = match crate::gpu::read() {
        Ok(v) => v,
        Err(e) if !force => return Ok(vec![format!("dwm check skipped ({e})")]),
        Err(_) => crate::gpu::Vram { adapter: String::new(), adapter_used: 0, per_pid: Vec::new(), elsewhere: Vec::new() },
    };
    let mut targets: Vec<(u32, i64, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    for (i, p) in snap.t.procs.iter().enumerate() {
        if crate::rules::eq_name(snap.t.name(i), "dwm.exe") {
            let used = v.of(p.pid);
            total_bytes += used;
            if force || used > 0 {
                targets.push((p.pid, p.create, used));
            }
        }
    }
    if !dwm_should_flush(total_bytes, false, force) || targets.is_empty() {
        return Ok(Vec::new());
    }
    let before_mb = total_bytes >> 20;
    let mut killed = 0usize;
    let mut denied = false;
    for (pid, create, _) in targets {
        match crate::act::open(pid, create, 0x0001) {
            Ok(h) => {
                if unsafe { TerminateProcess(h.0, 1) } != 0 {
                    killed += 1;
                }
            }
            Err(crate::act::OpenErr::Denied) => denied = true,
            Err(_) => {}
        }
    }
    if killed == 0 {
        return Ok(vec![if denied {
            format!("dwm.exe holds {before_mb} MB on the discrete GPU, needs admin to flush (run `kill-optimizer ai-services install` as admin)")
        } else {
            format!("dwm.exe holds {before_mb} MB on the discrete GPU, could not restart it")
        }]);
    }
    std::thread::sleep(std::time::Duration::from_millis(1800));
    let after_mb = (|| -> Option<u64> {
        let mut s2 = Snapshot::new();
        s2.refresh().ok()?;
        let v2 = crate::gpu::read().ok()?;
        let bytes: u64 = (0..s2.t.procs.len())
            .filter(|&i| crate::rules::eq_name(s2.t.name(i), "dwm.exe"))
            .map(|i| v2.of(s2.t.procs[i].pid))
            .sum();
        Some(bytes >> 20)
    })();
    let line = match after_mb {
        Some(after) => format!(
            "flushed dwm.exe VRAM ({before_mb} MB -> {after} MB, freed {} MB)",
            before_mb.saturating_sub(after)
        ),
        None => format!("flushed dwm.exe VRAM (was {before_mb} MB)"),
    };
    Ok(vec![line])
}

/// What the task does: brings the services in line with the mode the agent is running, and
/// flushes leaked `dwm.exe` VRAM when entering AI Workload with no game running.
pub fn sync(cfg: &Config) -> Result<Vec<String>, String> {
    let mode = if agent_running() { live_mode() } else { Mode::Normal };
    match mode {
        Mode::Ai => {
            // no look at the games, no change: guessing "no game" would stop the anti-cheat
            // under a game that is running
            let ctx = context(cfg)?;
            let mut r = stop_plan(cfg, Plan::Ai(&ctx))?;
            if ctx.games.is_empty() {
                match flush_dwm(false) {
                    Ok(lines) => r.extend(lines),
                    Err(e) => r.push(format!("dwm flush: {e}")),
                }
            }
            Ok(r)
        }
        Mode::Aggressive => {
            // no look at the games, no change: guessing "no game" would stop what a game needs
            let ctx = context(cfg)?;
            let stopping = targets(cfg, Plan::Aggressive(&ctx));
            let mut r = start(cfg, &stopping)?; // what the game now needs comes back
            r.extend(stop_plan(cfg, Plan::Aggressive(&ctx))?);
            Ok(r)
        }
        _ => start(cfg, &[]),
    }
}

/// Runs the task without waiting and without a console window.
pub fn run_task(name: &str) -> Result<(), String> {
    let out = std::process::Command::new("schtasks.exe")
        .args(["/run", "/tn", name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("schtasks: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("task \"{name}\" didn't run (register it once: kill-optimizer ai-services install, as admin)"))
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn task_xml(user: &str, exe: &str, arg: &str) -> String {
    let (user, exe) = (xml_escape(user), xml_escape(exe));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Opti-Loader: stops or starts the background services AI Workload and Aggressive pause.</Description></RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>Queue</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT5M</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>&quot;{exe}&quot;</Command>
      <Arguments>--ai-services {arg}</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// Where the elevated task's own copy lives: Program Files, writable by admins only, so no
/// unelevated program can swap the exe or the service list the task runs with.
fn secure_dir() -> PathBuf {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    pf.join("Opti-Loader")
}

/// Registers the task (run once, as admin, and again after editing [ai-services]): copies
/// opti-loader.exe and config.txt from `from` into Program Files and points the task there.
pub fn install(from: &std::path::Path) -> Result<String, String> {
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        _ => return Err("can't tell who you are (USERDOMAIN/USERNAME unset)".into()),
    };
    let dir = secure_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("{} (run as admin): {e}", dir.display()))?;
    std::fs::copy(from.join("opti-loader.exe"), dir.join("opti-loader.exe"))
        .map_err(|e| format!("copy opti-loader.exe to {} (run as admin): {e}", dir.display()))?;
    // no config.txt beside the exe: the task gets the built-in defaults the agent also uses
    let cfg = std::fs::read(from.join("config.txt")).unwrap_or_else(|_| crate::DEFAULT_CONFIG.as_bytes().to_vec());
    std::fs::write(dir.join("config.txt"), cfg).map_err(|e| format!("write config.txt to {} (run as admin): {e}", dir.display()))?;
    let exe = dir.join("opti-loader.exe").display().to_string();
    let mut done = vec![format!("copied opti-loader.exe and config.txt to {}", dir.display())];
    for (name, arg) in [(TASK_SYNC, "sync")] {
        let xml = task_xml(&user, &exe, arg);
        // schtasks reads task XML as UTF-16 with a byte-order mark
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
        let file = dir.join(format!("task-{arg}.xml")); // admin-only folder: nothing can swap it
        std::fs::write(&file, bytes).map_err(|e| format!("{}: {e}", file.display()))?;
        let out = std::process::Command::new("schtasks.exe")
            .args(["/create", "/f", "/tn", name, "/xml"])
            .arg(&file)
            .output()
            .map_err(|e| format!("schtasks: {e}"))?;
        let _ = std::fs::remove_file(&file);
        if !out.status.success() {
            return Err(format!(
                "registering \"{name}\" failed (run as admin): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        done.push(format!("registered \"{name}\" -> {exe} --ai-services {arg}"));
    }
    Ok(done.join("\n"))
}

/// What was done so far, then the failure: a half-finished uninstall says where it stopped.
fn partial(done: &[String], err: String) -> String {
    done.iter().cloned().chain(Some(err)).collect::<Vec<_>>().join("\n")
}

/// Undoes `install`: starts the stopped services again first (so nothing stays stopped with
/// no task left to start it), then removes the live-mode file, the task, and the files install
/// put in Program Files (the folder only if nothing else is in it). Run as admin.
pub fn uninstall(cfg: &Config) -> Result<String, String> {
    use std::io::ErrorKind::{DirectoryNotEmpty, NotFound};
    let mut done = start(cfg, &[]).map_err(|e| format!("starting the stopped services failed, nothing removed: {e}"))?;
    if let Ok(left) = read_record() {
        if !left.is_empty() {
            done.push(format!("still stopped, recorded in {}: {}", state_file().display(), left.join(", ")));
        }
    }
    match std::fs::remove_file(mode_file()) {
        Err(e) if e.kind() != NotFound => done.push(format!("{}: {e}", mode_file().display())),
        _ => {}
    }
    for name in [TASK_SYNC] {
        let query = std::process::Command::new("schtasks.exe")
            .args(["/query", "/tn", name])
            .output()
            .map_err(|e| partial(&done, format!("schtasks: {e}")))?;
        if !query.status.success() {
            done.push(format!("\"{name}\" is not registered"));
            continue;
        }
        let out = std::process::Command::new("schtasks.exe")
            .args(["/delete", "/f", "/tn", name])
            .output()
            .map_err(|e| partial(&done, format!("schtasks: {e}")))?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(partial(&done, format!("removing \"{name}\" failed (run as admin): {}", why.trim())));
        }
        done.push(format!("removed \"{name}\""));
    }
    let dir = secure_dir();
    let mut failed = Vec::new();
    for f in ["opti-loader.exe", "config.txt", "task-sync.xml"] {
        let p = dir.join(f);
        match std::fs::remove_file(&p) {
            Ok(()) => done.push(format!("removed {}", p.display())),
            Err(e) if e.kind() == NotFound => {}
            Err(e) => failed.push(format!("{}: {e}", p.display())),
        }
    }
    match std::fs::remove_dir(&dir) {
        Ok(()) => done.push(format!("removed {}", dir.display())),
        Err(e) if e.kind() == NotFound => {}
        Err(e) if e.kind() == DirectoryNotEmpty => {
            if failed.is_empty() {
                done.push(format!("left {}: other files are in it", dir.display()));
            }
        }
        Err(e) => failed.push(format!("{}: {e}", dir.display())),
    }
    if !failed.is_empty() {
        return Err(partial(&done, failed.join("\n")));
    }
    if done.is_empty() {
        done.push("nothing to remove".into());
    }
    Ok(done.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        Ctx { games: Vec::new(), running: Vec::new(), controller: false, store_game: false }
    }

    fn cfg(text: &str) -> Config {
        crate::rules::parse(text).unwrap()
    }

    #[test]
    fn a_store_game_makes_xbox_hold() {
        let mut c = ctx();
        assert!(!holds("xbox", &c) && !holds("controller|xbox", &c));
        c.store_game = true;
        assert!(holds("xbox", &c) && holds("controller|xbox", &c) && !holds("game", &c));
    }

    #[test]
    fn short_wildcards_match_nothing() {
        // pushed by hand: the parser refuses these lines
        let mut c = cfg("[ai-services]\nWSearch\nif game SysMain\n");
        c.ai_services.push(("*".into(), None));
        c.ai_services.push(("Ki*".into(), None));
        assert_eq!(targets(&c, Plan::All), ["WSearch", "SysMain"]);
        let mut cx = ctx();
        cx.games.push("g".into());
        assert_eq!(targets(&c, Plan::Aggressive(&cx)), ["WSearch"]);
    }

    #[test]
    fn ai_workload_spares_only_the_game_services_while_a_game_runs() {
        let c = cfg("[ai-services]\nWSearch\nif game EasyAntiCheat_EOS\nif game|running:riotclientservices.exe vgc\n\
                     if xbox GamingServices\nif controller XboxService\nif running:wallpaper64.exe WEService\n");
        let mut cx = ctx();
        let everything = ["WSearch", "EasyAntiCheat_EOS", "vgc", "GamingServices", "XboxService", "WEService"];
        // no game: everything stops (and an Ai plan agrees with All)
        assert_eq!(targets(&c, Plan::Ai(&cx)), everything);
        assert_eq!(targets(&c, Plan::All), everything);
        // a game runs, and its xbox/controller/running: services still stop in AI Workload
        cx.games.push(r"\device\harddiskvolume3\games\game.exe".into());
        cx.running.push("wallpaper64.exe".into());
        cx.controller = true;
        cx.store_game = true;
        assert_eq!(targets(&c, Plan::Ai(&cx)), ["WSearch", "GamingServices", "XboxService", "WEService"]);
        // `ai-services stop` by hand ignores conditions
        assert_eq!(targets(&c, Plan::All), everything);
        // Aggressive is unchanged: it spares what holds
        assert_eq!(targets(&c, Plan::Aggressive(&cx)), ["WSearch"]);
        // `game|running:x` alone doesn't count as a game running
        let mut other = ctx();
        other.running.push("riotclientservices.exe".into());
        assert_eq!(targets(&c, Plan::Ai(&other)), everything);
    }

    #[test]
    fn dwm_flush_threshold_respects_games_and_force() {
        assert!(!dwm_should_flush(678 << 20, false, false)); // healthy 3-monitor desktop
        assert!(dwm_should_flush(1200 << 20, false, false)); // at threshold
        assert!(dwm_should_flush(3404 << 20, false, false)); // leaked
        assert!(!dwm_should_flush(3404 << 20, true, false)); // never flicker under a live game
        assert!(dwm_should_flush(500 << 20, true, true));    // explicit --force overrides both
    }

    #[test]
    fn live_mode_keys_round_trip() {
        for m in [Mode::Passive, Mode::Normal, Mode::Aggressive, Mode::Ai] {
            assert_eq!(parse_mode(&format!(" {}\r\n", mode_key(m))), Some(m));
        }
        assert_eq!(parse_mode("ai-workload"), None);
        assert_eq!(parse_mode(""), None);
    }

    #[test]
    fn an_nt_path_opens_through_globalroot() {
        // the way store_game_running tests for MicrosoftGame.config: this test's own exe
        let mut path = Vec::new();
        assert!(crate::sys::image_path(std::process::id(), &mut path));
        let nt = String::from_utf16_lossy(&path).to_ascii_lowercase();
        assert!(nt.starts_with(r"\device\"), "{nt}");
        assert!(std::fs::metadata(format!(r"\\?\GLOBALROOT{nt}")).is_ok(), "{nt}");
        let dir = &nt[..nt.rfind('\\').unwrap()];
        assert!(std::fs::metadata(format!(r"\\?\GLOBALROOT{dir}\microsoftgame.config")).is_err());
    }

    #[test]
    fn the_dependents_list_is_read_with_the_right_layout() {
        // read-only, and it must pass without admin: a standard user can't open every service
        // (RpcSs says access denied), so try a few and skip when none can be read. A non-empty
        // list always goes through the second call (the first one has no buffer at all).
        let scm = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT) };
        if scm == 0 {
            eprintln!("skipped: can't open the service manager (error {})", unsafe { GetLastError() });
            return;
        }
        let scm = Sc(scm);
        let mut longest: Vec<String> = Vec::new();
        for n in ["RpcSs", "RpcEptMapper", "DcomLaunch", "BFE", "Dhcp", "Dnscache", "LanmanWorkstation", "nsi", "EventLog"] {
            let w = wide(n);
            let svc = unsafe { OpenServiceW(scm.0, w.as_ptr(), SERVICE_ENUMERATE_DEPENDENTS) };
            if svc == 0 {
                continue; // not installed, or access denied (5) for a standard user
            }
            let svc = Sc(svc);
            let Ok(all) = dependents(svc.0, SERVICE_STATE_ALL) else { continue };
            assert!(all.iter().all(|d| !d.is_empty() && d.len() < 256 && !d.contains('\u{fffd}')), "{n}: {all:?}");
            if all.len() > longest.len() {
                longest = all;
            }
        }
        if longest.is_empty() {
            eprintln!("skipped: no service here could be opened for its dependents (run as admin to check the layout)");
        }
    }
}
