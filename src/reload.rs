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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Worth a reload only past llama.cpp's fit margin (512 MB here) plus 256 MB really gained.
const WORTH: u64 = 768 << 20;

fn mb(b: u64) -> u64 {
    b >> 20
}

/// How much of lms's stderr is kept (its tail) to say why a command failed.
const ERR_KEEP: usize = 4096;

/// The last non-empty line of lms's stderr; progress bars redraw with `\r`, so that splits too.
fn last_line(err: &str) -> &str {
    err.rsplit(['\n', '\r']).map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

/// `lms <cmd> failed`, plus the last line it printed on stderr when it printed any.
fn failed(cmd: &str, err: &str) -> String {
    match last_line(err) {
        "" => format!("lms {cmd} failed"),
        l => format!("lms {cmd} failed: {l}"),
    }
}

/// Whether the mode changed since `epoch` was read (`None`: not scheduled by a mode, never stale).
fn left(epoch: Option<u32>, now: u32) -> bool {
    epoch.is_some_and(|e| e != now)
}

/// Runs lms hidden; gives up (killing it) after `secs`. Returns stdout.
fn lms(exe: &str, args: &[&str], secs: u64) -> Result<String, String> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("lms: {e}"))?;
    // read on threads: a full pipe would otherwise block lms and the wait below
    let mut out = child.stdout.take().ok_or("lms: no stdout")?;
    let mut err = child.stderr.take().ok_or("lms: no stderr")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    // keeps only the last ERR_KEEP bytes, still reading to the end so lms never blocks
    let err_reader = std::thread::spawn(move || {
        let (mut tail, mut chunk) = (Vec::with_capacity(ERR_KEEP + 1024), [0u8; 1024]);
        while let Ok(n @ 1..) = err.read(&mut chunk) {
            tail.extend_from_slice(&chunk[..n]);
            if tail.len() > ERR_KEEP {
                tail.drain(..tail.len() - ERR_KEEP);
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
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
    let err = err_reader.join().unwrap_or_default();
    if status.success() { Ok(text) } else { Err(failed(args.first().unwrap_or(&""), &err)) }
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

/// Bumped on every mode change, so a reload scheduled for one AI Workload entry doesn't run
/// after you left it (or in the next entry).
pub static EPOCH: AtomicU32 = AtomicU32::new(0);
/// One reload at a time.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Worth a reload only if cleanup gave back this much discrete-GPU memory: a model that was
/// already fully on the GPU gains nothing, and a reload costs its prompt cache.
const GAIN: u64 = 256 << 20;

fn is_loaded(exe: &str, id: &str) -> Option<bool> {
    lms(exe, &["ps", "--json"], 30).and_then(|o| loaded(&o)).ok().map(|m| m.iter().any(|x| x.id == id))
}

/// Reloads the loaded LLMs if enough GPU memory is free to gain from it and none is busy.
/// `vram_before`: the discrete GPU's used memory before AI Workload cleaned up; with it, the
/// reload also needs the cleanup to have freed `GAIN`. `epoch`: `EPOCH` when it was scheduled.
/// Returns whether it reloaded, and a sentence for the log.
pub fn run(vram_before: Option<u64>, epoch: Option<u32>) -> (bool, String) {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return (false, "model reload skipped: one is already running".into());
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Release);
        }
    }
    let _done = Done;
    let gone = || left(epoch, EPOCH.load(Ordering::Acquire));
    if gone() {
        return (false, "model reload skipped: you left AI Workload".into());
    }
    let mut snap = Snapshot::new();
    if snap.refresh().is_err() || !crate::aimode::running(&snap.t, "llama-server.exe", "") {
        return (false, "model reload: no local model loaded".into());
    }
    // the image generator holds the GPU on purpose: loading the model on top of it would fight it
    if crate::aimode::running(&snap.t, "sd-server.exe", "") {
        return (false, "model reload skipped: sd-server is running".into());
    }
    // a llama-server of its own (no Bionic / LM Studio) isn't lms's to manage, and lms without
    // the app running starts a headless one
    if !crate::aimode::running(&snap.t, "Bionic.exe", "") && !crate::aimode::running(&snap.t, "LM Studio.exe", "") {
        return (false, "model reload skipped: Bionic / LM Studio isn't running".into());
    }
    let (Some(total), Ok(v)) = (crate::gpu::high_perf_total(), crate::gpu::read()) else {
        return (false, "model reload: GPU memory unreadable".into());
    };
    let free = total.saturating_sub(v.adapter_used);
    if free < WORTH {
        return (false, format!("model reload skipped: {} MB of GPU memory free, too little to gain", mb(free)));
    }
    if let Some(before) = vram_before {
        let gained = before.saturating_sub(v.adapter_used);
        if gained < GAIN {
            return (false, format!("model reload skipped: cleanup freed only {} MB of GPU memory", mb(gained)));
        }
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
        // lms ps and the earlier loads took a while: stop before taking this model off the GPU
        if gone() {
            return (!names.is_empty(), "model reload stopped: you left AI Workload".into());
        }
        if let Err(e) = lms(&exe, &["unload", &m.id], 60) {
            // a timed-out unload may still have happened: only stop if the model is still there
            if is_loaded(&exe, &m.id) != Some(false) {
                return (!names.is_empty(), format!("model reload: {e}; {} stays loaded as it was", m.name));
            }
        }
        // Same identifier and slots, so clients and chats keep working. Never --context-length:
        // it turns llama.cpp's fit off and the model loads with 0 GPU layers (seen 2026-12-11);
        // the saved config already holds the context.
        let par = m.parallel.max(1).to_string();
        let args = ["load", m.key.as_str(), "-y", "--identifier", m.id.as_str(), "--parallel", par.as_str()];
        if let Err(e) = lms(&exe, &args, 300) {
            // a load that timed out can still finish in the app: check before loading again.
            // Only this retry looks at `gone()`: the first load above must run, the model is unloaded by now.
            if is_loaded(&exe, &m.id) != Some(true) {
                if gone() {
                    return (!names.is_empty(), format!("model reload: {} didn't load again ({e}) and you left AI Workload; load it in Bionic", m.name));
                }
                if lms(&exe, &["load", &m.key, "-y", "--identifier", &m.id], 300).is_err() && is_loaded(&exe, &m.id) != Some(true) {
                    return (!names.is_empty(), format!("model reload: {} didn't load again ({e}); load it in Bionic", m.name));
                }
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

    #[test]
    fn leaving_the_mode_stops_a_scheduled_reload() {
        assert!(!super::left(None, 7), "a manual reload has no epoch");
        assert!(!super::left(Some(3), 3));
        assert!(super::left(Some(3), 4));
    }

    #[test]
    fn failure_text_has_the_last_stderr_line() {
        assert_eq!(super::last_line("Loading 10%\rLoading 90%\rError: model not found\r\n\n"), "Error: model not found");
        assert_eq!(super::last_line("first\n  second line  \n"), "second line");
        assert_eq!(super::last_line(" \n\r\n"), "");
        assert_eq!(super::failed("load", "x\nError: no such model\n"), "lms load failed: Error: no such model");
        assert_eq!(super::failed("unload", ""), "lms unload failed");
    }

    #[test]
    fn keeps_stderr_of_a_failed_command() {
        // cmd stands in for lms: `dir` of a missing folder fails and says why on stderr
        let e = super::lms("cmd", &["/c", "dir", r"C:\no-such-folder-opti-loader"], 20).unwrap_err();
        assert!(e.starts_with("lms /c failed: ") && e.len() > "lms /c failed: ".len(), "{e}");
    }
}
