//! The agent's settings and your per-app choices, kept in
//! %LOCALAPPDATA%\Kill-Optimizer\settings.txt so updates (which replace config.txt) never
//! overwrite them. Plain `key=value` lines plus an `[apps]` section: `<choice> <exe>`.

use crate::rules::Config;
use std::path::PathBuf;

/// Each mode does what the one before it does, and more. The iGPU move runs in all of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Kills the heaviest bloat you aren't using (your "Stay closed" apps, 150 MB+, unused
    /// 10 min); slows nothing.
    Passive,
    /// Kills all bloat unused 2 min, and keeps background apps in efficiency mode; the app in
    /// front runs free.
    Normal,
    /// Normal, plus kills any app unused 5 min (Discord while you play) and bloat after 30 s;
    /// background apps' memory is trimmed.
    Aggressive,
    /// Kills every app except Windows, the AI apps and your "Never close" apps at once, then
    /// anything that starts by itself; apps you open by hand stay. Leaving it relaunches what
    /// you want back.
    Ai,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Passive => "Passive",
            Mode::Normal => "Normal",
            Mode::Aggressive => "Aggressive",
            Mode::Ai => "AI Workload",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Mode::Passive => "passive",
            Mode::Normal => "normal",
            Mode::Aggressive => "aggressive",
            Mode::Ai => "ai",
        }
    }
    /// Background apps in efficiency mode.
    pub fn slows(self) -> bool {
        self != Mode::Passive
    }
    /// What this mode's sweep closes, among apps you're not using: (bloat unused this many
    /// seconds, bloat from this many MB, any other app unused this many seconds).
    pub fn sweep(self) -> (u64, u64, Option<u64>) {
        match self {
            Mode::Passive => (600, 150, None),
            Mode::Normal | Mode::Ai => (120, 0, None),
            Mode::Aggressive => (30, 0, Some(300)),
        }
    }}

/// What the modes do with one app.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// The default rule: relaunched if it had a window open (and isn't known bloat).
    Auto,
    Relaunch,
    StayClosed,
    NeverClose,
}

impl Choice {
    pub fn label(self) -> &'static str {
        match self {
            Choice::Auto => "Auto",
            Choice::Relaunch => "Relaunch",
            Choice::StayClosed => "Stay closed",
            Choice::NeverClose => "Never close",
        }
    }
    pub fn next(self) -> Choice {
        match self {
            Choice::Auto => Choice::Relaunch,
            Choice::Relaunch => Choice::StayClosed,
            Choice::StayClosed => Choice::NeverClose,
            Choice::NeverClose => Choice::Auto,
        }
    }
    fn key(self) -> &'static str {
        match self {
            Choice::Auto => "auto",
            Choice::Relaunch => "relaunch",
            Choice::StayClosed => "stay",
            Choice::NeverClose => "never",
        }
    }
}

#[derive(Clone)]
pub struct Prefs {
    pub mode: Mode,
    pub signin: bool,
    pub igpu: bool,
    /// Close idle "Stay closed" apps (every mode).
    pub bloat: bool,
    /// AI Workload closes games too.
    pub ai_closes_games: bool,
    pub hotkeys: bool,
    /// (lowercase exe name, choice); apps you or Claude changed.
    pub apps: Vec<(String, Choice)>,
    /// (lowercase exe name, why): the entries in `apps` that Claude set in a review. A
    /// later review may change these; it never touches the rest (yours).
    pub claude: Vec<(String, String)>,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            mode: Mode::Normal,
            signin: true,
            igpu: true,
            bloat: true,
            ai_closes_games: true,
            hotkeys: true,
            apps: Vec::new(),
            claude: Vec::new(),
        }
    }
}

pub fn path() -> PathBuf {
    crate::act::journal_path().with_file_name("settings.txt")
}

fn on(v: &str) -> bool {
    matches!(v.trim(), "on" | "1" | "true" | "yes")
}

