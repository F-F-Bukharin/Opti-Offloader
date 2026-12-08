//! config.txt parsing and the per-process decision: protect, kill, freeze, throttle or keep.

use crate::sys::Table;

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Act {
    Keep,
    Throttle,
    Freeze,
    Kill,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Passive = 0,
    Normal = 1,
    Aggressive = 2,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s.to_ascii_lowercase().as_str() {
            "passive" => Some(Mode::Passive),
            "normal" => Some(Mode::Normal),
            "aggressive" => Some(Mode::Aggressive),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        ["passive", "normal", "aggressive"][self as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Only {
    Any,
    Game,
    Ai,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Session {
    pub game: bool,
    pub ai: bool,
}

#[derive(Clone)]
pub struct Rule {
    pub name: Box<str>,
    pub acts: [Act; 3],
    pub only: Only,
    /// Not relaunched on restore: bloat, or a helper its parent app restarts itself.
    pub norestart: bool,
}

/// How an [igpu] app is pointed at the iGPU when it is restarted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Via {
    /// Chromium/Electron/CEF: --use-adapter-luid on its command line.
    Switch,
    /// Chromium inside Qt WebEngine: the same switch through QTWEBENGINE_CHROMIUM_FLAGS.
    QtEnv,
    /// Not Chromium (Firefox/Zen): the Windows per-app GPU preference.
    Plain,
}

#[derive(Default, Clone)]
pub struct Config {
    pub apps: Vec<Rule>,
    pub protect: Vec<Box<str>>,
    pub ai: Vec<Box<str>>,
    pub ai_protect: Vec<Box<str>>,
    pub game_paths: Vec<Box<str>>,
    pub not_games: Vec<Box<str>>,
    pub services: Vec<(Box<str>, [bool; 3])>,
    pub offload: Vec<Box<str>>,
    /// Apps restarted on the iGPU when a session starts, and how each is pointed at it.
    pub igpu: Vec<(Box<str>, Via)>,
    /// Never moved to the iGPU by the agent's discovery (capture, AI, creative apps),
    /// nor anything they started.
    pub keep_gpu: Vec<Box<str>>,
    /// Game launchers: the agent never slows them, because a game inherits its launcher's
    /// priority when it starts.
    pub launchers: Vec<Box<str>>,
    /// AI Mode never closes these (fan control, overlays you rely on), besides Windows,
    /// [protect] and the AI apps.
    pub essential: Vec<Box<str>>,
    /// [essential] lines holding a `\`: install-folder fragments, for apps whose exe name is
    /// shared (Helium ships as chrome.exe, so the name alone would keep Google Chrome too).
    pub essential_paths: Vec<Box<str>>,
    /// "Relaunch apps" brings these back after AI Mode closed them.
    pub relaunch: Vec<Box<str>>,
    /// ...and never these (bloat), even if they had a window open.
    pub no_relaunch: Vec<Box<str>>,
    /// Audio-reactive apps (RGB, visualizer wallpapers): their audio session listens to what
    /// plays, it isn't sound of their own, so it never counts as playing sound.
    pub listens: Vec<Box<str>>,
    /// Services AI Workload stops (and starts again after). `Name*` matches by prefix.
    /// (service, condition). AI Workload stops them all; Aggressive stops those whose
    /// condition doesn't hold right now (see aisvc::holds).
    pub ai_services: Vec<(Box<str>, Option<Box<str>>)>,
}

/// Split off the first whitespace-separated token.
fn token(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], s[i..].trim_start()),
        None => (s, ""),
    }
}

/// An [ai-services] name. `Name*` matches by prefix: the `*` only at the end, after at least
/// 3 characters, because a bare `*` (or `Ab*`) would stop most services on the PC.
fn service_name(n: usize, name: &str) -> Result<Box<str>, String> {
    if name.contains('*') && !name.strip_suffix('*').is_some_and(|p| !p.contains('*') && p.chars().count() >= 3) {
        return Err(format!(
            "config line {}: `*` goes only at the end of a service name, after at least 3 characters, got {:?}",
            n + 1,
            name
        ));
    }
    Ok(name.into())
}

fn act(t: &str) -> Option<Act> {
    match t {
        "K" | "k" => Some(Act::Kill),
        "F" | "f" => Some(Act::Freeze),
        "T" | "t" => Some(Act::Throttle),
        "-" => Some(Act::Keep),
        _ => None,
    }
}

