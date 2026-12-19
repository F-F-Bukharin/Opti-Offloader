//! Dedicated GPU memory per process, via the same PDH counters Task Manager uses
//! ("GPU Process Memory" / "GPU Adapter Memory"), split into the discrete GPU and
//! everything else (the iGPU). One-shot reads: these are raw counters, so a single
//! collection is enough. Also finds the iGPU's LUID through DXGI.

use crate::sys::wide;
use crate::tick::TtlCache;
use std::ffi::c_void;
use std::mem::{size_of, transmute, zeroed};
use std::ptr::null_mut;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[link(name = "pdh")]
unsafe extern "system" {
    fn PdhOpenQueryW(src: *const u16, user: usize, q: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(q: isize, path: *const u16, user: usize, c: *mut isize) -> u32;
    fn PdhCollectQueryData(q: isize) -> u32;
    fn PdhGetFormattedCounterArrayW(c: isize, fmt: u32, size: *mut u32, count: *mut u32, buf: *mut u8) -> u32;
    fn PdhCloseQuery(q: isize) -> u32;
}

#[link(name = "dxgi")]
unsafe extern "system" {
    fn CreateDXGIFactory1(riid: *const Guid, out: *mut *mut c_void) -> i32;
}

const PDH_FMT_LARGE: u32 = 0x0000_0400;
const PDH_MORE_DATA: u32 = 0x8000_07D2;

#[repr(C)]
struct Item {
    name: *const u16,
    status: u32,
    value: i64,
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const IID_IDXGI_FACTORY6: Guid = Guid(0xc1b6_694f, 0xff09, 0x44a9, [0xb0, 0x3c, 0x77, 0x90, 0x0a, 0x0a, 0x1d, 0x17]);
const IID_IDXGI_ADAPTER1: Guid = Guid(0x2903_8f61, 0x3839, 0x4626, [0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05]);
const DXGI_GPU_PREFERENCE_MINIMUM_POWER: i32 = 1;
const DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE: i32 = 2;
const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
// COM vtable slots. IDXGIFactory6: IUnknown 0-2, IDXGIObject 3-6, IDXGIFactory 7-11,
// IDXGIFactory1 12-13, IDXGIFactory2 14-24, IDXGIFactory3 25, IDXGIFactory4 26-27,
// IDXGIFactory5 28, IDXGIFactory6::EnumAdapterByGpuPreference 29.
// IDXGIAdapter1: IUnknown 0-2, IDXGIObject 3-6, IDXGIAdapter 7-9, GetDesc1 10.
const SLOT_RELEASE: usize = 2;
const SLOT_ENUM_ADAPTER_BY_GPU_PREFERENCE: usize = 29;
const SLOT_GET_DESC1: usize = 10;

/// DXGI_ADAPTER_DESC1 (x64).
#[repr(C)]
struct AdapterDesc1 {
    description: [u16; 128],
    vendor: u32,
    device: u32,
    subsys: u32,
    revision: u32,
    dedicated_video: usize,
    dedicated_system: usize,
    shared_system: usize,
    luid_low: u32,
    luid_high: i32,
    flags: u32,
}
const _: () = assert!(size_of::<AdapterDesc1>() == 312);

/// Adapter LUID as (HighPart, LowPart).
pub type Luid = (i32, u32);

/// PDH instance name of an adapter, e.g. "luid_0x00000000_0x00016509_phys_0".
pub fn pdh_name(l: Luid) -> String {
    format!("luid_0x{:08X}_0x{:08X}_phys_0", l.0 as u32, l.1)
}

/// The hardware adapter Windows ranks as minimum power (the iGPU on a desktop with one).
/// LUIDs are assigned at boot, so read it fresh each session. The agent asks twice in every
/// evacuation tick; the answer is kept for `LUID_TTL`, forgotten by `forget_luids` (mode
/// entry), and re-read when the PDH adapter list stops naming it (see `read`).
/// OPTI_LEGACY_TICK=1 asks DXGI every time. Only a found adapter is kept.
pub fn low_power_luid() -> Option<Luid> {
    if crate::tick::legacy() {
        return low_power_luid_dxgi();
    }
    let mut c = LUID.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = c.get(Instant::now(), LUID_TTL) {
        return Some(*l);
    }
    let l = low_power_luid_dxgi()?;
    c.put(Instant::now(), l);
    Some(l)
}

fn low_power_luid_dxgi() -> Option<Luid> {
    adapter_desc(DXGI_GPU_PREFERENCE_MINIMUM_POWER).map(|d| (d.luid_high, d.luid_low))
}

/// The low-power adapter's LUID is re-read at its next use.
pub fn forget_luids() {
    LUID.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

const LUID_TTL: Duration = Duration::from_secs(600);
static LUID: Mutex<TtlCache<Luid>> = Mutex::new(TtlCache::new());

/// Dedicated memory of the adapter Windows ranks as high performance (the discrete GPU).
pub fn high_perf_total() -> Option<u64> {
    adapter_desc(DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE).map(|d| d.dedicated_video as u64)
}

/// The first hardware adapter in Windows' ranking for `pref`.
fn adapter_desc(pref: i32) -> Option<AdapterDesc1> {
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;
    type EnumByPref = unsafe extern "system" fn(*mut c_void, u32, i32, *const Guid, *mut *mut c_void) -> i32;
    type GetDesc1 = unsafe extern "system" fn(*mut c_void, *mut AdapterDesc1) -> i32;
    let _s = crate::trace::span(crate::trace::Stage::Dxgi);
    // SAFETY: standard COM calls through the documented vtable layouts above; every
    // object obtained is released exactly once.
    unsafe {
        let mut f: *mut c_void = null_mut();
        if CreateDXGIFactory1(&IID_IDXGI_FACTORY6, &mut f) < 0 || f.is_null() {
            return None; // IDXGIFactory6 needs Windows 10 1803+
        }
        let fvt = *(f as *const *const usize);
        let enum_by_pref: EnumByPref = transmute(*fvt.add(SLOT_ENUM_ADAPTER_BY_GPU_PREFERENCE));
        let release_f: Release = transmute(*fvt.add(SLOT_RELEASE));
        let mut a: *mut c_void = null_mut();
        let mut out = None;
        if enum_by_pref(f, 0, pref, &IID_IDXGI_ADAPTER1, &mut a) >= 0 && !a.is_null() {
            let avt = *(a as *const *const usize);
            let get_desc1: GetDesc1 = transmute(*avt.add(SLOT_GET_DESC1));
            let release_a: Release = transmute(*avt.add(SLOT_RELEASE));
            let mut d: AdapterDesc1 = zeroed();
            if get_desc1(a, &mut d) >= 0 && d.flags & DXGI_ADAPTER_FLAG_SOFTWARE == 0 {
                out = Some(d);
            }
            release_a(a);
        }
        release_f(f);
        out
    }
}

pub struct Vram {
    /// Instance name of the discrete adapter, e.g. "luid_0x00000001_0x5FD4E761_phys_0".
    pub adapter: String,
    pub adapter_used: u64,
    /// (pid, dedicated bytes on the discrete adapter), sorted by pid.
    pub per_pid: Vec<(u32, u64)>,
    /// (pid, dedicated bytes on every other adapter), sorted by pid.
    pub elsewhere: Vec<(u32, u64)>,
}

fn lookup(v: &[(u32, u64)], pid: u32) -> u64 {
    match v.binary_search_by_key(&pid, |e| e.0) {
        Ok(i) => v[i].1,
        Err(_) => 0,
    }
}

impl Vram {
    /// Dedicated bytes on the discrete GPU.
    pub fn of(&self, pid: u32) -> u64 {
        lookup(&self.per_pid, pid)
    }
    /// Dedicated bytes on other adapters (the iGPU).
    pub fn off(&self, pid: u32) -> u64 {
        lookup(&self.elsewhere, pid)
    }
}

fn read_array(counter: isize, buf: &mut Vec<u64>, out: &mut Vec<(String, i64)>) -> Result<(), String> {
    out.clear();
    let (mut size, mut count) = (0u32, 0u32);
    let r = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, std::ptr::null_mut()) };
    if r != PDH_MORE_DATA {
        return Err(format!("PdhGetFormattedCounterArrayW (size) failed: 0x{r:08X}"));
    }
    buf.clear();
    buf.resize(size as usize / 8 + 1, 0);
    let r = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_LARGE, &mut size, &mut count, buf.as_mut_ptr().cast()) };
    if r != 0 {
        return Err(format!("PdhGetFormattedCounterArrayW failed: 0x{r:08X}"));
    }
    let items = buf.as_ptr() as *const Item;
    for k in 0..count as usize {
        // SAFETY: PDH wrote `count` items followed by their name strings into buf.
        let it = unsafe { &*items.add(k) };
        // 0 = valid, 1 = new data (also valid); anything else is an error status
        if it.status > 1 || it.name.is_null() {
            continue;
        }
        let mut n = 0;
        while unsafe { *it.name.add(n) } != 0 {
            n += 1;
        }
        let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(it.name, n) });
        out.push((name, it.value));
    }
    Ok(())
}

