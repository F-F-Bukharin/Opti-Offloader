//! Kill-Optimizer / Opti-Loader: culls background apps while you game or run local AI,
//! moves background GPU work to the iGPU, and keeps only the foreground app at full power.
//! Two front ends share this library: the `kill-optimizer` CLI and the windowless
//! `opti-loader` agent that runs at sign-in.

pub mod act;
pub mod agent;
pub mod aimode;
pub mod aisvc;
pub mod audio;
pub mod gpu;
pub mod json;
pub mod mcp;
pub mod offload;
pub mod prefs;
pub mod reload;
pub mod rules;
pub mod sys;
pub mod ui;

use rules::{Config, Session};
use sys::{Snapshot, image_path};

pub const DEFAULT_CONFIG: &str = include_str!("../config.txt");

/// Loads `--config <file>` (removed from `args`), else config.txt beside the exe, else in the
/// current folder, else the built-in defaults. Returns the config and where it came from.
pub fn load_config(args: &mut Vec<String>) -> Result<(Config, String), String> {
    if let Some(i) = args.iter().position(|a| a == "--config") {
        let path = args.get(i + 1).cloned().ok_or("--config needs a file")?;
        args.drain(i..=i + 1);
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
        return Ok((rules::parse(&text)?, path));
    }
    let mut candidates = Vec::new();
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())) {
        candidates.push(dir.join("config.txt"));
    }
    candidates.push(std::path::PathBuf::from("config.txt"));
    for p in candidates {
        if let Ok(text) = std::fs::read_to_string(&p) {
            let cfg = rules::parse(&text).map_err(|e| format!("{}: {e}", p.display()))?;
            return Ok((cfg, p.display().to_string()));
        }
    }
    Ok((rules::parse(DEFAULT_CONFIG)?, "built-in defaults".into()))
}

/// Game processes (by path) and AI apps (by name) running now.
pub struct Detected {
    pub root: Vec<bool>,
    pub games: Vec<usize>,
    pub ais: Vec<usize>,
}

pub fn detect(cfg: &Config, snap: &Snapshot, path: &mut Vec<u16>) -> Detected {
    let n = snap.t.procs.len();
    let mut d = Detected { root: vec![false; n], games: Vec::new(), ais: Vec::new() };
    for i in 0..n {
        let pid = snap.t.procs[i].pid;
        if pid <= 4 {
            continue;
        }
        if Config::listed(&cfg.ai, snap.t.name(i)) {
            d.ais.push(i);
        }
        if image_path(pid, path) && cfg.is_game(path) {
            d.root[i] = true;
            d.games.push(i);
        }
    }
    d
}

/// The session to plan for: forced, else detected; nothing detected plans as a game session.
pub fn pick_session(d: &Detected, forced: Option<Session>) -> (Session, bool) {
    let mut s = forced.unwrap_or(Session { game: !d.games.is_empty(), ai: !d.ais.is_empty() });
    let assumed = !s.game && !s.ai;
    if assumed {
        s.game = true;
    }
    (s, assumed)
}