pub fn parse(text: &str) -> Result<Config, String> {
    let mut c = Config::default();
    let mut section = "";
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = match &line[1..line.len() - 1] {
                s @ ("apps" | "protect" | "ai" | "ai-protect" | "game-paths" | "not-games" | "services" | "offload" | "igpu" | "keep-gpu" | "launchers" | "essential" | "relaunch" | "no-relaunch" | "listens" | "ai-services") => s,
                other => return Err(format!("config line {}: unknown section [{}]", n + 1, other)),
            };
            continue;
        }
        let lower = || line.to_ascii_lowercase().into_boxed_str();
        match section {
            "apps" => {
                let (a, rest) = token(line);
                let (b, rest) = token(rest);
                let (d, rest) = token(rest);
                let (acts, rest) = match (act(a), act(b), act(d)) {
                    (Some(a), Some(b), Some(d)) => ([a, b, d], rest),
                    _ => return Err(format!("config line {}: expected 3 actions (K F T -), got {:?}", n + 1, line)),
                };
                let (mut only, mut norestart, mut name) = (Only::Any, false, rest);
                loop {
                    let (flag, after) = token(name);
                    match flag {
                        "game" => only = Only::Game,
                        "ai" => only = Only::Ai,
                        "norestart" => norestart = true,
                        _ => break,
                    }
                    name = after;
                }
                if name.is_empty() {
                    return Err(format!("config line {}: missing exe name", n + 1));
                }
                c.apps.push(Rule { name: name.to_ascii_lowercase().into(), acts, only, norestart });
            }
            "services" => {
                let (a, rest) = token(line);
                let (b, rest) = token(rest);
                let (d, name) = token(rest);
                let stop = |t: &str| match t {
                    "S" | "s" => Ok(true),
                    "-" => Ok(false),
                    _ => Err(format!("config line {}: service actions are S or -", n + 1)),
                };
                if name.is_empty() {
                    return Err(format!("config line {}: missing service name", n + 1));
                }
                c.services.push((name.into(), [stop(a)?, stop(b)?, stop(d)?]));
            }
            "ai-services" => {
                let (first, rest) = token(line);
                // `if` in any case starts a condition; a bare `if` is an error, not a service named "if"
                if first.eq_ignore_ascii_case("if") {
                    let (cond, name) = token(rest);
                    let cond = cond.to_ascii_lowercase();
                    let known = cond.split('|').all(|c| {
                        matches!(c, "game" | "xbox" | "controller") || c.strip_prefix("running:").is_some_and(|n| !n.is_empty())
                    });
                    if !known || name.is_empty() {
                        // the condition ends at the first space, so running:<exe> can't hold one
                        return Err(format!(
                            "config line {}: expected `if <game|xbox|controller|running:exe>[|...] <service>` (running:<exe> takes an exe name without spaces), got {:?}",
                            n + 1,
                            line
                        ));
                    }
                    c.ai_services.push((service_name(n, name)?, Some(cond.into())));
                } else {
                    c.ai_services.push((service_name(n, line)?, None));
                }
            }
            "protect" => c.protect.push(lower()),
            "ai" => c.ai.push(lower()),
            "ai-protect" => c.ai_protect.push(lower()),
            "game-paths" => c.game_paths.push(lower()),
            "not-games" => c.not_games.push(lower()),
            "offload" => c.offload.push(lower()),
            "keep-gpu" => c.keep_gpu.push(lower()),
            "launchers" => c.launchers.push(lower()),
            "essential" if line.contains('\\') => c.essential_paths.push(lower()),
            "essential" => c.essential.push(lower()),
            "relaunch" => c.relaunch.push(lower()),
            "no-relaunch" => c.no_relaunch.push(lower()),
            "listens" => c.listens.push(lower()),
            "igpu" => {
                let (flag, rest) = token(line);
                let (via, name) = match flag {
                    "noswitch" => (Via::Plain, rest),
                    "qt" => (Via::QtEnv, rest),
                    _ => (Via::Switch, line),
                };
                if name.is_empty() {
                    return Err(format!("config line {}: missing exe name", n + 1));
                }
                c.igpu.push((name.to_ascii_lowercase().into(), via));
            }
            _ => return Err(format!("config line {}: text before any [section]", n + 1)),
        }
    }
    Ok(c)
}

#[inline]
fn lower16(c: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c }
}

/// ASCII case-insensitive compare of a UTF-16 process name with a lowercase config name.
pub fn eq_name(a: &[u16], b: &str) -> bool {
    a.len() == b.len() && a.iter().zip(b.bytes()).all(|(&x, y)| lower16(x) == y as u16)
}