impl Prefs {
    pub fn load() -> Prefs {
        let mut p = Prefs::default();
        let Ok(text) = std::fs::read_to_string(path()) else { return p };
        let (mut in_apps, mut in_claude) = (false, false);
        for raw in text.lines() {
            if in_claude {
                // exe<TAB>why (the reason may contain '#')
                if let Some((exe, why)) = raw.split_once('\t') {
                    p.claude.push((exe.trim().to_ascii_lowercase(), why.trim().to_string()));
                }
                continue;
            }
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if line.eq_ignore_ascii_case("[apps]") {
                in_apps = true;
                continue;
            }
            if line.eq_ignore_ascii_case("[claude]") {
                in_claude = true;
                continue;
            }
            if in_apps {
                let (k, name) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                let c = match k {
                    "relaunch" => Choice::Relaunch,
                    "stay" => Choice::StayClosed,
                    "never" => Choice::NeverClose,
                    _ => continue,
                };
                let name = name.trim().to_ascii_lowercase();
                if !name.is_empty() {
                    p.set_choice(&name, c);
                }
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            match k.trim() {
                "mode" => {
                    p.mode = match v.trim() {
                        "passive" | "off" => Mode::Passive,
                        "aggressive" => Mode::Aggressive,
                        "ai" => Mode::Ai,
                        _ => Mode::Normal, // "normal", and "efficient" from older versions
                    }
                }
                "signin" => p.signin = on(v),
                "igpu" => p.igpu = on(v),
                "close_bloat" => p.bloat = on(v),
                "ai_closes_games" => p.ai_closes_games = on(v),
                "hotkeys" => p.hotkeys = on(v),
                _ => {}
            }
        }
        p
    }

    pub fn save(&self) -> Result<(), String> {
        let b = |v: bool| if v { "on" } else { "off" };
        let mut s = format!(
            "# Opti-Loader settings (written by the app)\nmode={}\nsignin={}\nigpu={}\nclose_bloat={}\nai_closes_games={}\nhotkeys={}\n\n[apps]\n",
            self.mode.key(), b(self.signin), b(self.igpu), b(self.bloat), b(self.ai_closes_games), b(self.hotkeys)
        );
        for (name, c) in &self.apps {
            if *c != Choice::Auto {
                s.push_str(&format!("{} {}\n", c.key(), name));
            }
        }
        if !self.claude.is_empty() {
            s.push_str("\n# set by Claude's review: exe<TAB>reason\n[claude]\n");
            for (name, why) in &self.claude {
                s.push_str(&format!("{name}\t{}\n", why.replace(['\t', '\r', '\n'], " ")));
            }
        }
        let p = path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, s).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
    }

    pub fn set_choice(&mut self, name: &str, c: Choice) {
        let name = name.to_ascii_lowercase();
        self.apps.retain(|(n, _)| *n != name);
        if c != Choice::Auto {
            self.apps.push((name, c));
        }
    }

    /// A choice you made in the Apps page: it is yours from now on, not Claude's.
    pub fn set_by_user(&mut self, name: &str, c: Choice) {
        let n = name.to_ascii_lowercase();
        self.claude.retain(|(x, _)| *x != n);
        self.set_choice(&n, c);
    }

    /// Applies Claude's review to the apps you haven't decided. Returns how many changed.
    pub fn apply_review(&mut self, cfg: &Config, decisions: &[(String, Choice, String)]) -> usize {
        let mut changed = 0;
        for (exe, c, why) in decisions {
            let n = exe.to_ascii_lowercase();
            let by_claude = self.claude.iter().any(|(x, _)| *x == n);
            if self.user_choice(&n).is_some() && !by_claude || in_config(cfg, &n) {
                continue; // yours, here or in config.txt
            }
            if self.choice(cfg, &n) != *c {
                changed += 1;
            }
            self.set_choice(&n, *c);
            self.claude.retain(|(x, _)| *x != n);
            if *c != Choice::Auto {
                self.claude.push((n, why.clone()));
            }
        }
        changed
    }

