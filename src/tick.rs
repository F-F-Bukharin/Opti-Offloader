//! Cost control for the agent's 15 s tick. Everything here is switched by one variable:
//! `OPTI_LEGACY_TICK=1` (read once, at start) restores the old per-tick path everywhere.
//!
//! What the tick used to repeat, and what it does now:
//! - two process snapshots (evacuate, then apply): one, shared (`snap_shareable`);
//! - image path -> game / Windows / package verdict for every process, every snapshot:
//!   once per (pid, create time) (`PathMemo`);
//! - the GPU half of the evacuation: only when it can change something (`gpu_part_due`);
//! - registry sweep for apps in a call, DXGI adapter LUIDs: reused for a while (`TtlCache`);
//! - the idle-app sweep's worker (a fresh snapshot, 2 x 385 image paths, a thread) in Aggressive
//!   even when nothing can be closed: skipped by `Pre::any_candidate`.
//!
//! The decisions are plain functions of plain data, so they are tested without Windows.

use crate::prefs::{Choice, Prefs};
use crate::rules::{Classifier, Config, contains, eq_name};
use crate::sys::{Table, image_path};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `OPTI_LEGACY_TICK=1`: every item below is off and the old code runs.
pub fn legacy() -> bool {
    static LEGACY: OnceLock<bool> = OnceLock::new();
    *LEGACY.get_or_init(|| std::env::var_os("OPTI_LEGACY_TICK").is_some_and(|v| v == "1"))
}

// ---- a value that is reused for a while ----

/// A value kept for a while after it was stored. Time is passed in, so tests need no sleep.
pub struct TtlCache<T> {
    at: Option<Instant>,
    val: Option<T>,
}

impl<T> TtlCache<T> {
    pub const fn new() -> Self {
        TtlCache { at: None, val: None }
    }

    /// The value, if it was stored less than `ttl` before `now`.
    pub fn get(&self, now: Instant, ttl: Duration) -> Option<&T> {
        match (self.at, &self.val) {
            (Some(at), Some(v)) if now.saturating_duration_since(at) < ttl => Some(v),
            _ => None,
        }
    }

    pub fn put(&mut self, now: Instant, v: T) {
        self.at = Some(now);
        self.val = Some(v);
    }

    pub fn clear(&mut self) {
        self.at = None;
        self.val = None;
    }
}

// ---- facts read from a process's image path ----

/// What the image path of one process says. Fixed for the life of the process (the path of a
/// (pid, create time) never changes), so it is read once; `config_fp` says when the config
/// that the verdicts depend on has changed.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct PathFacts {
    /// Under a [game-paths] folder and not a [not-games] exe.
    pub game: bool,
    /// Under the Windows folder.
    pub in_windows: bool,
    /// Under an [essential] install folder (a line with a `\`).
    pub kept_path: bool,
    /// A Store / MSIX app (under \windowsapps\).
    pub packaged: bool,
    /// A Git Bash / MSYS2 / Cygwin tool.
    pub unix_tool: bool,
}

