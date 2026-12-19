//! `OPTI_TRACE=1` (default off): where the agent's 15 s tick spends its time.
//!
//! A tick is timed as a whole and per stage with QueryPerformanceCounter (wall time) and
//! GetThreadTimes (kernel and user CPU of the agent's thread, which runs the tick). The last
//! 512 ticks are kept in a ring; `dump` writes p50 / p95 / max per stage to agent.log when the
//! agent exits. A stage can run several times in a tick (`calls` counts them); nested stages
//! are each counted in full (`Refresh` contains `Snapshot` and `Detect`).
//!
//! Off, every call is one atomic load and a branch: no allocation, no syscall. Work on other
//! threads (the sweep's worker) is not traced; it shows in the process's CPU time instead.
//! GetThreadTimes moves in clock-interrupt steps (about 1 to 16 ms), so read kernel/user of a
//! small stage as a statistic over many ticks, never tick by tick. Wall time is exact.

use std::cell::RefCell;
use std::sync::OnceLock;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryPerformanceCounter(v: *mut i64) -> i32;
    fn QueryPerformanceFrequency(v: *mut i64) -> i32;
    fn GetCurrentThread() -> isize;
    fn GetThreadTimes(h: isize, create: *mut i64, exit: *mut i64, kernel: *mut i64, user: *mut i64) -> i32;
}

/// The places the tick is timed at.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    /// The whole tick.
    Tick,
    Evacuate,
    /// The GPU part of the evacuation (PDH, windows, per-process loops).
    GpuPart,
    Services,
    Sound,
    Apply,
    NoteFg,
    NoteCpu,
    /// check_bloat on the UI thread (the worker it starts is not traced).
    Bloat,
    /// `Agent::refresh`: snapshot + detect + apps in a call + classifier.
    Refresh,
    /// One NtQuerySystemInformation process snapshot.
    Snapshot,
    Detect,
    /// One registry sweep for apps in a call (a cache hit is not counted).
    InCall,
    /// One PDH query.
    Pdh,
    /// One DXGI factory.
    Dxgi,
    /// One Core Audio walk.
    Audio,
    /// One image-path lookup by pid (counted, not timed).
    ImagePath,
}

pub const STAGES: usize = Stage::ImagePath as usize + 1;
const NAMES: [&str; STAGES] = [
    "tick", "evacuate", "gpu_part", "services", "sound", "apply", "note_fg", "note_cpu", "bloat", "refresh", "snapshot",
    "detect", "in_call", "pdh", "dxgi", "audio", "image_path",
];
/// Ticks kept.
const RING: usize = 512;

/// What one stage cost in one tick (microseconds; kernel and user are this thread's CPU).
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Cell {
    calls: u32,
    wall: u32,
    kernel: u32,
    user: u32,
}

struct Ring {
    rows: Vec<[Cell; STAGES]>,
    next: usize,
    len: usize,
}

impl Ring {
    fn new() -> Ring {
        Ring { rows: vec![[Cell::default(); STAGES]; RING], next: 0, len: 0 }
    }

    fn push(&mut self, row: [Cell; STAGES]) {
        self.rows[self.next] = row;
        self.next = (self.next + 1) % RING;
        self.len = (self.len + 1).min(RING);
    }

    /// (p50, p95, max) of `f` of stage `s` over the ticks kept.
    fn stats(&self, s: usize, f: impl Fn(&Cell) -> u32, scratch: &mut Vec<u32>) -> (u32, u32, u32) {
        scratch.clear();
        // rows 0..len hold the ticks kept (the ring fills from 0, then overwrites the oldest)
        scratch.extend(self.rows[..self.len].iter().map(|r| f(&r[s])));
        scratch.sort_unstable();
        (percentile(scratch, 50), percentile(scratch, 95), scratch.last().copied().unwrap_or(0))
    }
}

/// Nearest-rank percentile of an ascending slice (0 when empty).
fn percentile(sorted: &[u32], p: usize) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(p * sorted.len()).div_ceil(100).clamp(1, sorted.len()) - 1]
}

