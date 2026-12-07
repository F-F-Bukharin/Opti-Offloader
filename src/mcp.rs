//! Claude Opus reviews your apps through MCP.
//!
//! `opti-loader --mcp` is a stdio MCP server with two tools: `list_apps` (your apps, what
//! the modes do with each, who decided) and `set_app_choices` (apps, choices, reasons).
//! "Review with Claude" runs Claude Code headless on Opus with only this server attached
//! (`claude -p --model opus --tools "" --restricted --strict-mcp-config --mcp-config ...`):
//! two tool calls, list_apps then one set_app_choices for every app.
//! It needs an internet connection and Claude Code; both are checked first.
//! Opus only fills in apps you haven't decided yourself. Paths leave the PC with your user
//! folder replaced by %USERPROFILE%.

use crate::json::{self, Json};
use crate::prefs::{Choice, Prefs};
use crate::rules::{Classifier, Config, Mode};
use crate::sys::{Snapshot, dos_path};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TOOLS: &str = r#"{"tools":[
{"name":"list_apps","description":"The apps on this PC that Opti-Loader's modes can kill, with the choice for each now. Fields: exe, path (user folder hidden), running, window (has a visible window), mb (private memory), choice (auto|relaunch|stay_closed|never_close), set_by (you|config|claude|default; you and config are the user's own decisions).","inputSchema":{"type":"object","properties":{},"additionalProperties":false}},
{"name":"set_app_choices","description":"Sets the choice for apps, all in one call. never_close: never killed. relaunch: killed when unused (Aggressive, AI Workload), restarted afterwards. stay_closed: killed whenever it has not been the app in front for a few minutes, never restarted. auto: back to the default (killed like relaunch, restarted only if it had a window). Apps with set_by=you or set_by=config are left as they are.","inputSchema":{"type":"object","properties":{"choices":{"type":"array","items":{"type":"object","properties":{"exe":{"type":"string","description":"exe file name exactly as list_apps gives it"},"choice":{"type":"string","enum":["relaunch","stay_closed","never_close","auto"]},"why":{"type":"string","description":"the reason, under 12 words"}},"required":["exe","choice","why"],"additionalProperties":false}}},"required":["choices"],"additionalProperties":false}}
]}"#;

pub const PROMPT: &str = "You are reviewing the apps on this Windows PC for Opti-Loader. Its modes kill apps the user is not using: every mode kills apps marked stay_closed once they have not been in front for a few minutes (so stay_closed is only for heavy bloat the user would never miss open); Aggressive also kills any other app unused for 5 minutes; AI Workload kills every app except Windows, the local AI app (LM Studio) and apps marked never_close, so the AI model gets all the memory, and relaunches the apps marked relaunch when it ends. Call list_apps once, then call set_app_choices once with every app you are confident about: never_close for software whose closing breaks hardware control, input, audio, cooling, security or system functions (fan or pump controllers, mouse/keyboard/headset software, audio routing, antivirus, VPNs); relaunch for apps the user actively uses (chat, browsers, editors, music, game launchers, sync clients); stay_closed only for standalone updaters, vendor bloat and launchers nobody keeps open on purpose (never for wallpaper, RGB, sync or chat apps, or for helpers another app started); leave everything else out. Leave out apps with set_by=you or set_by=config (the user decided those) and apps you don't recognize. Keep each why under 12 words. Finish with one sentence saying how many apps you set.";

pub fn review_path() -> PathBuf {
    crate::act::journal_path().with_file_name("claude-review.txt")
}

fn choice_key(c: Choice) -> &'static str {
    match c {
        Choice::Auto => "auto",
        Choice::Relaunch => "relaunch",
        Choice::StayClosed => "stay_closed",
        Choice::NeverClose => "never_close",
    }
}