/// `path` is an NT path (as `image_path` returns); `win` is the Windows folder's NT path,
/// lowercase, with a trailing backslash.
pub fn facts_of(cfg: &Config, path: &[u16], win: &[u16]) -> PathFacts {
    PathFacts {
        game: cfg.is_game(path),
        in_windows: crate::aimode::starts_ci(path, win),
        kept_path: cfg.essential_paths.iter().any(|x| contains(path, x)),
        packaged: contains(path, r"\windowsapps\"),
        unix_tool: [r"\git\usr\bin\", r"\git\mingw64\bin\", r"\msys64\", r"\cygwin"].iter().any(|d| contains(path, d)),
    }
}

fn mix(h: &mut u64, b: u8) {
    *h = (*h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
}

/// A fingerprint of the config lists `facts_of` reads. It changes when one of them does, so a
/// config reload (a new `Config` with other lists) can never be answered from the old verdicts.
pub fn config_fp(cfg: &Config) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for list in [&cfg.game_paths, &cfg.not_games, &cfg.essential_paths] {
        for s in list {
            s.bytes().for_each(|b| mix(&mut h, b));
            mix(&mut h, 0xff); // never part of UTF-8: ends a string
        }
        mix(&mut h, 0xfe); // ends a list
    }
    h
}

/// The facts of the processes seen in the last pass, sorted by pid, with their create time.
pub struct PathMemo {
    fp: u64,
    prev: Vec<(u32, i64, PathFacts)>,
    next: Vec<(u32, i64, PathFacts)>,
}

impl PathMemo {
    pub const fn new() -> Self {
        PathMemo { fp: 0, prev: Vec::new(), next: Vec::new() }
    }

    /// Fills `out[i]` with the facts of process `i` of `t`. A process seen in the last pass
    /// (same pid and create time) is answered from memory; others go to `compute(pid)`, whose
    /// None (the process is gone, or a system pid) gives default facts and is not remembered.
    /// What is not in `t` any more is forgotten, so the memo never outgrows the process list.
    pub fn pass(&mut self, fp: u64, t: &Table, out: &mut Vec<PathFacts>, mut compute: impl FnMut(u32) -> Option<PathFacts>) {
        if fp != self.fp {
            self.prev.clear();
            self.fp = fp;
        }
        out.clear();
        self.next.clear();
        for p in &t.procs {
            let f = match self.prev.binary_search_by_key(&p.pid, |e| e.0) {
                Ok(k) if self.prev[k].1 == p.create => self.prev[k].2,
                _ => match compute(p.pid) {
                    Some(f) => f,
                    None => {
                        out.push(PathFacts::default());
                        continue;
                    }
                },
            };
            out.push(f);
            self.next.push((p.pid, p.create, f));
        }
        self.next.sort_unstable_by_key(|e| e.0); // pids are unique in one snapshot
        std::mem::swap(&mut self.prev, &mut self.next);
    }
}

static PATHS: Mutex<PathMemo> = Mutex::new(PathMemo::new());

/// The Windows folder's NT path, read once.
fn win_prefix() -> &'static [u16] {
    static WIN: OnceLock<Vec<u16>> = OnceLock::new();
    WIN.get_or_init(crate::aimode::windows_nt_prefix)
}

/// `PathFacts` of every process of `t` (aligned with `t.procs`), reading an image path only for
/// processes not seen in the last pass. Shared by the agent and its workers.
pub fn facts(cfg: &Config, t: &Table, path: &mut Vec<u16>, out: &mut Vec<PathFacts>) {
    let win = win_prefix();
    let fp = config_fp(cfg);
    let mut m = PATHS.lock().unwrap_or_else(|e| e.into_inner());
    m.pass(fp, t, out, |pid| (pid > 4 && image_path(pid, path)).then(|| facts_of(cfg, path, win)));
}

// ---- decisions ----

/// The GPU half of the evacuation runs at least this often.
pub const GPU_PART_EVERY: Duration = Duration::from_secs(90);

/// Whether the GPU half of the evacuation (VRAM counters, windows, the per-process loops) can
/// change anything now: on mode entry; while an app started from Explorer is young enough to be
/// restarted onto the iGPU (it is looked at every tick, as before, until it ages out or is
/// restarted); and otherwise only every `GPU_PART_EVERY`, because what is left, apps that have
/// grown a dGPU footprint, only gets an iGPU preference that applies at the app's next start.
pub fn gpu_part_due(forced: bool, since_last: Option<Duration>, young_candidate: bool) -> bool {
    forced || young_candidate || since_last.is_none_or(|d| d >= GPU_PART_EVERY)
}

/// How old a snapshot may be and still be the tick's.
pub const SNAP_SHARE_MAX: Duration = Duration::from_millis(750);

/// Whether `apply` (and the services check) may use the snapshot the tick's evacuation took.
pub fn snap_shareable(in_tick: bool, age: Option<Duration>) -> bool {
    in_tick && age.is_some_and(|a| a <= SNAP_SHARE_MAX)
}

/// An audio reading this young is the tick's.
pub const AUDIO_SHARE: Duration = Duration::from_secs(2);

/// Whether an idle-app sweep with these limits could close an app that was `age_s` old and last
/// in front `used_s` ago (None: not seen in front). The same arithmetic as `aimode::close_idle`,
/// for one app's root process; it never says no where the sweep would say yes.
pub fn sweep_may_kill(choice: Choice, age_s: u64, used_s: Option<u64>, bloat_idle_s: u64, apps_idle_s: Option<u64>) -> bool {
    let need = match choice {
        Choice::StayClosed => bloat_idle_s,
        Choice::Auto | Choice::Relaunch => apps_idle_s.unwrap_or(u64::MAX),
        Choice::NeverClose => return false,
    };
    need != u64::MAX && age_s >= need && used_s.is_none_or(|u| u >= need)
}

/// What the Aggressive sweep's pre-check looks at. Passive and Normal have their own, cruder
/// pre-check in `Agent::check_bloat`; this one has to be exact, because Aggressive closes any
/// app, not just known bloat: it may only say "nothing to close" when `aimode::plan` would
/// select nothing.
pub struct Pre<'a> {
    pub cfg: &'a Config,
    pub prefs: &'a Prefs,
    pub c: &'a Classifier,
    pub t: &'a Table,
    /// Aligned with `t`.
    pub facts: &'a [PathFacts],
    pub session: u32,
    pub me: u32,
    /// FILETIME now.
    pub now: i64,
    pub game_launchers: &'a [String],
    pub used: &'a [(String, u64)],
    pub busy: &'a [String],
    pub bloat_idle: u64,
    pub apps_idle: Option<u64>,
}