    pub fn by_claude(&self, name: &str) -> Option<&str> {
        self.claude.iter().find(|(x, _)| x.eq_ignore_ascii_case(name)).map(|(_, w)| w.as_str())
    }

    /// Your explicit choice for an app, if you made one.
    pub fn user_choice(&self, name: &str) -> Option<Choice> {
        self.apps.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, c)| *c)
    }

    /// The choice in effect: yours, else what the shipped config says, else Auto.
    pub fn choice(&self, cfg: &Config, name: &str) -> Choice {
        if let Some(c) = self.user_choice(name) {
            return c;
        }
        let n: Vec<u16> = name.encode_utf16().collect();
        if Config::listed(&cfg.essential, &n) {
            Choice::NeverClose
        } else if Config::listed(&cfg.no_relaunch, &n) || cfg.rule(&n).is_some_and(|r| r.norestart) {
            Choice::StayClosed
        } else if Config::listed(&cfg.relaunch, &n) {
            Choice::Relaunch
        } else {
            Choice::Auto
        }
    }

    /// Whether "Relaunch apps" brings this app back.
    pub fn relaunches(&self, cfg: &Config, name: &str, had_window: bool) -> bool {
        match self.choice(cfg, name) {
            Choice::Relaunch | Choice::NeverClose => true,
            Choice::StayClosed => false,
            Choice::Auto => had_window,
        }
    }
}

/// Whether config.txt decides this app ([essential], [relaunch], [no-relaunch] or a
/// norestart rule): such a decision is the user's, so Claude's review leaves it alone.
pub fn in_config(cfg: &Config, name: &str) -> bool {
    let n: Vec<u16> = name.encode_utf16().collect();
    Config::listed(&cfg.essential, &n)
        || Config::listed(&cfg.relaunch, &n)
        || Config::listed(&cfg.no_relaunch, &n)
        || cfg.rule(&n).is_some_and(|r| r.norestart)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_cycle_and_defaults_follow_the_config() {
        let cfg = crate::rules::parse("[relaunch]\nDiscord.exe\n[no-relaunch]\nCurseForge.exe\n[essential]\nNZXT CAM.exe\n").unwrap();
        let mut p = Prefs::default();
        assert_eq!(p.choice(&cfg, "discord.exe"), Choice::Relaunch);
        assert_eq!(p.choice(&cfg, "CurseForge.exe"), Choice::StayClosed);
        assert_eq!(p.choice(&cfg, "nzxt cam.exe"), Choice::NeverClose);
        assert_eq!(p.choice(&cfg, "notepad.exe"), Choice::Auto);
        assert!(p.relaunches(&cfg, "notepad.exe", true) && !p.relaunches(&cfg, "notepad.exe", false));
        assert!(!p.relaunches(&cfg, "curseforge.exe", true));
        p.set_choice("CurseForge.exe", Choice::Relaunch);
        assert!(p.relaunches(&cfg, "curseforge.exe", false));
        assert_eq!(Choice::Auto.next().next().next().next(), Choice::Auto);
    }

    #[test]
    fn claude_fills_in_only_what_nobody_decided() {
        let cfg = crate::rules::parse("[no-relaunch]\nCurseForge.exe\n").unwrap();
        let mut p = Prefs::default();
        p.set_by_user("spotify.exe", Choice::StayClosed);
        let d = |e: &str, c| (e.to_string(), c, "why".to_string());
        let n = p.apply_review(&cfg, &[d("curseforge.exe", Choice::Relaunch), d("spotify.exe", Choice::Relaunch), d("fancontrol.exe", Choice::NeverClose)]);
        assert_eq!(n, 1);
        assert_eq!(p.choice(&cfg, "curseforge.exe"), Choice::StayClosed); // config.txt stands
        assert_eq!(p.choice(&cfg, "spotify.exe"), Choice::StayClosed); // yours stands
        assert_eq!(p.choice(&cfg, "fancontrol.exe"), Choice::NeverClose);
        assert_eq!(p.by_claude("fancontrol.exe"), Some("why"));
    }
}