/// Case-insensitive substring search of a lowercase ASCII needle in a UTF-16 path.
pub fn contains(hay: &[u16], needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > hay.len() {
        return n.is_empty();
    }
    hay.windows(n.len()).any(|w| w.iter().zip(n).all(|(&x, &y)| lower16(x) == y as u16))
}

fn file_name(path: &[u16]) -> &[u16] {
    match path.iter().rposition(|&c| c == b'\\' as u16) {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

impl Config {
    pub fn rule(&self, name: &[u16]) -> Option<&Rule> {
        self.apps.iter().find(|r| eq_name(name, &r.name))
    }

    pub fn is_game(&self, path: &[u16]) -> bool {
        self.game_paths.iter().any(|g| contains(path, g))
            && !self.not_games.iter().any(|x| {
                if x.contains('\\') { contains(path, x) } else { eq_name(file_name(path), x) }
            })
    }
    /// Protected roots of an AI session: the AI apps plus [ai-protect] (Claude).
    pub fn ai_root(&self, s: Session, name: &[u16]) -> bool {
        s.ai && (Config::listed(&self.ai, name) || Config::listed(&self.ai_protect, name))
    }
    pub fn listed(list: &[Box<str>], name: &[u16]) -> bool {
        list.iter().any(|x| eq_name(name, x))
    }
}

/// Reused buffers for one classification pass.
#[derive(Default)]
pub struct Classifier {
    by_pid: Vec<(u32, u32)>,
    pub protected: Vec<bool>,
    pub acts: Vec<Act>,
}

impl Classifier {
    pub fn parent(&self, t: &Table, i: usize) -> Option<usize> {
        let p = &t.procs[i];
        if p.ppid == p.pid {
            return None;
        }
        let j = self.by_pid.binary_search_by_key(&p.ppid, |e| e.0).ok()?;
        let j = self.by_pid[j].1 as usize;
        // A real parent was created before its child; otherwise the parent died and its pid was reused.
        (t.procs[j].create <= p.create).then_some(j)
    }

    /// `root[i]` marks game or AI processes: they, their children and their ancestors
    /// (launchers) are protected. `me` is our own pid: we and our ancestors are protected too.
    pub fn run(&mut self, cfg: &Config, t: &Table, mode: Mode, s: Session, root: &[bool], me: u32) {
        let n = t.procs.len();
        self.by_pid.clear();
        self.by_pid.extend(t.procs.iter().enumerate().map(|(i, p)| (p.pid, i as u32)));
        self.by_pid.sort_unstable();
        self.protected.clear();
        self.protected.resize(n, false);

        for i in 0..n {
            let p = &t.procs[i];
            let name = t.name(i);
            let ai_root = cfg.ai_root(s, name);
            if p.pid <= 4 || Config::listed(&cfg.protect, name) {
                self.protected[i] = true;
            }
            if root[i] || ai_root || p.pid == me {
                // protect the root and every ancestor (launcher, shell)
                let mut j = i;
                for _ in 0..64 {
                    self.protected[j] = true;
                    match self.parent(t, j) {
                        Some(k) => j = k,
                        None => break,
                    }
                }
            }
        }
        // descendants of roots
        for i in 0..n {
            if self.protected[i] {
                continue;
            }
            let mut j = i;
            for _ in 0..64 {
                match self.parent(t, j) {
                    Some(k) => {
                        let kn = t.name(k);
                        if root[k] || cfg.ai_root(s, kn) {
                            self.protected[i] = true;
                            break;
                        }
                        j = k;
                    }
                    None => break,
                }
            }
        }

        self.acts.clear();
        self.acts.extend((0..n).map(|i| {
            if self.protected[i] {
                return Act::Keep;
            }
            let name = t.name(i);
            match cfg.apps.iter().find(|r| eq_name(name, &r.name)) {
                Some(r) => match r.only {
                    Only::Game if !s.game => Act::Keep,
                    Only::Ai if !s.ai => Act::Keep,
                    _ => r.acts[mode as usize],
                },
                None => Act::Keep,
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    const CFG: &str = include_str!("../config.txt");

    #[test]
    fn shipped_config_parses() {
        let c = parse(CFG).expect("config.txt parses");
        assert!(c.apps.iter().any(|r| &*r.name == "copilotapp.exe" && r.acts == [Act::Kill; 3]));
        assert!(c.apps.iter().any(|r| &*r.name == "nvidia broadcast.exe" && r.acts[2] == Act::Kill));
        assert!(c.apps.iter().any(|r| &*r.name == "bun.exe" && r.only == Only::Game));
        assert!(c.protect.iter().any(|x| &**x == "vgc.exe"));
        assert!(c.offload.iter().any(|x| &**x == "wallpaper64.exe"));
        assert_eq!(c.services.len(), 3);
        let rule = |n: &str| c.apps.iter().find(|r| &*r.name == n).unwrap();
        assert!(rule("copilotapp.exe").norestart);
        assert!(!rule("curseforge.exe").norestart);
        assert!(rule("bun.exe").norestart && rule("bun.exe").only == Only::Game);
        assert!(c.igpu.iter().any(|(n, v)| &**n == "discord.exe" && *v == Via::Switch));
        assert!(c.igpu.iter().any(|(n, v)| &**n == "zen.exe" && *v == Via::Plain));
        assert!(c.igpu.iter().any(|(n, v)| &**n == "radeonsoftware.exe" && *v == Via::QtEnv));
        assert!(!c.igpu.iter().any(|(n, _)| &**n == "claude.exe"), "never restart the Claude app this tool may run in");
        assert!(c.relaunch.iter().any(|x| &**x == "wallpaper64.exe"));
        assert!(c.listens.iter().any(|x| &**x == "signalrgb.exe"));
        assert!(c.no_relaunch.iter().any(|x| &**x == "deadlock-mod-manager.exe"));
        // Helium is kept by its folder: its exe is chrome.exe, and Google Chrome isn't kept
        assert!(c.essential_paths.iter().any(|x| &**x == r"\imput\helium\application\"));
        assert!(!Config::listed(&c.essential, &"chrome.exe".encode_utf16().collect::<Vec<u16>>()));
        // anti-cheat services are only ever stopped while no game runs, never bare
        for svc in ["vgc", "EasyAntiCheat", "EasyAntiCheat_EOS", "BEService", "FACEITService"] {
            let (_, cond) = c.ai_services.iter().find(|(n, _)| n.eq_ignore_ascii_case(svc)).expect(svc);
            assert!(cond.as_deref().is_some_and(|k| k.split('|').any(|x| x == "game")), "{svc}");
        }
        assert!(!c.ai_services.iter().any(|(n, _)| n.eq_ignore_ascii_case("vgk")));
    }

    #[test]
    fn bad_lines_name_their_line() {
        assert!(parse("[apps]\nK K copilot.exe").err().unwrap().contains("line 2"));
        assert!(parse("[nope]").err().unwrap().contains("unknown section"));
        assert!(parse("copilot.exe").is_err());
    }

    #[test]
    fn ai_services_if_is_case_insensitive() {
        let c = parse("[ai-services]\nIf Xbox GamingServices\nIF Game|Controller XboxService\nif running:wallpaper64.exe Wallpaper Engine Service\nSysMain").unwrap();
        let s: Vec<(&str, Option<&str>)> = c.ai_services.iter().map(|(n, k)| (&**n, k.as_deref())).collect();
        assert_eq!(
            s,
            [
                ("GamingServices", Some("xbox")),
                ("XboxService", Some("game|controller")),
                ("Wallpaper Engine Service", Some("running:wallpaper64.exe")),
                ("SysMain", None),
            ]
        );
    }

    #[test]
    fn ai_services_bad_conditions_name_their_line() {
        for bad in ["if", "IF", "if xbox", "if game|", "if bogus Svc", "if running: Svc"] {
            let e = parse(&format!("[ai-services]\nSysMain\n{bad}")).err().unwrap_or_else(|| panic!("{bad:?} parsed"));
            assert!(e.contains("line 3"), "{bad:?}: {e}");
        }
    }

    #[test]
    fn ai_services_star_needs_a_real_prefix() {
        for ok in ["Killer*", "Kil*", "if xbox Kil*"] {
            assert!(parse(&format!("[ai-services]\n{ok}")).is_ok(), "{ok:?}");
        }
        for bad in ["*", "**", "Ab*", "*Killer", "Kil*ler", "Killer**", "if game *", "if game Ab*"] {
            let e = parse(&format!("[ai-services]\n{bad}")).err().unwrap_or_else(|| panic!("{bad:?} parsed"));
            assert!(e.contains("line 2") && e.contains('*'), "{bad:?}: {e}");
        }
    }

    #[test]
    fn names_and_paths_compare_case_insensitively() {
        assert!(eq_name(&w("Discord.EXE"), "discord.exe"));
        assert!(!eq_name(&w("Discord.exe2"), "discord.exe"));
        assert!(contains(&w(r"\Device\HarddiskVolume5\SteamLibrary\steamapps\common\Game\g.exe"), r"\steamapps\common\"));
    }

    /// explorer(1) -> claude(10) -> node(11), bun(12), Discord(13, born after claude)
    /// Discord(14): claims parent 10 but was born before it (pid reuse) -> not Claude's child
    /// explorer -> copilotapp(20); explorer -> Bionic(40) -> llama-server(41)
    /// explorer -> steam(61) -> game(60), steamwebhelper(62); zen(70)
    fn table() -> Table {
        let mut t = Table::default();
        for (pid, ppid, create, name) in [
            (1, 0, 1, "explorer.exe"),
            (10, 1, 10, "claude.exe"),
            (11, 10, 11, "node.exe"),
            (12, 10, 12, "bun.exe"),
            (13, 10, 13, "Discord.exe"),
            (14, 10, 5, "Discord.exe"),
            (20, 1, 20, "copilotapp.exe"),
            (40, 1, 40, "Bionic.exe"),
            (41, 40, 41, "llama-server.exe"),
            (61, 1, 61, "steam.exe"),
            (60, 61, 62, "game.exe"),
            (62, 61, 63, "steamwebhelper.exe"),
            (70, 1, 70, "zen.exe"),
        ] {
            t.push(pid, ppid, create, 100 << 20, &w(name));
        }
        t
    }

    fn act_of(c: &Classifier, t: &Table, pid: u32) -> Act {
        c.acts[t.procs.iter().position(|p| p.pid == pid).unwrap()]
    }

    #[test]
    fn ai_session_protects_claude_and_lm_studio_trees() {
        let cfg = parse(CFG).unwrap();
        let t = table();
        let mut c = Classifier::default();
        let roots = vec![false; t.procs.len()];
        c.run(&cfg, &t, Mode::Normal, Session { game: false, ai: true }, &roots, 9999);
        assert_eq!(act_of(&c, &t, 20), Act::Kill); // copilot
        assert_eq!(act_of(&c, &t, 12), Act::Keep); // bun under claude
        assert_eq!(act_of(&c, &t, 11), Act::Keep); // MCP node under claude
        assert_eq!(act_of(&c, &t, 13), Act::Keep); // Discord started by claude
        assert_eq!(act_of(&c, &t, 14), Act::Throttle); // pid-reuse impostor is not claude's child
        assert_eq!(act_of(&c, &t, 41), Act::Keep); // model server
        assert_eq!(act_of(&c, &t, 1), Act::Keep); // explorer
        assert_eq!(act_of(&c, &t, 70), Act::Throttle); // zen in normal
    }

    #[test]
    fn game_session_protects_game_and_launcher_only() {
        let cfg = parse(CFG).unwrap();
        let t = table();
        let mut c = Classifier::default();
        let roots: Vec<bool> = t.procs.iter().map(|p| p.pid == 60).collect();
        c.run(&cfg, &t, Mode::Aggressive, Session { game: true, ai: false }, &roots, 9999);
        assert_eq!(act_of(&c, &t, 60), Act::Keep); // the game
        assert_eq!(act_of(&c, &t, 61), Act::Keep); // steam.exe, its launcher
        assert_eq!(act_of(&c, &t, 62), Act::Kill); // steamwebhelper in aggressive
        assert_eq!(act_of(&c, &t, 12), Act::Kill); // bun is game-only K
        assert_eq!(act_of(&c, &t, 10), Act::Freeze); // claude desktop frozen in aggressive games
        assert_eq!(act_of(&c, &t, 70), Act::Freeze); // zen
    }

    #[test]
    fn passive_only_cuts_obvious_bloat() {
        let cfg = parse(CFG).unwrap();
        let t = table();
        let mut c = Classifier::default();
        let roots: Vec<bool> = t.procs.iter().map(|p| p.pid == 60).collect();
        c.run(&cfg, &t, Mode::Passive, Session { game: true, ai: false }, &roots, 9999);
        let culled: Vec<u32> =
            t.procs.iter().zip(&c.acts).filter(|(_, a)| **a != Act::Keep).map(|(p, _)| p.pid).collect();
        assert_eq!(culled, vec![20]);
    }
}
