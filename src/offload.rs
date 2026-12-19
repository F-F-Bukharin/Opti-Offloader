//! Move background apps to the iGPU with Windows' per-app graphics preference
//! (HKCU\Software\Microsoft\DirectX\UserGpuPreferences, "GpuPreference=1;" = power saving).
//! Applies at each app's next launch. Re-run after app updates: versioned paths
//! (Discord app-x.y, WebView2, SignalRGB) change, and stale entries are removed.

use crate::rules::{Config, eq_name};
use crate::sys::{Snapshot, dos_path, wide};
use crate::tick::TtlCache;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegCreateKeyExW(
        key: isize, sub: *const u16, reserved: u32, class: *const u16, options: u32, sam: u32,
        sec: *const u8, out: *mut isize, disp: *mut u32,
    ) -> i32;
    fn RegOpenKeyExW(key: isize, sub: *const u16, options: u32, sam: u32, out: *mut isize) -> i32;
    fn RegEnumKeyExW(
        key: isize, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, class: *mut u16,
        class_len: *mut u32, last_write: *mut i64,
    ) -> i32;
    fn RegQueryValueExW(key: isize, name: *const u16, reserved: *mut u32, ty: *mut u32, data: *mut u8, len: *mut u32) -> i32;
    fn RegSetValueExW(key: isize, name: *const u16, reserved: u32, ty: u32, data: *const u8, len: u32) -> i32;
    fn RegDeleteValueW(key: isize, name: *const u16) -> i32;
    fn RegEnumValueW(
        key: isize, index: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, ty: *mut u32,
        data: *mut u8, data_len: *mut u32,
    ) -> i32;
    fn RegCloseKey(key: isize) -> i32;
}

const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const REG_SZ: u32 = 1;
const ERROR_NO_MORE_ITEMS: i32 = 259;
const PREF: &str = "GpuPreference=1;";

struct Key(isize);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn open() -> Result<Key, String> {
    let sub = wide(r"Software\Microsoft\DirectX\UserGpuPreferences");
    let mut k = 0isize;
    let r = unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, std::ptr::null(), 0, KEY_QUERY_VALUE | KEY_SET_VALUE,
            std::ptr::null(), &mut k, std::ptr::null_mut())
    };
    if r != 0 { Err(format!("open UserGpuPreferences failed: {r}")) } else { Ok(Key(k)) }
}

fn get(k: &Key, name: &str) -> Option<String> {
    let n = wide(name);
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    let mut ty = 0u32;
    let r = unsafe { RegQueryValueExW(k.0, n.as_ptr(), std::ptr::null_mut(), &mut ty, buf.as_mut_ptr().cast(), &mut len) };
    if r != 0 || ty != REG_SZ {
        return None;
    }
    let chars = (len as usize / 2).min(buf.len());
    let end = buf[..chars].iter().position(|&c| c == 0).unwrap_or(chars);
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn set(k: &Key, name: &str) -> Result<(), String> {
    let n = wide(name);
    let v = wide(PREF);
    let r = unsafe { RegSetValueExW(k.0, n.as_ptr(), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
    if r != 0 { Err(format!("set {name} failed: {r}")) } else { Ok(()) }
}

fn del(k: &Key, name: &str) -> Result<(), String> {
    let n = wide(name);
    let r = unsafe { RegDeleteValueW(k.0, n.as_ptr()) };
    if r != 0 { Err(format!("delete {name} failed: {r}")) } else { Ok(()) }
}

/// (value name, data) for every REG_SZ value under the key.
fn values(k: &Key) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut name = vec![0u16; 32768];
    let mut data = [0u16; 256];
    for i in 0.. {
        let mut nl = name.len() as u32;
        let mut dl = (data.len() * 2) as u32;
        let mut ty = 0u32;
        let r = unsafe {
            RegEnumValueW(k.0, i, name.as_mut_ptr(), &mut nl, std::ptr::null_mut(), &mut ty, data.as_mut_ptr().cast(), &mut dl)
        };
        if r == ERROR_NO_MORE_ITEMS {
            break;
        }
        if r != 0 || ty != REG_SZ {
            continue;
        }
        let dchars = (dl as usize / 2).min(data.len());
        let dend = data[..dchars].iter().position(|&c| c == 0).unwrap_or(dchars);
        out.push((String::from_utf16_lossy(&name[..nl as usize]), String::from_utf16_lossy(&data[..dend])));
    }
    out
}

const REG_QWORD: u32 = 11;

fn qword(k: &Key, name: &str) -> Option<u64> {
    let n = wide(name);
    let (mut v, mut len, mut ty) = (0u64, 8u32, 0u32);
    let r = unsafe { RegQueryValueExW(k.0, n.as_ptr(), std::ptr::null_mut(), &mut ty, (&mut v as *mut u64).cast(), &mut len) };
    (r == 0 && ty == REG_QWORD && len == 8).then_some(v)
}

/// True while Windows records `exe` (a full path) as using the microphone or camera,
/// i.e. it is in a call: restarting it would drop the call. Windows' privacy tracker
/// keeps a start and a stop time per app; a start with no stop means "in use now".
pub fn in_call(exe: &str) -> bool {
    let id = exe.replace('\\', "#");
    ["microphone", "webcam"].iter().any(|dev| {
        let sub = wide(&format!(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\{dev}\NonPackaged\{id}"
        ));
        let mut k = 0isize;
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_QUERY_VALUE, &mut k) } != 0 {
            return false;
        }
        let k = Key(k);
        matches!((qword(&k, "LastUsedTimeStart"), qword(&k, "LastUsedTimeStop")), (Some(s), Some(0)) if s != 0)
    })
}