struct Tr {
    ring: Ring,
    cur: [Cell; STAGES],
    active: bool,
    /// QueryPerformanceFrequency.
    freq: i64,
    t0: (i64, i64, i64),
}

thread_local! {
    static TR: RefCell<Option<Tr>> = const { RefCell::new(None) };
}

/// Whether `OPTI_TRACE=1` was set when the agent started.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("OPTI_TRACE").is_some_and(|v| v == "1"))
}

/// (QPC counts, kernel, user) now; kernel and user are 100 ns units of this thread.
fn now() -> (i64, i64, i64) {
    let (mut q, mut c, mut e, mut k, mut u) = (0i64, 0i64, 0i64, 0i64, 0i64);
    // SAFETY: plain out-parameters; GetCurrentThread is a pseudo-handle that needs no closing.
    unsafe {
        QueryPerformanceCounter(&mut q);
        GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u);
    }
    (q, k, u)
}

fn us(delta: i64, per_sec: i64) -> u32 {
    (delta.max(0).saturating_mul(1_000_000) / per_sec.max(1)).min(u32::MAX as i64) as u32
}

fn add(c: &mut Cell, from: (i64, i64, i64), to: (i64, i64, i64), freq: i64) {
    c.calls = c.calls.saturating_add(1);
    c.wall = c.wall.saturating_add(us(to.0 - from.0, freq));
    c.kernel = c.kernel.saturating_add(us(to.1 - from.1, 10_000_000));
    c.user = c.user.saturating_add(us(to.2 - from.2, 10_000_000));
}

/// Starts recording a tick (the agent's UI thread).
pub fn begin_tick() {
    if !on() {
        return;
    }
    TR.with(|t| {
        let mut t = t.borrow_mut();
        let tr = t.get_or_insert_with(|| {
            let mut freq = 0i64;
            // SAFETY: plain out-parameter.
            unsafe { QueryPerformanceFrequency(&mut freq) };
            Tr { ring: Ring::new(), cur: [Cell::default(); STAGES], active: false, freq, t0: (0, 0, 0) }
        });
        tr.cur = [Cell::default(); STAGES];
        tr.active = true;
        tr.t0 = now();
    });
}

/// Ends the tick and keeps its row.
pub fn end_tick() {
    if !on() {
        return;
    }
    let end = now();
    TR.with(|t| {
        if let Some(tr) = t.borrow_mut().as_mut().filter(|tr| tr.active) {
            let mut whole = Cell::default();
            add(&mut whole, tr.t0, end, tr.freq);
            tr.cur[Stage::Tick as usize] = whole;
            let row = tr.cur;
            tr.ring.push(row);
            tr.active = false;
        }
    });
}

/// Times a stage until dropped. Inert off, and outside a tick.
pub struct Span {
    stage: u8,
    from: (i64, i64, i64),
}

const INERT: u8 = u8::MAX;

pub fn span(s: Stage) -> Span {
    if !on() || !TR.with(|t| t.try_borrow().is_ok_and(|t| t.as_ref().is_some_and(|tr| tr.active))) {
        return Span { stage: INERT, from: (0, 0, 0) };
    }
    Span { stage: s as u8, from: now() }
}

impl Drop for Span {
    fn drop(&mut self) {
        if self.stage == INERT {
            return;
        }
        let end = now();
        TR.with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                if let Some(tr) = t.as_mut().filter(|tr| tr.active) {
                    let freq = tr.freq;
                    add(&mut tr.cur[self.stage as usize], self.from, end, freq);
                }
            }
        });
    }
}

/// Counts one event of a stage (no timing): for calls too small to time one by one.
pub fn count(s: Stage) {
    if !on() {
        return;
    }
    TR.with(|t| {
        if let Ok(mut t) = t.try_borrow_mut() {
            if let Some(tr) = t.as_mut().filter(|tr| tr.active) {
                let c = &mut tr.cur[s as usize].calls;
                *c = c.saturating_add(1);
            }
        }
    });
}