/// Whether the PDH adapter list (instance names) names the adapter `low` (None: nothing to name).
fn names_adapter(items: &[(String, i64)], low: Option<&str>) -> bool {
    low.is_none_or(|l| items.iter().any(|e| e.0.eq_ignore_ascii_case(l)))
}

/// Sorts by pid and merges duplicate pids (one process can use several adapters).
fn merge(v: &mut Vec<(u32, u64)>) {
    v.sort_unstable();
    v.dedup_by(|b, a| {
        if a.0 == b.0 {
            a.1 += b.1;
            true
        } else {
            false
        }
    });
}

/// Reads per-process dedicated VRAM, split between the adapter that uses the most
/// dedicated memory (the discrete GPU on a desktop with an iGPU) and all others.
pub fn read() -> Result<Vram, String> {
    let _s = crate::trace::span(crate::trace::Stage::Pdh);
    let mut q = 0isize;
    let r = unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut q) };
    if r != 0 {
        return Err(format!("PdhOpenQueryW failed: 0x{r:08X}"));
    }
    let result = (|| {
        let (mut ca, mut cp) = (0isize, 0isize);
        let pa = wide(r"\GPU Adapter Memory(*)\Dedicated Usage");
        let pp = wide(r"\GPU Process Memory(*)\Dedicated Usage");
        let r = unsafe { PdhAddEnglishCounterW(q, pa.as_ptr(), 0, &mut ca) };
        if r != 0 {
            return Err(format!("GPU counters unavailable: 0x{r:08X}"));
        }
        let r = unsafe { PdhAddEnglishCounterW(q, pp.as_ptr(), 0, &mut cp) };
        if r != 0 {
            return Err(format!("GPU process counters unavailable: 0x{r:08X}"));
        }
        let r = unsafe { PdhCollectQueryData(q) };
        if r != 0 {
            return Err(format!("PdhCollectQueryData failed: 0x{r:08X}"));
        }
        let mut buf = Vec::new();
        let mut items = Vec::new();
        read_array(ca, &mut buf, &mut items)?;
        // The discrete GPU: the busiest adapter that isn't the low-power one, so moving
        // apps onto the iGPU can never make the iGPU look like the discrete GPU.
        let mut low = low_power_luid().map(pdh_name);
        // a kept LUID that the adapter list doesn't name is stale (a driver reset hands out new
        // ones): read it again
        if !crate::tick::legacy() && !names_adapter(&items, low.as_deref()) {
            forget_luids();
            low = low_power_luid().map(pdh_name);
        }
        let not_low = |e: &&(String, i64)| low.as_ref().is_none_or(|l| !e.0.eq_ignore_ascii_case(l));
        let (adapter, used) = items
            .iter()
            .filter(not_low)
            .max_by_key(|e| e.1)
            .or_else(|| items.iter().max_by_key(|e| e.1))
            .map(|e| (e.0.clone(), e.1.max(0) as u64))
            .ok_or("no GPU adapters reported")?;
        read_array(cp, &mut buf, &mut items)?;
        let (mut per_pid, mut elsewhere) = (Vec::new(), Vec::new());
        for (name, v) in &items {
            if *v <= 0 {
                continue;
            }
            // "pid_1234_luid_0x..._phys_0" ends with the adapter's instance name
            let digits = name.strip_prefix("pid_").and_then(|s| s.split('_').next());
            let Some(pid) = digits.and_then(|d| d.parse::<u32>().ok()) else { continue };
            let on_dgpu = name.len() >= adapter.len() && name[name.len() - adapter.len()..].eq_ignore_ascii_case(&adapter);
            if on_dgpu { &mut per_pid } else { &mut elsewhere }.push((pid, *v as u64));
        }
        merge(&mut per_pid);
        merge(&mut elsewhere);
        Ok(Vram { adapter, adapter_used: used, per_pid, elsewhere })
    })();
    unsafe { PdhCloseQuery(q) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdh_names_match_the_counter_format() {
        assert_eq!(pdh_name((0, 0x16509)), "luid_0x00000000_0x00016509_phys_0");
        assert_eq!(pdh_name((1, 0x5FD4_E761)), "luid_0x00000001_0x5FD4E761_phys_0");
    }

    #[test]
    fn a_kept_luid_is_stale_when_the_adapter_list_no_longer_names_it() {
        let items = vec![("luid_0x00000000_0x0001A2B3_phys_0".to_string(), 5), ("luid_0x00000001_0x5FD4E761_phys_0".to_string(), 9)];
        assert!(names_adapter(&items, Some(&pdh_name((0, 0x1A2B3))))); // hex digits compare without case
        assert!(names_adapter(&items, Some("LUID_0X00000000_0X0001A2B3_PHYS_0")));
        assert!(!names_adapter(&items, Some(&pdh_name((0, 0x1A2B4)))));
        assert!(names_adapter(&items, None)); // no iGPU found: nothing to check
        assert!(!names_adapter(&[], Some("luid_0x00000000_0x00000001_phys_0")));
    }

    #[test]
    fn merge_sums_one_pid_across_adapters() {
        let mut v = vec![(9, 1), (3, 5), (9, 2)];
        merge(&mut v);
        assert_eq!(v, vec![(3, 5), (9, 3)]);
    }

    /// Live: on this PC the minimum-power adapter must be the iGPU, not the discrete GPU.
    #[test]
    fn low_power_adapter_is_not_the_discrete_gpu() {
        let (Some(l), Ok(v)) = (low_power_luid(), read()) else { return };
        assert!(!pdh_name(l).eq_ignore_ascii_case(&v.adapter), "{} is the discrete GPU", pdh_name(l));
    }
}
