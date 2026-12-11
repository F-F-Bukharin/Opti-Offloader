//! After AI Workload frees the discrete GPU, reloads the idle local model (Bionic / LM Studio)
//! so llama.cpp's automatic fit, which places layers when the model loads, can use the memory
//! that was freed. Measured on 2026-12-11 (RTX 5080, Qwen4-35B-A3B): the same model loaded
//! again after cleanup ran 9% faster alone (73.5 -> 80 tok/s) and 11% faster with 4 requests
//! at once (128 -> 142 tok/s).
//!
//! It never starts the app: `lms` launched while Bionic is closed starts a headless Bionic
//! that blocks the window from opening, so nothing runs unless llama-server already does.

use crate::json::{self, Json};
use crate::sys::Snapshot;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Worth a reload only past llama.cpp's fit margin (512 MB here) plus 256 MB really gained.
const WORTH: u64 = 768 << 20;

fn mb(b: u64) -> u64 {
    b >> 20
}

/// Runs lms hidden; gives up (killing it) after `secs`. Returns stdout.
fn lms(exe: &str, args: &[&str], secs: u64) -> Result<String, String> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("lms: {e}"))?;
    // read on a thread: a full pipe would otherwise block lms and the wait below
    let mut out = child.stdout.take().ok_or("lms: no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| format!("lms: {e}"))? {
            break st;
        }
        if start.elapsed() > Duration::from_secs(secs) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("lms {} took over {secs} s", args.first().unwrap_or(&"")));
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let text = reader.join().unwrap_or_default();
    if status.success() { Ok(text) } else { Err(format!("lms {} failed", args.first().unwrap_or(&""))) }
}

struct Loaded {
    key: String,
    id: String,
    name: String,
    parallel: u64,
    idle: bool,
}

fn loaded(ps: &str) -> Result<Vec<Loaded>, String> {
    let Json::Arr(items) = json::parse(ps.trim())? else { return Err("lms ps: not a list".into()) };
    let s = |j: &Json, k: &str| j.get(k).and_then(Json::str).unwrap_or("").to_string();
    let n = |j: &Json, k: &str| j.get(k).and_then(Json::num).unwrap_or(0.0) as u64;
    Ok(items
        .iter()
        .filter(|m| m.get("type").and_then(Json::str) == Some("llm"))
        .map(|m| Loaded {
            key: s(m, "modelKey"),
            id: s(m, "identifier"),
            name: s(m, "displayName"),
            parallel: n(m, "parallel"),
            idle: m.get("status").and_then(Json::str) == Some("idle") && n(m, "queued") == 0,
        })
        .collect())
}

/// Reloads the loaded LLMs if enough GPU memory is free to gain from it and none is busy.
/// Returns whether it reloaded, and a sentence for the log.
pub fn run() -> (bool, String) {
    let mut snap = Snapshot::new();
    if snap.refresh().is_err() || !crate::aimode::running(&snap.t, "llama-server.exe", "") {
        return (false, "model reload: no local model loaded".into());
    }
    let (Some(total), Ok(v)) = (crate::gpu::high_perf_total(), crate::gpu::read()) else {
        return (false, "model reload: GPU memory unreadable".into());
    };
    let free = total.saturating_sub(v.adapter_used);
    if free < WORTH {
        return (false, format!("model reload skipped: {} MB of GPU memory free, too little to gain", mb(free)));
    }
    let exe = std::env::var("USERPROFILE").map(|h| format!(r"{h}\.lmstudio\bin\lms.exe")).unwrap_or_default();
    if !std::path::Path::new(&exe).is_file() {
        return (false, "model reload: lms not found".into());
    }
    let models = match lms(&exe, &["ps", "--json"], 30).and_then(|o| loaded(&o)) {
        Ok(m) if m.is_empty() => return (false, "model reload: no LLM loaded".into()),
        Ok(m) => m,
        Err(e) => return (false, format!("model reload: {e}")),
    };
    if let Some(busy) = models.iter().find(|m| !m.idle) {
        return (false, format!("model reload skipped: {} is answering", busy.name));
    }
    let start = Instant::now();
    let mut names = Vec::new();
    for m in &models {
        if m.key.is_empty() || m.id.is_empty() {
            continue;
        }
        if let Err(e) = lms(&exe, &["unload", &m.id], 60) {
            return (false, format!("model reload: {e}"));
        }
        // Same identifier and slots, so clients and chats keep working. Never --context-length:
        // it turns llama.cpp's fit off and the model loads with 0 GPU layers (seen 2026-12-11);
        // the saved config already holds the context.
        let par = m.parallel.max(1).to_string();
        let args = ["load", m.key.as_str(), "-y", "--identifier", m.id.as_str(), "--parallel", par.as_str()];
        if let Err(e) = lms(&exe, &args, 300) {
            // never leave the model unloaded: one plain retry with its saved settings
            if lms(&exe, &["load", &m.key, "-y", "--identifier", &m.id], 300).is_err() {
                return (!names.is_empty(), format!("model reload: {} didn't load again ({e}); load it in Bionic", m.name));
            }
        }
        names.push(m.name.clone());
    }
    (
        !names.is_empty(),
        format!("reloaded {} in {} s to use the freed GPU memory ({} MB free before)", names.join(", "), start.elapsed().as_secs(), mb(free)),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_lms_ps() {
        let ps = r#"[{"type":"llm","modelKey":"local/qwen-4-optimal","displayName":"Qwen 4 Optimal","identifier":"local/qwen-4-optimal",
            "quantization":{"name":"IQ3_XXS","bits":3},"contextLength":131072,"parallel":4,"status":"idle","queued":0},
            {"type":"embedding","modelKey":"nomic","identifier":"nomic","status":"idle","queued":0}]"#;
        let m = super::loaded(ps).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].key.as_str(), m[0].parallel, m[0].idle), ("local/qwen-4-optimal", 4, true));
        let busy = ps.replace(r#""status":"idle","queued":0},"#, r#""status":"generating","queued":1},"#);
        assert!(!super::loaded(&busy).unwrap()[0].idle);
    }
}