/// Writes p50 / p95 / max per stage through `out` (one line each). Nothing when off or empty.
pub fn dump(out: &mut dyn FnMut(&str)) {
    if !on() {
        return;
    }
    TR.with(|t| {
        let t = t.borrow();
        let Some(tr) = t.as_ref().filter(|tr| tr.ring.len > 0) else { return };
        out(&format!(
            "trace: {} ticks (ring of {RING}), OPTI_LEGACY_TICK={}; per tick, p50 / p95 / max",
            tr.ring.len,
            crate::tick::legacy() as u8
        ));
        let mut scratch = Vec::with_capacity(RING);
        for (s, name) in NAMES.iter().enumerate() {
            let (c50, _, cmax) = tr.ring.stats(s, |c| c.calls, &mut scratch);
            if cmax == 0 {
                continue;
            }
            if s == Stage::ImagePath as usize {
                out(&format!("trace {name:<10} calls {c50} / - / {cmax}"));
                continue;
            }
            let (w50, w95, wmax) = tr.ring.stats(s, |c| c.wall, &mut scratch);
            let (k50, k95, kmax) = tr.ring.stats(s, |c| c.kernel, &mut scratch);
            let (u50, u95, umax) = tr.ring.stats(s, |c| c.user, &mut scratch);
            out(&format!(
                "trace {name:<10} calls {c50} / - / {cmax} | wall us {w50} / {w95} / {wmax} | kernel us {k50} / {k95} / {kmax} | user us {u50} / {u95} / {umax}"
            ));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_the_nearest_rank() {
        let v: Vec<u32> = (1..=100).collect();
        assert_eq!(percentile(&v, 50), 50);
        assert_eq!(percentile(&v, 95), 95);
        assert_eq!(percentile(&v, 100), 100);
        assert_eq!(percentile(&[7], 50), 7);
        assert_eq!(percentile(&[], 95), 0);
        assert_eq!(percentile(&[1, 2, 3], 95), 3);
    }

    #[test]
    fn the_ring_keeps_the_last_512_ticks() {
        let mut r = Ring::new();
        let mut scratch = Vec::new();
        for i in 0..600u32 {
            let mut row = [Cell::default(); STAGES];
            row[Stage::Apply as usize] = Cell { calls: 1, wall: i, kernel: 0, user: 0 };
            r.push(row);
        }
        assert_eq!(r.len, RING);
        // ticks 88..=599 remain: min 88, max 599, median 343
        let (p50, p95, max) = r.stats(Stage::Apply as usize, |c| c.wall, &mut scratch);
        assert_eq!(max, 599);
        assert_eq!(scratch[0], 88);
        assert_eq!(p50, 88 + 255);
        assert_eq!(p95, 88 + 486);
    }

    #[test]
    fn a_half_filled_ring_only_counts_what_was_recorded() {
        let mut r = Ring::new();
        let mut scratch = Vec::new();
        for i in 1..=10u32 {
            let mut row = [Cell::default(); STAGES];
            row[Stage::Sound as usize].wall = i * 100;
            r.push(row);
        }
        let (p50, _, max) = r.stats(Stage::Sound as usize, |c| c.wall, &mut scratch);
        assert_eq!((p50, max, scratch.len()), (500, 1000, 10));
    }

    #[test]
    fn microsecond_conversion_saturates_and_never_goes_negative() {
        assert_eq!(us(10_000_000, 10_000_000), 1_000_000);
        assert_eq!(us(-5, 10_000_000), 0);
        assert_eq!(us(i64::MAX, 1), u32::MAX);
    }

    #[test]
    fn spans_are_inert_when_off() {
        // OPTI_TRACE is not set in the test environment
        if !on() {
            let _s = span(Stage::Apply);
            count(Stage::ImagePath);
            begin_tick();
            end_tick();
            let mut n = 0;
            dump(&mut |_| n += 1);
            assert_eq!(n, 0);
        }
    }
}