const KEY_ENUMERATE_SUB_KEYS: u32 = 0x0008;

/// How long a registry sweep for apps in a call is reused (the agent asks at every tick and
/// every app switch; a call starts and ends far less often).
const CALLS_TTL: Duration = Duration::from_secs(5);

/// Lowercase exe file names of every desktop app Windows shows using the microphone or
/// camera right now (in a call). The sweep of the last 5 s is reused (the agent and its worker
/// ask within a second of each other); OPTI_LEGACY_TICK=1 sweeps every time.
pub fn apps_in_call() -> Vec<String> {
    if crate::tick::legacy() {
        let _s = crate::trace::span(crate::trace::Stage::InCall);
        return apps_in_call_now();
    }
    static CALLS: Mutex<TtlCache<Vec<String>>> = Mutex::new(TtlCache::new());
    // held across the sweep: a second caller waits for the answer instead of sweeping again
    let mut c = CALLS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = c.get(Instant::now(), CALLS_TTL) {
        return v.clone();
    }
    let v = {
        let _s = crate::trace::span(crate::trace::Stage::InCall);
        apps_in_call_now()
    };
    c.put(Instant::now(), v.clone());
    v
}

/// One registry enumeration; no process handles.
pub(crate) fn apps_in_call_now() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for dev in ["microphone", "webcam"] {
        let sub = wide(&format!(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\{dev}\NonPackaged"
        ));
        let mut k = 0isize;
        if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS, &mut k) } != 0 {
            continue;
        }
        let k = Key(k);
        let mut name = [0u16; 512];
        for i in 0.. {
            let mut len = name.len() as u32;
            let r = unsafe {
                RegEnumKeyExW(k.0, i, name.as_mut_ptr(), &mut len, std::ptr::null_mut(), std::ptr::null_mut(),
                    std::ptr::null_mut(), std::ptr::null_mut())
            };
            if r != 0 {
                break;
            }
            let id = String::from_utf16_lossy(&name[..len as usize]);
            let child = wide(&id);
            let mut ck = 0isize;
            if unsafe { RegOpenKeyExW(k.0, child.as_ptr(), 0, KEY_QUERY_VALUE, &mut ck) } != 0 {
                continue;
            }
            let ck = Key(ck);
            if matches!((qword(&ck, "LastUsedTimeStart"), qword(&ck, "LastUsedTimeStop")), (Some(st), Some(0)) if st != 0) {
                let file = id.rsplit('#').next().unwrap_or(&id).to_ascii_lowercase();
                if !out.contains(&file) {
                    out.push(file);
                }
            }
        }
    }
    out
}

fn listed(cfg: &Config, path: &str) -> bool {
    let file = path.rsplit('\\').next().unwrap_or(path);
    let f: Vec<u16> = file.encode_utf16().collect();
    cfg.offload.iter().any(|x| eq_name(&f, x))
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn CloseHandle(h: isize) -> i32;
    fn GetPackageFullName(h: isize, len: *mut u32, name: *mut u16) -> i32;
}