/// Our own exes, which `aimode::plan` never selects.
const OURS: [&str; 3] = ["opti-loader.exe", "opti-offloader.exe", "kill-optimizer.exe"];

impl Pre<'_> {
    /// Whether some process could be the root of an app the sweep would close. Each test is a
    /// necessary condition of `plan` selecting that app and `close_idle` keeping it, read from
    /// the snapshot and the path facts, so a "no" means the worker would find nothing. (One
    /// difference, in the log only: an app that is busy is not reported as "spared".) Without
    /// facts it answers yes.
    pub fn any_candidate(&self) -> bool {
        let (t, n) = (self.t, self.t.procs.len());
        if self.facts.len() != n {
            return true;
        }
        let floor = self.bloat_idle.min(self.apps_idle.unwrap_or(u64::MAX));
        (0..n).any(|i| {
            let p = t.procs[i];
            if p.session != self.session || p.pid <= 4 || p.pid == self.me {
                return false;
            }
            let age = ((self.now - p.create).max(0) / 10_000_000) as u64;
            if age < floor {
                return false;
            }
            // Windows' own, an [essential] folder, a Unix tool, a game: never closed
            let f = self.facts[i];
            if f.in_windows || f.kept_path || f.unix_tool || f.game {
                return false;
            }
            // only a top-level app is closed: its parent is gone, part of Windows, or a service's
            if let Some(pi) = self.c.parent(t, i) {
                if t.procs[pi].session == self.session && !self.facts[pi].in_windows {
                    return false;
                }
            }
            let name = t.name(i);
            if Config::listed(&self.cfg.protect, name)
                || Config::listed(&self.cfg.ai, name)
                || crate::aimode::CONSOLE.iter().any(|s| eq_name(name, s))
                || OURS.iter().any(|s| eq_name(name, s))
            {
                return false;
            }
            let n = String::from_utf16_lossy(name).to_ascii_lowercase();
            // in use (audible, busy, the running game's launcher and what it started)
            if self.busy.contains(&n) || self.game_launchers.contains(&n) {
                return false;
            }
            let used = self.used.iter().find(|(u, _)| *u == n).map(|e| e.1);
            sweep_may_kill(self.prefs.choice(self.cfg, &n), age, used, self.bloat_idle, self.apps_idle)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{Mode, Session, parse};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    const WIN: &str = r"\device\harddiskvolume3\windows\";

    fn cfg() -> Config {
        parse(
            "[game-paths]\n\\steamapps\\common\\\n[not-games]\nsteamwebhelper.exe\n[essential]\n\\imput\\helium\\application\\\nnzxt cam.exe\n\
             [protect]\naudiodg.exe\n[ai]\nbionic.exe\n",
        )
        .unwrap()
    }

    #[test]
    fn ttl_cache_expires_and_clears() {
        let t0 = Instant::now();
        let mut c = TtlCache::new();
        assert!(c.get(t0, Duration::from_secs(5)).is_none());
        c.put(t0, 7);
        assert_eq!(c.get(t0 + Duration::from_millis(4999), Duration::from_secs(5)), Some(&7));
        assert!(c.get(t0 + Duration::from_secs(5), Duration::from_secs(5)).is_none());
        // a clock that reads earlier than the stamp is a hit, not a panic
        assert_eq!(c.get(t0.checked_sub(Duration::from_secs(1)).unwrap_or(t0), Duration::from_secs(5)), Some(&7));
        c.clear();
        assert!(c.get(t0, Duration::from_secs(5)).is_none());
    }

    #[test]
    fn facts_read_the_path() {
        let c = cfg();
        let win = w(WIN);
        let f = |p: &str| facts_of(&c, &w(p), &win);
        let game = f(r"\Device\HarddiskVolume3\Program Files (x86)\Steam\steamapps\common\Deadlock\game\bin\win64\project8.exe");
        assert!(game.game && !game.in_windows && !game.packaged);
        // a [not-games] exe under a game folder is not a game
        assert!(!f(r"\Device\HarddiskVolume3\Steam\steamapps\common\x\steamwebhelper.exe").game);
        let sys = f(r"\Device\HarddiskVolume3\Windows\System32\svchost.exe");
        assert!(sys.in_windows && !sys.game);
        assert!(f(r"\Device\HarddiskVolume3\Program Files\WindowsApps\Claude_1.0\Claude.exe").packaged);
        assert!(f(r"\Device\HarddiskVolume3\Program Files\Git\usr\bin\bash.exe").unix_tool);
        assert!(f(r"\Device\HarddiskVolume3\Users\x\Imput\Helium\Application\chrome.exe").kept_path);
        assert_eq!(f(r"\Device\HarddiskVolume3\Users\x\AppData\Local\Zen\zen.exe"), PathFacts::default());
    }

    #[test]
    fn the_fingerprint_follows_the_lists_facts_read() {
        let a = cfg();
        let same = cfg();
        assert_eq!(config_fp(&a), config_fp(&same));
        let mut b = cfg();
        b.game_paths.push("\\epic games\\".into());
        assert_ne!(config_fp(&a), config_fp(&b));
        let mut c = cfg();
        c.not_games.push("x.exe".into());
        assert_ne!(config_fp(&a), config_fp(&c));
        let mut d = cfg();
        d.essential_paths.clear();
        assert_ne!(config_fp(&a), config_fp(&d));
        // a string moved from one list to the next is a different config
        let mut e = cfg();
        let moved = e.game_paths.pop().unwrap();
        e.not_games.insert(0, moved);
        assert_ne!(config_fp(&a), config_fp(&e));
        // lists the facts don't read don't matter
        let mut f = cfg();
        f.protect.push("other.exe".into());
        assert_eq!(config_fp(&a), config_fp(&f));
    }

    fn table(rows: &[(u32, i64)]) -> Table {
        let mut t = Table::default();
        for &(pid, create) in rows {
            t.push(pid, 0, create, 0, &w("x.exe"));
        }
        t
    }

    fn game(g: bool) -> PathFacts {
        PathFacts { game: g, ..PathFacts::default() }
    }

    #[test]
    fn a_process_is_looked_up_once_for_as_long_as_it_lives() {
        let mut m = PathMemo::new();
        let mut out = Vec::new();
        let mut asked: Vec<u32> = Vec::new();
        let t = table(&[(10, 100), (20, 200), (30, 300)]);
        m.pass(1, &t, &mut out, |pid| {
            asked.push(pid);
            Some(game(pid == 20))
        });
        assert_eq!(asked, [10, 20, 30]);
        assert_eq!(out.iter().map(|f| f.game).collect::<Vec<_>>(), [false, true, false]);
        // the same processes again, in another order, plus a new one: only the new one is asked
        asked.clear();
        let t = table(&[(30, 300), (40, 400), (10, 100), (20, 200)]);
        m.pass(1, &t, &mut out, |pid| {
            asked.push(pid);
            Some(game(true))
        });
        assert_eq!(asked, [40]);
        assert_eq!(out.iter().map(|f| f.game).collect::<Vec<_>>(), [false, true, false, true]);
    }

    #[test]
    fn a_reused_pid_is_a_new_process() {
        let mut m = PathMemo::new();
        let mut out = Vec::new();
        m.pass(1, &table(&[(10, 100)]), &mut out, |_| Some(game(true)));
        assert!(out[0].game);
        let mut asked = 0;
        m.pass(1, &table(&[(10, 999)]), &mut out, |_| {
            asked += 1;
            Some(game(false))
        });
        assert_eq!(asked, 1);
        assert!(!out[0].game);
    }

    #[test]
    fn exited_processes_are_forgotten_and_failures_are_retried() {
        let mut m = PathMemo::new();
        let mut out = Vec::new();
        m.pass(1, &table(&[(10, 100), (20, 200)]), &mut out, |pid| (pid == 10).then(|| game(true)));
        // 20 failed (default facts, not remembered); 10 is remembered
        assert_eq!(out, [game(true), PathFacts::default()]);
        let mut asked: Vec<u32> = Vec::new();
        m.pass(1, &table(&[(20, 200)]), &mut out, |pid| {
            asked.push(pid);
            Some(game(false))
        });
        assert_eq!(asked, [20]);
        assert_eq!(m.prev.len(), 1);
        // 10 left the list: when it comes back (same pid, same create time) it is asked again
        m.pass(1, &table(&[(10, 100), (20, 200)]), &mut out, |pid| {
            asked.push(pid);
            Some(game(true))
        });
        assert_eq!(asked, [20, 10]);
    }

    #[test]
    fn a_changed_config_drops_every_remembered_verdict() {
        let mut m = PathMemo::new();
        let mut out = Vec::new();
        let t = table(&[(10, 100), (20, 200)]);
        m.pass(1, &t, &mut out, |_| Some(game(true)));
        let mut asked = 0;
        m.pass(1, &t, &mut out, |_| {
            asked += 1;
            Some(game(true))
        });
        assert_eq!(asked, 0);
        m.pass(2, &t, &mut out, |_| {
            asked += 1;
            Some(game(false))
        });
        assert_eq!(asked, 2);
        assert!(out.iter().all(|f| !f.game));
    }

    #[test]
    fn the_gpu_half_runs_on_mode_entry_young_apps_and_every_90_s() {
        let s = Duration::from_secs;
        assert!(gpu_part_due(true, Some(s(1)), false)); // mode just changed
        assert!(gpu_part_due(false, None, false)); // never ran
        assert!(gpu_part_due(false, Some(s(15)), true)); // a young app could still be restarted
        assert!(!gpu_part_due(false, Some(s(15)), false));
        assert!(!gpu_part_due(false, Some(s(89)), false));
        assert!(gpu_part_due(false, Some(s(90)), false));
    }

    #[test]
    fn a_snapshot_is_shared_only_inside_the_tick_and_only_while_fresh() {
        let ms = Duration::from_millis;
        assert!(snap_shareable(true, Some(ms(100))));
        assert!(snap_shareable(true, Some(ms(750))));
        assert!(!snap_shareable(true, Some(ms(751))));
        assert!(!snap_shareable(true, None));
        assert!(!snap_shareable(false, Some(ms(1))));
    }

    #[test]
    fn the_sweep_arithmetic_matches_close_idle() {
        use Choice::*;
        // Aggressive: bloat 30 s, any other app 300 s
        let may = |c, age, used| sweep_may_kill(c, age, used, 30, Some(300));
        assert!(may(StayClosed, 30, None));
        assert!(!may(StayClosed, 29, None));
        assert!(!may(StayClosed, 100, Some(29))); // in front 29 s ago
        assert!(may(StayClosed, 100, Some(30)));
        assert!(may(Auto, 300, None) && may(Relaunch, 300, Some(300)));
        assert!(!may(Auto, 299, None));
        assert!(!may(Auto, 1000, Some(299)));
        assert!(!may(NeverClose, 1_000_000, None));
        // Normal / Passive: nothing but bloat
        assert!(!sweep_may_kill(Auto, 1_000_000, None, 120, None));
        assert!(sweep_may_kill(StayClosed, 120, None, 120, None));
        // bloat closing switched off
        assert!(!sweep_may_kill(StayClosed, 1_000_000, None, u64::MAX, Some(300)));
        assert!(sweep_may_kill(Auto, 300, None, u64::MAX, Some(300)));
    }

    struct World {
        cfg: Config,
        prefs: Prefs,
        t: Table,
        facts: Vec<PathFacts>,
        c: Classifier,
        used: Vec<(String, u64)>,
        busy: Vec<String>,
        launchers: Vec<String>,
    }

    const NOW: i64 = 1_000_000 * 10_000_000;

    impl World {
        /// (pid, ppid, name, age in s, session, facts)
        fn new(rows: &[(u32, u32, &str, i64, u32, PathFacts)]) -> World {
            let mut t = Table::default();
            let mut facts = Vec::new();
            for &(pid, ppid, name, age, session, f) in rows {
                t.push(pid, ppid, NOW - age * 10_000_000, 1 << 20, &w(name));
                t.procs.last_mut().unwrap().session = session;
                facts.push(f);
            }
            let cfg = cfg();
            let mut c = Classifier::default();
            let n = t.procs.len();
            c.run(&cfg, &t, Mode::Passive, Session { game: true, ai: true }, &vec![false; n], 9999);
            World { cfg, prefs: Prefs::default(), t, facts, c, used: Vec::new(), busy: Vec::new(), launchers: Vec::new() }
        }
        fn any(&self) -> bool {
            Pre {
                cfg: &self.cfg,
                prefs: &self.prefs,
                c: &self.c,
                t: &self.t,
                facts: &self.facts,
                session: 1,
                me: 9999,
                now: NOW,
                game_launchers: &self.launchers,
                used: &self.used,
                busy: &self.busy,
                bloat_idle: 30,
                apps_idle: Some(300),
            }
            .any_candidate()
        }
    }

    const NONE: PathFacts = PathFacts { game: false, in_windows: false, kept_path: false, packaged: false, unix_tool: false };
    const WINDOWS: PathFacts = PathFacts { in_windows: true, ..NONE };

    #[test]
    fn the_pre_check_finds_an_idle_top_level_app() {
        // explorer (Windows) started zen; zen is old and was never in front
        let rows = [(100, 4, "explorer.exe", 9999, 1, WINDOWS), (200, 100, "zen.exe", 1000, 1, NONE)];
        let mut w = World::new(&rows);
        assert!(w.any());
        // young: not yet unused for 5 minutes
        w = World::new(&[(100, 4, "explorer.exe", 9999, 1, WINDOWS), (200, 100, "zen.exe", 100, 1, NONE)]);
        assert!(!w.any());
        // ...but as bloat ("Stay closed") it goes after 30 s
        w.prefs.set_choice("zen.exe", Choice::StayClosed);
        assert!(w.any());
    }

    #[test]
    fn the_pre_check_rejects_what_the_sweep_never_closes() {
        let idle = |name: &str, f: PathFacts| World::new(&[(100, 4, "explorer.exe", 9999, 1, WINDOWS), (200, 100, name, 1000, 1, f)]);
        assert!(!idle("svchost.exe", WINDOWS).any());
        assert!(!idle("chrome.exe", PathFacts { kept_path: true, ..NONE }).any());
        assert!(!idle("bash.exe", PathFacts { unix_tool: true, ..NONE }).any());
        assert!(!idle("deadlock.exe", PathFacts { game: true, ..NONE }).any());
        assert!(!idle("audiodg.exe", NONE).any()); // [protect]
        assert!(!idle("bionic.exe", NONE).any()); // [ai]
        assert!(!idle("windowsterminal.exe", NONE).any());
        assert!(!idle("opti-loader.exe", NONE).any());
        assert!(!idle("nzxt cam.exe", NONE).any()); // [essential]: Never close
        let mut w = idle("zen.exe", NONE);
        w.used = vec![("zen.exe".into(), 120)]; // in front two minutes ago
        assert!(!w.any());
        w.used = vec![("zen.exe".into(), 301)];
        assert!(w.any());
        w.busy = vec!["zen.exe".into()]; // audible, or busy on the CPU
        assert!(!w.any());
        w.busy.clear();
        w.launchers = vec!["zen.exe".into()];
        assert!(!w.any());
        w.launchers.clear();
        w.prefs.set_choice("zen.exe", Choice::NeverClose);
        assert!(!w.any());
    }

    #[test]
    fn the_pre_check_only_looks_at_top_level_apps_in_our_session() {
        // a helper of another app: its parent is a same-session app that is not part of Windows.
        // It would be bloat after 30 s ("Stay closed"), but only a top-level app is closed
        let rows = |parent: u32| {
            [
                (100, 4, "explorer.exe", 9999, 1, WINDOWS),
                (200, 100, "zen.exe", 100, 1, NONE),
                (300, parent, "zen-helper.exe", 50, 1, NONE),
            ]
        };
        let mut w = World::new(&rows(200));
        w.prefs.set_choice("zen-helper.exe", Choice::StayClosed);
        assert!(!w.any());
        // the same helper whose parent is gone is top level, and goes
        let mut w = World::new(&rows(777));
        w.prefs.set_choice("zen-helper.exe", Choice::StayClosed);
        assert!(w.any());
        // started by a service in another session: top level
        let w = World::new(&[(100, 4, "services.exe", 9999, 0, WINDOWS), (200, 100, "phonelink.exe", 1000, 1, NONE)]);
        assert!(w.any());
        // another session's process is never ours to close
        let w = World::new(&[(200, 100, "phonelink.exe", 1000, 0, NONE)]);
        assert!(!w.any());
        // a parent that died (pid reused by a younger process) leaves the child top level
        let w = World::new(&[(200, 555, "zen.exe", 1000, 1, NONE)]);
        assert!(w.any());
    }

    #[test]
    fn the_pre_check_without_facts_cannot_rule_anything_out() {
        let mut w = World::new(&[(200, 100, "svchost.exe", 1000, 1, WINDOWS)]);
        assert!(!w.any());
        w.facts.clear();
        assert!(w.any());
    }
}
