//! Kill-Optimizer: culls background apps while you game or run local AI.
//! `plan` is a dry run; `plan --apply` acts and journals every change; `restore` undoes them.

use kill_optimizer::rules::{Act, Classifier, Config, Mode, Session, Via, eq_name};
use kill_optimizer::sys::{self, Snapshot};
use kill_optimizer::{act, detect, gpu, load_config, offload, pick_session};
use std::time::{Duration, Instant};

const USAGE: &str = "\
kill-optimizer plan [passive|normal|aggressive] [--game|--ai] [--apply] [--no-igpu]
    Shows what the mode would kill, freeze or throttle right now. Changes nothing
    unless --apply is given; then every change is journaled first. [igpu] apps still
    on the discrete GPU are restarted on the iGPU first (--no-igpu skips that).
kill-optimizer restore
    Undo the last --apply: resume, unthrottle, relaunch killed apps, start services.
kill-optimizer top [ram|vram]
    RAM and dedicated VRAM per app, biggest first.
kill-optimizer offload [--undo]
    Move the [offload] apps to the iGPU (Windows graphics preference; applies at their next launch).
kill-optimizer ai-services install | uninstall | sync | stop | start | flush-dwm [--force]
    install    register the elevated task that stops/starts the [ai-services] and flushes leaked DWM VRAM (admin; run again after editing config.txt)
    uninstall  remove that task and its Program Files copy (admin)
    sync       stop or start the [ai-services] to match the current mode, as the task does
    stop       stop every [ai-services] service now and record them (admin)
    start      start again the services that stop or sync recorded (admin)
    flush-dwm  restart dwm.exe if it holds >= 1200 MB on the discrete GPU (--force: always; admin)
Options: --config <file>   (default: config.txt beside the exe, then in the current folder)";

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let result = load_config(&mut args).and_then(|(cfg, from)| match args.first().map(String::as_str) {
        Some("plan") => plan(&cfg, &from, &args[1..]),
        Some("top") => top(&args[1..]),
        Some("restore") => act::restore(),
        Some("ai-services") => ai_services(&cfg, args.get(1).map(String::as_str), &args[1..]),
        Some("offload") => offload::run(&cfg, args.iter().any(|a| a == "--undo")),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    });
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn name_of(s: &Snapshot, i: usize) -> String {
    String::from_utf16_lossy(s.t.name(i))
}

fn ms(d: Duration) -> String {
    format!("{:.2} ms", d.as_secs_f64() * 1000.0)
}

const MB: u64 = 1 << 20;

struct Row {
    first: usize,
    act: Act,
    procs: u32,
    ram: u64,
    vram: u64,
    igpu: u64,
}

/// Dedicated bytes (discrete GPU, other GPUs) of every process with this exe name.
fn app_vram(snap: &Snapshot, v: &gpu::Vram, name: &str) -> (u64, u64) {
    let lower = name.to_ascii_lowercase();
    (0..snap.t.procs.len()).filter(|&i| eq_name(snap.t.name(i), &lower)).fold((0, 0), |(d, o), i| {
        let pid = snap.t.procs[i].pid;
        (d + v.of(pid), o + v.off(pid))
    })
}