fn parse_choice(s: &str) -> Option<Choice> {
    match s {
        "auto" => Some(Choice::Auto),
        "relaunch" => Some(Choice::Relaunch),
        "stay_closed" => Some(Choice::StayClosed),
        "never_close" => Some(Choice::NeverClose),
        _ => None,
    }
}

/// `path` with the user's profile folder replaced by %USERPROFILE%.
fn private(path: &str) -> String {
    match std::env::var("USERPROFILE") {
        Ok(home) if !home.is_empty() && path.len() >= home.len() && path[..home.len()].eq_ignore_ascii_case(&home) => {
            format!("%USERPROFILE%{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

/// The apps list as a JSON array (text), the same set the Apps page shows.
fn list_apps() -> Result<String, String> {
    let mut args = Vec::new();
    let (cfg, _) = crate::load_config(&mut args)?;
    let prefs = Prefs::load();
    let mut snap = Snapshot::new();
    snap.refresh()?;
    let t = &snap.t;
    let me = unsafe { crate::sys::GetCurrentProcessId() };
    let session = t.procs.iter().find(|p| p.pid == me).map_or(1, |p| p.session);
    let mut path = Vec::new();
    let det = crate::detect(&cfg, &snap, &mut path);
    let (s, _) = crate::pick_session(&det, None);
    let mut c = Classifier::default();
    c.run(&cfg, t, Mode::Passive, s, &det.root, me);
    let wins = crate::act::top_windows();
    let mut names = crate::aimode::user_apps(&cfg, t, &c, session);
    let mut add = |n: &str| {
        let n = n.to_ascii_lowercase();
        if !names.contains(&n) {
            names.push(n);
        }
    };
    for list in [&cfg.relaunch, &cfg.no_relaunch, &cfg.essential] {
        for n in list.iter() {
            add(n);
        }
    }
    for c in crate::aimode::recall() {
        add(&c.name);
    }
    names.retain(|n| {
        let w: Vec<u16> = n.encode_utf16().collect();
        !Config::listed(&cfg.ai, &w) && !["opti-loader.exe", "opti-offloader.exe", "kill-optimizer.exe"].contains(&n.as_str())
    });
    let mut out = Vec::new();
    for n in &names {
        let idx: Vec<usize> = (0..t.procs.len()).filter(|&i| crate::rules::eq_name(t.name(i), n)).collect();
        let window = idx.iter().any(|&i| crate::act::has_window(&wins, t.procs[i].pid));
        let mb: u64 = idx.iter().map(|&i| t.procs[i].private).sum::<u64>() >> 20;
        let p = idx.first().and_then(|&i| dos_path(t.procs[i].pid)).map(|p| private(&p)).unwrap_or_default();
        let set_by = if prefs.claude.iter().any(|(x, _)| x == n) {
            "claude"
        } else if prefs.user_choice(n).is_some() {
            "you"
        } else if crate::prefs::in_config(&cfg, n) {
            "config"
        } else {
            "default"
        };
        out.push(format!(
            "{{\"exe\":{},\"path\":{},\"running\":{},\"window\":{},\"mb\":{},\"choice\":\"{}\",\"set_by\":\"{}\"}}",
            json::quote(n),
            json::quote(&p),
            !idx.is_empty(),
            window,
            mb,
            choice_key(prefs.choice(&cfg, n)),
            set_by
        ));
    }
    Ok(format!("[{}]", out.join(",")))
}

/// Records Claude's decisions (applied by the agent when the review ends). One call for
/// all apps: each tool call is a full model turn, so one per app would cost N turns.
fn set_app_choices(args: &Json) -> Result<String, String> {
    let Some(Json::Arr(items)) = args.get("choices") else { return Err("choices must be an array".into()) };
    let prefs = Prefs::load();
    let (cfg, _) = crate::load_config(&mut Vec::new())?;
    let (mut lines, mut skipped) = (String::new(), Vec::new());
    for it in items {
        let exe = it.get("exe").and_then(Json::str).unwrap_or("").trim().to_ascii_lowercase();
        let Some(choice) = it.get("choice").and_then(Json::str).and_then(parse_choice) else {
            skipped.push(format!("{exe} (choice must be relaunch, stay_closed, never_close or auto)"));
            continue;
        };
        if exe.is_empty() || exe.contains(['\\', '/']) {
            skipped.push(format!("{exe} (not a file name from list_apps)"));
            continue;
        }
        if prefs.user_choice(&exe).is_some() && !prefs.claude.iter().any(|(x, _)| *x == exe) {
            skipped.push(format!("{exe} (set by the user)"));
            continue;
        }
        if crate::prefs::in_config(&cfg, &exe) {
            skipped.push(format!("{exe} (set in config.txt)"));
            continue;
        }
        let why = it.get("why").and_then(Json::str).unwrap_or("").replace(['\t', '\r', '\n'], " ");
        lines.push_str(&format!("{exe}\t{}\t{why}\n", choice_key(choice)));
    }
    if !lines.is_empty() {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(review_path())
            .and_then(|mut f| f.write_all(lines.as_bytes()))
            .map_err(|e| e.to_string())?;
    }
    let n = lines.lines().count();
    Ok(if skipped.is_empty() { format!("{n} recorded") } else { format!("{n} recorded; skipped: {}", skipped.join(", ")) })
}

fn tool_result(text: &str, error: bool) -> String {
    format!("{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"isError\":{error}}}", json::quote(text))
}

/// `opti-loader --mcp`: serves MCP over stdin/stdout until stdin closes.
pub fn serve() -> i32 {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim_start_matches('\u{feff}'); // a client may lead with a byte-order mark
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = json::parse(line) else { continue };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Json::str).unwrap_or("");
        let reply: Option<Result<String, (i32, String)>> = match method {
            "initialize" => {
                let pv = msg.get("params").and_then(|p| p.get("protocolVersion")).and_then(Json::str).unwrap_or("2025-06-18");
                Some(Ok(format!(
                    "{{\"protocolVersion\":{},\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"opti-loader\",\"version\":\"{}\"}}}}",
                    json::quote(pv),
                    env!("CARGO_PKG_VERSION")
                )))
            }
            "tools/list" => Some(Ok(TOOLS.replace('\n', ""))),
            "tools/call" => {
                let params = msg.get("params");
                let name = params.and_then(|p| p.get("name")).and_then(Json::str).unwrap_or("");
                let empty = Json::Obj(Vec::new());
                let args = params.and_then(|p| p.get("arguments")).unwrap_or(&empty);
                let r = match name {
                    "list_apps" => list_apps(),
                    "set_app_choices" => set_app_choices(args),
                    other => Err(format!("unknown tool {other}")),
                };
                Some(Ok(match r {
                    Ok(t) => tool_result(&t, false),
                    Err(e) => tool_result(&e, true),
                }))
            }
            "ping" => Some(Ok("{}".into())),
            _ if id.is_some() => Some(Err((-32601, format!("unknown method {method}")))),
            _ => None, // a notification: no reply
        };
        if let (Some(id), Some(r)) = (id, reply) {
            let body = match r {
                Ok(res) => format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{res}}}", json::write(&id)),
                Err((code, m)) => format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":{code},\"message\":{}}}}}", json::write(&id), json::quote(&m)),
            };
            if writeln!(out, "{body}").and_then(|_| out.flush()).is_err() {
                break;
            }
        }
    }
    0
}