/// The package (MSIX app, e.g. Claude Desktop) one of our ancestors runs as, if any.
/// Inside such a process tree Windows redirects HKCU writes into that package's private
/// registry copy: the GPU preferences would be invisible to every app started normally.
/// (Measured 2026-12-06: 14 preferences written from inside Claude's tree never existed
/// in the real registry, so every app started at login stayed on the discrete GPU.)
pub fn packaged_ancestor(snap: &Snapshot) -> Option<String> {
    let t = &snap.t;
    let me = unsafe { crate::sys::GetCurrentProcessId() };
    let mut i = (0..t.procs.len()).find(|&k| t.procs[k].pid == me)?;
    for _ in 0..16 {
        let p = t.procs[i];
        let h = unsafe { OpenProcess(0x1000, 0, p.pid) }; // PROCESS_QUERY_LIMITED_INFORMATION
        if h != 0 {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let r = unsafe { GetPackageFullName(h, &mut len, buf.as_mut_ptr()) };
            unsafe { CloseHandle(h) };
            if r == 0 {
                let n = (len as usize).saturating_sub(1).min(buf.len());
                return Some(String::from_utf16_lossy(&buf[..n]));
            }
        }
        // parent, if it is still the process that started this one
        let j = (0..t.procs.len()).find(|&k| t.procs[k].pid == p.ppid && t.procs[k].create <= p.create)?;
        if j == i {
            return None;
        }
        i = j;
    }
    None
}

/// What `ensure` found or did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ensured {
    /// The preference was missing and is now set.
    Set,
    /// It was already set to the power-saving GPU.
    Already,
    /// You chose something else for this app in Windows settings; left alone.
    UserChoice,
}

/// Sets the iGPU preference for one exe unless the user already chose something for it.
pub fn ensure(path: &str) -> Result<Ensured, String> {
    let k = open()?;
    match get(&k, path) {
        Some(d) if d.contains(PREF) => Ok(Ensured::Already),
        Some(_) => Ok(Ensured::UserChoice),
        None => set(&k, path).map(|_| Ensured::Set),
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Starts `command` at every sign-in (HKCU Run, no admin needed). Empty `command` removes it.
pub fn run_at_signin(name: &str, command: &str) -> Result<(), String> {
    let sub = wide(RUN_KEY);
    let mut k = 0isize;
    let r = unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, std::ptr::null(), 0, KEY_SET_VALUE, std::ptr::null(), &mut k,
            std::ptr::null_mut())
    };
    if r != 0 {
        return Err(format!("open the Run key: error {r}"));
    }
    let k = Key(k);
    let n = wide(name);
    if command.is_empty() {
        let r = unsafe { RegDeleteValueW(k.0, n.as_ptr()) };
        return if r == 0 || r == 2 { Ok(()) } else { Err(format!("remove {name} from the Run key: error {r}")) };
    }
    let v = wide(command);
    let r = unsafe { RegSetValueExW(k.0, n.as_ptr(), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
    if r != 0 { Err(format!("write {name} to the Run key: error {r}")) } else { Ok(()) }
}

pub fn run(cfg: &Config, undo: bool) -> Result<(), String> {
    let mut snap = Snapshot::new();
    snap.refresh()?;
    if let Some(pkg) = packaged_ancestor(&snap) {
        return Err(format!(
            "this was started from inside the packaged app {pkg}: Windows would write the GPU settings into \
             that app's private registry copy, where no other app sees them. Run kill-optimizer from a normal \
             terminal (Start > Terminal) or from Task Scheduler."
        ));
    }
    let k = open()?;
    if undo {
        // also the preferences the agent discovered on its own (it lists them)
        let found = crate::act::journal_path().with_file_name("agent-igpu.txt");
        let discovered = std::fs::read_to_string(&found).unwrap_or_default();
        let by_agent = |name: &str| discovered.lines().any(|l| l.trim().eq_ignore_ascii_case(name));
        let mut n = 0;
        for (name, data) in values(&k) {
            if data == PREF && (listed(cfg, &name) || by_agent(&name)) {
                del(&k, &name)?;
                println!("removed   {name}");
                n += 1;
            }
        }
        let _ = std::fs::remove_file(&found);
        println!("{n} apps back on the default GPU (each switches at its next launch)");
        return Ok(());
    }
    // stale entries from older app versions
    for (name, data) in values(&k) {
        if data == PREF && listed(cfg, &name) && !std::path::Path::new(&name).exists() {
            del(&k, &name)?;
            println!("stale     {name}");
        }
    }
    snap.refresh()?;
    let mut seen: Vec<String> = Vec::new();
    let (mut added, mut already) = (0, 0);
    for i in 0..snap.t.procs.len() {
        if !cfg.offload.iter().any(|x| eq_name(snap.t.name(i), x)) {
            continue;
        }
        let Some(path) = dos_path(snap.t.procs[i].pid) else { continue };
        if seen.iter().any(|s| s.eq_ignore_ascii_case(&path)) {
            continue;
        }
        match get(&k, &path) {
            Some(d) if d == PREF => already += 1,
            Some(d) => println!("kept      {path} (your setting: {d})"),
            None => {
                set(&k, &path)?;
                println!("iGPU      {path}");
                added += 1;
            }
        }
        seen.push(path);
    }
    println!("{added} added, {already} already on the iGPU. Restart an app to move it.");
    Ok(())
}