fn plan(cfg: &Config, cfg_from: &str, args: &[String]) -> Result<(), String> {
    let mut mode = Mode::Normal;
    let mut forced: Option<Session> = None;
    let mut apply = false;
    let mut igpu_on = true;
    for a in args {
        match a.as_str() {
            "--apply" => apply = true,
            "--no-igpu" => igpu_on = false,
            "--game" => forced = Some(Session { game: true, ai: forced.map_or(false, |s| s.ai) }),
            "--ai" => forced = Some(Session { game: forced.map_or(false, |s| s.game), ai: true }),
            other => mode = Mode::parse(other).ok_or_else(|| format!("unknown argument {other:?}\n{USAGE}"))?,
        }
    }

    // One session at a time: undo the previous one before applying a new mode.
    if apply && act::journal_path().exists() {
        println!("restoring the previous session first");
        act::restore()?;
        println!();
    }

    // Snapshot cost: the first call sizes the buffer, then warm calls are what the watcher pays.
    let mut snap = Snapshot::new();
    let t = Instant::now();
    snap.refresh()?;
    let first = t.elapsed();
    let (mut sum, mut worst) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..20 {
        let t = Instant::now();
        snap.refresh()?;
        let d = t.elapsed();
        sum += d;
        worst = worst.max(d);
    }
    let n = snap.t.procs.len();

    let t = Instant::now();
    let mut path = Vec::new();
    let det = detect(cfg, &snap, &mut path);
    let detect_time = t.elapsed();
    let (s, assumed) = pick_session(&det, forced);
    let (games, ais) = (&det.games, &det.ais);

    let me = unsafe { sys::GetCurrentProcessId() };
    let mut c = Classifier::default();
    let t = Instant::now();
    c.run(cfg, &snap.t, mode, s, &det.root, me);
    let classify = t.elapsed();

    let vram = gpu::read();
    let vram_of = |pid: u32| vram.as_ref().map_or(0, |v| v.of(pid));
    // The iGPU, if there is one besides the discrete GPU. LUIDs change each boot.
    let igpu = match &vram {
        Ok(v) if igpu_on && !cfg.igpu.is_empty() => {
            gpu::low_power_luid().filter(|&l| !gpu::pdh_name(l).eq_ignore_ascii_case(&v.adapter))
        }
        _ => None,
    };
    let moves = match (&vram, igpu) {
        (Ok(v), Some(l)) => act::igpu_moves(cfg, &snap.t, &c, v, l),
        _ => Vec::new(),
    };

    // Group by (exe name, action). Unmatched children of a killed app die with it (tree kill).
    let mut rows: Vec<Row> = Vec::new();
    for i in 0..n {
        let mut owner = i;
        let mut act = c.acts[i];
        if act == Act::Keep {
            if c.protected[i] {
                continue;
            }
            let mut j = i;
            let mut found = false;
            for _ in 0..64 {
                match c.parent(&snap.t, j) {
                    Some(k) if c.acts[k] == Act::Kill => {
                        owner = k;
                        found = true;
                        break;
                    }
                    Some(k) => j = k,
                    None => break,
                }
            }
            if !found {
                continue;
            }
            act = Act::Kill;
        }
        let p = snap.t.procs[i];
        let pos = rows.iter().position(|r| r.act == act && snap.t.name(r.first) == snap.t.name(owner));
        let r = match pos {
            Some(k) => &mut rows[k],
            None => {
                rows.push(Row { first: owner, act, procs: 0, ram: 0, vram: 0, igpu: 0 });
                rows.last_mut().unwrap()
            }
        };
        r.procs += 1;
        r.ram += p.private;
        r.vram += vram_of(p.pid);
    }
    rows.sort_by(|a, b| b.act.cmp(&a.act).then(b.ram.cmp(&a.ram)));

    let list = |idx: &[usize]| {
        let mut v: Vec<String> = Vec::new();
        for &i in idx {
            let nm = name_of(&snap, i);
            if !v.iter().any(|x| x.eq_ignore_ascii_case(&nm)) {
                v.push(nm);
            }
        }
        v.join(", ")
    };
    println!("Kill-Optimizer plan: {}", if apply { "applying" } else { "dry run, nothing was changed" });
    let session = match (s.game, s.ai) {
        _ if assumed => "none detected, planned as a game session".to_string(),
        (true, true) => format!("game ({}) + AI ({})", list(games), list(ais)),
        (true, false) => format!("game ({})", list(games)),
        _ => format!("AI ({})", list(ais)),
    };
    println!("mode {} | session {}{}", mode.label(), session, if forced.is_some() { " (forced)" } else { "" });
    println!("config {cfg_from}");
    println!(
        "snapshot {n} processes: first {}, warm mean {} / worst {} (20 runs); game scan {}; rules {}",
        ms(first), ms(sum / 20), ms(worst), ms(detect_time), ms(classify)
    );
    println!();
    println!("{:<10}{:<32}{:>6}{:>10}{:>10}", "action", "app", "procs", "RAM MB", "VRAM MB");
    let (mut free_ram, mut free_vram) = (0u64, 0u64);
    for r in &rows {
        let label = match r.act {
            Act::Kill => "kill",
            Act::Freeze => "freeze",
            Act::Throttle => "throttle",
            Act::Keep => "keep",
        };
        if r.act == Act::Kill {
            free_ram += r.ram;
            free_vram += r.vram;
        }
        println!("{:<10}{:<32}{:>6}{:>10}{:>10}", label, name_of(&snap, r.first), r.procs, r.ram / MB, r.vram / MB);
    }
    let services: Vec<&str> =
        cfg.services.iter().filter(|(_, on)| on[mode as usize]).map(|(name, _)| &**name).collect();
    if !services.is_empty() {
        println!("{:<10}{} (if running)", "stop", services.join(", "));
    }
    if rows.is_empty() && services.is_empty() {
        println!("(nothing to do in this mode)");
    }
    println!();
    let protected = c.protected.iter().filter(|&&p| p).count();
    println!("protected: {protected} processes (system, anti-cheat, game and AI trees, this tool)");
    match &vram {
        Ok(v) => println!(
            "would free about {} MB RAM and {} MB VRAM (killed apps only: frozen apps keep their VRAM, throttled apps keep everything)\nGPU {}: {} MB dedicated in use",
            free_ram / MB, free_vram / MB, v.adapter, v.adapter_used / MB
        ),
        Err(e) => println!("would free about {} MB RAM (killed apps only); VRAM unknown: {e}", free_ram / MB),
    }
    if let Some(l) = igpu {
        println!();
        println!("[igpu] apps (restarted with --use-adapter-luid={},{} to render on the iGPU):", l.0, l.1);
        for m in &moves {
            let what = match (m.skip, m.via) {
                (None, Via::Switch) => "restart".to_string(),
                (None, Via::QtEnv) => "restart (switch via QTWEBENGINE_CHROMIUM_FLAGS)".to_string(),
                (None, Via::Plain) => "restart (Windows iGPU preference, no switch)".to_string(),
                (Some(why), _) => format!("stay: {why}"),
            };
            println!(
                "  {:<26}{:>4} procs {:>6} MB discrete GPU {:>6} MB iGPU   {what}",
                name_of(&snap, m.root), m.procs, m.dgpu / MB, m.igpu / MB
            );
        }
        if moves.is_empty() {
            println!("  (none running)");
        }
        if moves.iter().any(|m| m.skip.is_none() && m.via == Via::Plain) {
            if let Some(pkg) = offload::packaged_ancestor(&snap) {
                println!("  note: running inside {pkg}; apps without the switch rely on the Windows preference,");
                println!("        which only counts if `kill-optimizer offload` was run from a normal terminal");
            }
        }
    } else if igpu_on && !cfg.igpu.is_empty() {
        println!("[igpu] apps stay put: no second GPU found (or VRAM counters unavailable)");
    }
    if !apply {
        return Ok(());
    }

    let (ram0, commit0) = act::mem();
    let base = (ram0, commit0, vram.as_ref().ok().map(|v| v.adapter_used as i64));
    let mut restarted = Vec::new();
    if let Some(l) = igpu.filter(|_| moves.iter().any(|m| m.skip.is_none())) {
        println!();
        let mut report = Vec::new();
        restarted = act::igpu_restart(cfg, &snap, &c, &moves, l, &mut report)?;
        for line in &report {
            println!("{line}");
        }
    }
    if !restarted.is_empty() {
        // Wait (up to 10 s) until each app's GPU process is up on the iGPU, then plan again on
        // the new processes so the mode's throttle/freeze applies to the restarted apps too.
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(500));
            snap.refresh()?;
            let Ok(v) = gpu::read() else { break };
            if restarted.iter().all(|nm| {
                let (d, o) = app_vram(&snap, &v, nm);
                o > 0 && act::moved(d, o)
            }) {
                break;
            }
        }
        snap.refresh()?;
        let det = detect(cfg, &snap, &mut path);
        let (s, _) = pick_session(&det, forced);
        c.run(cfg, &snap.t, mode, s, &det.root, me);
    }
    act::apply(cfg, &snap, &c, mode, base)?;
    if !restarted.is_empty() {
        snap.refresh()?;
        if let Ok(v) = gpu::read() {
            for nm in &restarted {
                let (d, o) = app_vram(&snap, &v, nm);
                // A moved app keeps ~20-30 MB of presentation surfaces on the display's GPU.
                let verdict = if act::moved(d, o) { "on the iGPU" } else { "STILL MOSTLY ON THE DISCRETE GPU" };
                println!("check     {nm}: {} MB discrete GPU, {} MB iGPU ({verdict})", d / MB, o / MB);
            }
        }
    }
    Ok(())
}