/// Claude Code's executable: PATH first, then the native installer's folder.
pub fn find_claude() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("claude.exe");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from)?;
    let p = home.join(".local").join("bin").join("claude.exe");
    p.is_file().then_some(p)
}

/// A TCP connection to Anthropic's API within 3 s.
pub fn online() -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let Ok(addrs) = ("api.anthropic.com", 443).to_socket_addrs() else { return false };
    addrs.take(2).any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok())
}

/// One decision of Claude's: (exe, choice, why).
pub type Decision = (String, Choice, String);

/// Runs the review: Claude Code on Opus with this exe as its only MCP server. Returns
/// Claude's closing sentence and its decisions (not applied yet).
pub fn review(agent_exe: &Path) -> Result<(String, Vec<Decision>), String> {
    let claude = find_claude().ok_or("Claude Code isn't installed here (claude.exe not found).")?;
    if !online() {
        return Err("No internet connection, so Claude can't review the apps.".into());
    }
    if let Some(dir) = review_path().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(review_path());
    let cfg_path = review_path().with_file_name("claude-mcp.json");
    let cfg = format!(
        "{{\"mcpServers\":{{\"opti\":{{\"type\":\"stdio\",\"command\":{},\"args\":[\"--mcp\"]}}}}}}",
        json::quote(&agent_exe.to_string_lossy())
    );
    std::fs::write(&cfg_path, cfg).map_err(|e| format!("{}: {e}", cfg_path.display()))?;
    use std::os::windows::process::CommandExt;
    // Lean and closed: the prompt goes first (later options take several values), no built-in
    // tools, no settings, plugins, hooks or skills of the user's (--restricted), only our server.
    let mut child = std::process::Command::new(&claude)
        .args(["-p", PROMPT, "--model", "opus", "--effort", "medium", "--tools", "", "--restricted"])
        .args(["--strict-mcp-config", "--mcp-config"])
        .arg(&cfg_path)
        .args(["--allowedTools", "mcp__opti__list_apps,mcp__opti__set_app_choices"])
        .args(["--disable-slash-commands", "--no-session-persistence", "--output-format", "json"])
        .current_dir(review_path().parent().unwrap_or(Path::new(".")))
        .env_remove("CLAUDECODE")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .map_err(|e| format!("starting Claude Code: {e}"))?;
    // read both pipes on threads so a full pipe can't stall the child
    let pipe = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(mut r) = r {
                let _ = r.read_to_string(&mut s);
            }
            s
        })
    };
    let reader = pipe(child.stdout.take().map(|p| Box::new(p) as _));
    let errs = pipe(child.stderr.take().map(|p| Box::new(p) as _));
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > Duration::from_secs(300) => {
                let _ = child.kill();
                return Err("Claude took longer than 5 minutes; stopped it.".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(250)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let text = reader.join().unwrap_or_default();
    let err = errs.join().unwrap_or_default();
    let Ok(v) = json::parse(text.trim()) else {
        let why = err.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("no output");
        return Err(format!("Claude Code failed: {why}"));
    };
    // Claude's closing sentence, plus what the run cost (for the log)
    let result = v.get("result").and_then(Json::str).unwrap_or("").trim();
    let last = result.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("").to_string();
    if v.get("is_error").and_then(Json::as_bool) == Some(true) {
        return Err(if last.is_empty() { "Claude Code reported an error.".into() } else { last });
    }
    let n = |k: &str| v.get(k).and_then(Json::num).unwrap_or(0.0);
    let result = format!(
        "{last} [{} turns, {:.0} s, ${:.2} at API prices]",
        n("num_turns"),
        n("duration_ms") / 1000.0,
        n("total_cost_usd")
    );
    let decisions = std::fs::read_to_string(review_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(3, '\t').collect();
            (f.len() == 3).then(|| parse_choice(f[1]).map(|c| (f[0].to_string(), c, f[2].to_string()))).flatten()
        })
        .collect();
    Ok((result, decisions))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_list_is_valid_json_and_choices_round_trip() {
        let v = json::parse(&TOOLS.replace('\n', "")).expect("TOOLS parses");
        assert!(matches!(v.get("tools"), Some(Json::Arr(a)) if a.len() == 2));
        for c in [Choice::Auto, Choice::Relaunch, Choice::StayClosed, Choice::NeverClose] {
            assert_eq!(parse_choice(choice_key(c)), Some(c));
        }
    }
}