fn top(args: &[String]) -> Result<(), String> {
    let by_vram = match args.first().map(String::as_str) {
        None | Some("ram") => false,
        Some("vram") => true,
        Some(other) => return Err(format!("unknown argument {other:?}\n{USAGE}")),
    };
    let mut snap = Snapshot::new();
    snap.refresh()?;
    let vram = gpu::read();
    let mut rows: Vec<Row> = Vec::new();
    for i in 0..snap.t.procs.len() {
        let p = snap.t.procs[i];
        let (v, o) = vram.as_ref().map_or((0, 0), |g| (g.of(p.pid), g.off(p.pid)));
        let name = snap.t.name(i);
        match rows.iter_mut().find(|r| {
            let rn = snap.t.name(r.first);
            rn.len() == name.len() && eq_name(rn, &String::from_utf16_lossy(name).to_ascii_lowercase())
        }) {
            Some(r) => {
                r.procs += 1;
                r.ram += p.private;
                r.vram += v;
                r.igpu += o;
            }
            None => rows.push(Row { first: i, act: Act::Keep, procs: 1, ram: p.private, vram: v, igpu: o }),
        }
    }
    if by_vram {
        rows.retain(|r| r.vram > 0 || r.igpu > 0);
        rows.sort_by(|a, b| b.vram.cmp(&a.vram).then(b.igpu.cmp(&a.igpu)));
    } else {
        rows.sort_by(|a, b| b.ram.cmp(&a.ram));
    }
    println!("{:<34}{:>6}{:>10}{:>10}{:>10}", "app", "procs", "RAM MB", "VRAM MB", "iGPU MB");
    for r in rows.iter().take(if by_vram { 40 } else { 25 }) {
        println!(
            "{:<34}{:>6}{:>10}{:>10}{:>10}",
            name_of(&snap, r.first), r.procs, r.ram / MB, r.vram / MB, r.igpu / MB
        );
    }
    match &vram {
        Ok(v) => println!(
            "\nGPU {}: {} MB dedicated in use. Per-app VRAM can add up to more: shared surfaces count in each process that uses them.",
            v.adapter, v.adapter_used / MB
        ),
        Err(e) => println!("\nVRAM unknown: {e}"),
    }
    Ok(())
}

/// `ai-services install|uninstall|sync|stop|start|flush-dwm`: the services AI Workload pauses.
fn ai_services(cfg: &kill_optimizer::rules::Config, what: Option<&str>, args: &[String]) -> Result<(), String> {
    use kill_optimizer::aisvc;
    match what {
        Some("install") => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let dir = exe.parent().ok_or("can't tell where kill-optimizer.exe is")?;
            println!("{}", aisvc::install(dir)?);
        }
        Some("uninstall") => println!("{}", aisvc::uninstall(cfg)?),
        Some("sync") => println!("{}", aisvc::sync(cfg)?.join("\n")),
        Some("stop") => println!("{}", aisvc::stop(cfg, None)?.join("\n")),
        Some("start") => println!("{}", aisvc::start(cfg, &[])?.join("\n")),
        Some("flush-dwm") => {
            let force = args.iter().any(|a| a == "--force");
            let lines = aisvc::flush_dwm(force)?;
            if lines.is_empty() {
                println!("dwm.exe is below the {} MB flush threshold (use --force to flush anyway)", aisvc::DWM_FLUSH_THRESHOLD >> 20);
            } else {
                println!("{}", lines.join("\n"));
            }
        }
        _ => return Err("ai-services install | uninstall | sync | stop | start | flush-dwm [--force]".into()),
    }
    Ok(())
}
