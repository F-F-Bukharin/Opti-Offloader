# Kill-Optimizer: plan and research

2026-12-06. Status: **real actions work from the CLI** (`plan <mode> --apply`, `restore`, plus `plan`, `top`, `offload`), including restarting background apps onto the iGPU. Not built yet: watcher, tray UI, hotkeys, elevated install. Toolchain: rustc/cargo 1.100.1, stable-x86_64-pc-windows-msvc. Other docs: `PRODUCT.md` (product context), `.impeccable/surfaces/src-ui-rs.md` (UI guidelines), `config.txt` (rules).

Goal: a tiny Rust tool for Windows 11 that culls non-essential background apps while you game or run local AI, then puts everything back. It has three modes: **passive**, **normal** and **aggressive**.

## Decisions (yours)

| Topic | Choice |
|---|---|
| Cull action | **Hybrid.** Kill pure bloat. Freeze and page out apps whose state you want back. Throttle the keepers (EcoQoS plus low priority). Restore everything when the session ends. |
| Trigger | **Auto plus hotkey.** A tiny watcher detects games and LM Studio, culls, and restores on exit. A hotkey or CLI switches mode or overrides. |
| Protected in AI sessions | **LM Studio (Bionic.exe)** and **Claude plus every child it spawned** (MCP servers, bun/claude-mem). Protection follows the process tree, not names. |
| Admin | **One-time install.** One UAC click creates an elevated scheduled task. After that, sessions start with no UAC prompt. |
| UI | **Tray icon plus a small flyout** (3 modes, Restore all, freed RAM/VRAM, culled-app list). Right-click gives a native menu. No other windows; rules stay in `config.txt`. |
| Feedback | **Icon only.** The mode shows on the tray icon, details in its tooltip. No toasts. |
| Look | **Claude Ã— Windows.** Fluent 2 structure (flyout geometry, native controls, Segoe UI, light/dark following Windows) with Claude's material (warm neutrals, one clay accent, the result told in a serif sentence). Sources: `Faculdade/Design Templates/claude` and `/microsoft-fluent`. Sketch: `.impeccable/mocks/claude-windows.png`. |
| Rule defaults (open questions settled) | Claude desktop kept in normal, frozen in aggressive game sessions. NZXT CAM throttled in normal, killed only in aggressive. NVIDIA Broadcast kept in normal. Zen throttled in normal (tabs and audio keep playing), frozen in aggressive. Hotkeys Ctrl+Alt+F9 cycles modes, Ctrl+Alt+F12 restores. |
| iGPU offload | **Yes.** Background apps go to the AMD iGPU so the 5080 is left to games and AI. When a session starts, `[igpu]` apps still on the 5080 are restarted on the iGPU: Chromium/Electron apps with `--use-adapter-luid`, Zen through the Windows preference. `kill-optimizer offload` keeps the Windows preference applied after app updates. |

## What runs on this PC (snapshot 2026-12-06), with the proposed default per mode

Defaults below are mine. Edit them in the config once it exists. Legend: **K** kill, **F** freeze + page out, **T** throttle (EcoQoS + idle priority), **-** leave alone.

| Process (exe) | What it is | RAM | Passive | Normal | Aggressive |
|---|---|---|---|---|---|
| copilotapp, copilotapphost | Copilot | ~400 MB | K | K | K |
| WidgetBoard, MicrosoftStartFeedProvider | Widgets / Start feed | ~75 MB | K | K | K |
| CrossDeviceResume | Phone Link resume | 49 MB | K | K | K |
| esrv, esrv_svc | Intel System Usage Report (telemetry) | ~270 MB | K | K | K |
| DSAService, DSAUpdateService | Intel Driver & Support Assistant | ~160 MB | K | K | K |
| msedge (background, no window) | Edge background | 256 MB | K | K | K |
| Hydra | Hydra launcher | 589 MB | - | K | K |
| CurseForge, Curse.Agent.Host | CurseForge | ~915 MB | - | K | K |
| bun (claude-mem worker + chroma) | Claude memory | ~170 MB+ | - | K (game only) | K (game only) |
| EpicGamesLauncher | Epic | 126 MB | - | K (unless an Epic game) | K |
| RiotClientServices | Riot client | 90 MB | - | K (unless a Riot game) | K (unless a Riot game) |
| XboxPcAppFT, gamingservices | Xbox app | ~100 MB | - | K (unless a Game Pass game) | K |
| RadeonSoftware (AMD host) | AMD Software | 55 MB | - | K | K |
| SignalRgb + QtWebEngineProcess | RGB | ~400 MB | - | T | K |
| zen | Zen browser | up to 4.4 GB | - | T | F |
| Claude | Claude desktop (game sessions) | 1.5-3.3 GB | - | - | F (never in AI sessions) |
| steamwebhelper | Steam UI | ~1 GB | - | T | K (steam.exe stays) |
| Discord | Discord | 700 MB | - | T | K |
| wallpaper64, webwallpaper64 | Wallpaper Engine | ~920 MB | - | T | K |
| NVIDIA Broadcast | Mic/cam noise removal | 676 MB | - | - | K |
| NZXT CAM, cam_helper | Cooler/fans | ~550 MB | - | T | K (warn: fan curve falls back to the hardware default) |
| Services WSearch, SysMain, DiagTrack | Indexer, prefetch, telemetry | - | - | stop | stop |
| Bionic | **LM Studio** | 2.8 GB | protected in AI sessions; F in aggressive game sessions | | |

**Never touch (hard denylist + path check):** System, smss, csrss, wininit, winlogon, services, lsass, svchost (except named services), dwm, explorer, sihost, ctfmon, fontdrvhost, RuntimeBroker, conhost, Registry, Memory Compression, Secure System, MsMpEng (Defender), audiodg + audio services, Realtek (RtkAudUService64), nvcontainer, NVDisplay.Container, **anti-cheat** (vgc, vgk, vgtray, EasyAntiCheat, BEService, FACEIT), the game itself and its launcher, and any protected (PPL) process.

## Research findings (condensed)

- **Measured evidence for "game boosters" barely exists.** The one controlled test found (GHacks 2015, Razer Cortex, 3DMark Fire Strike) was 3072 with the booster vs 3074 without, so no effect. Every other FPS claim is anecdote. So the tool must **measure its own effect**: free RAM, free VRAM, and frame times (PresentMon) before and after.
- **Clear win: freeing committed RAM and VRAM for local LLMs.** Killing browsers and Electron apps returns private bytes, and VRAM is released when GPU apps close. A frozen app keeps its VRAM, so for AI sessions kill instead of freezing where VRAM matters.
- **Probable win for gaming: fewer background CPU wakeups** (frame-time spikes). This comes from EcoQoS plus idle priority (Process Lasso ProBalance style), stopping indexer and telemetry services, and a high-performance power plan if one isn't active. Unverified, so A/B test it.
- **Skip:** "RAM cleaning" loops (working-set trims fault straight back in and can cause stutter). Never purge the standby list while a model is loaded, because LM Studio mmaps models and a purge forces a re-read from disk.
- **Freeze caveats:** a suspended app drops its network sessions (Discord voice would die) and blocks anything waiting on its RPC or locks. Never freeze Discord, launchers with watchdogs, packaged (UWP) apps, or audio/RGB/overlay helpers.
- **Anti-cheat:** never open a handle to the game or an anti-cheat process, never inject, and never change their priority or affinity. Open other processes with minimal rights only (PROCESS_TERMINATE, PROCESS_SUSPEND_RESUME, PROCESS_SET_INFORMATION).

Sources (from the research agents): bitsum.com ProBalance and gaming docs, ghacks.net (2015 booster test; ISLC), techrepublic/windowslatest (EcoQoS), ntdoc.m417z.com (NtSuspendProcess), Discord voice docs, battleye.com FAQ, Microsoft Learn (process access rights, SetProcessInformation).

## Technical design

- **Dependencies: none so far.** The ~20 Windows functions in use (ntdll, kernel32, pdh, advapi32) are declared by hand in `src/sys.rs`, `src/gpu.rs` and `src/offload.rs`. Add `windows-sys` (default-features off, only the needed namespaces) when the tray UI brings many structs. No serde or toml: `config.txt` is parsed line by line.
- **Game detection without handles:** paths come from `NtQuerySystemInformation(SystemProcessIdInformation = 88)`, which needs no process handle, so anti-cheat never sees one. Launcher folders are listed under `[not-games]`.
- **VRAM per app:** the PDH counters Task Manager uses (`GPU Process Memory`, `GPU Adapter Memory`). The discrete GPU is the adapter with the most dedicated memory in use.
- **Snapshot:** one `NtQuerySystemInformation(SystemProcessInformation = 5)` call into **one reused buffer**. On STATUS_INFO_LENGTH_MISMATCH, grow the buffer and retry. Copy into a flat, reused `Vec<Proc>` {pid, ppid, create_time, cpu_time, private_bytes, ws}. Compare names on the u16 slice in place, with no String per process. Look up the full path (QueryFullProcessImageNameW with PROCESS_QUERY_LIMITED_INFORMATION) only for candidates. Identity is `(pid, CreateTime)`, which guards against pid reuse.
- **Protection by ancestry:** the claude.exe tree, the Bionic tree, the game tree and anti-cheat are marked protected before any rule runs. A child counts only if its create time is later than its parent's.
- **Actions:**
  - Kill the tree, children first: TerminateProcess.
  - Freeze: NtSuspendProcess, then one EmptyWorkingSet.
  - Throttle: SetProcessInformation(ProcessPowerThrottling = 4, {Version 1, Control 1, State 1}) + IDLE/BELOW_NORMAL priority + low memory priority.
  - Services: OpenSCManagerW / ControlService / StartServiceW.
- **Watcher:** a message-only window, with `SetTimer` polling the snapshot every 4 s (10 s when idle). It matches game exes under the Steam, Epic and Riot library paths, plus Bionic, plus an optional foreground-fullscreen check. `GetMessageW` blocks, so the idle cost is ~0. The hotkey uses RegisterHotKey. The tray icon uses Shell_NotifyIconW and re-adds itself on the TaskbarCreated message.
- **Elevation:** run `schtasks /Create /TN KillOptimizer /RL HIGHEST ...` once. The normal CLI triggers it with `schtasks /Run`. The elevated side accepts only an action allowlist, never paths or commands, from the request file.
- **Restore journal on disk:** each entry stores (pid, create time, action, previous priority/QoS, command line via NtQueryInformationProcess class 60, cwd). Run resume-all on session end, on Ctrl+C or WM_ENDSESSION, and on startup if a stale journal is found, so a crash never leaves apps frozen. Relaunch killed apps **un-elevated** (through the shell's token), never with our admin token.

## Budgets (targets, not yet measured)

- Watcher at idle: < 0.1% of one core, < 5 MB private memory. Snapshot ~1-3 ms per poll (estimate, measure it). Binary < 500 KB.
- Effect, measured per mode: free RAM, free VRAM (DXGI QueryVideoMemoryInfo), and frame time mean/p99 in one game. Ask before benchmarking, never while you're playing.

## Measured on this PC (2026-12-06, afternoon, LM Studio model loaded)

- **VRAM on the RTX 5080:** 15.0 of 16 GB in use. The model server (llama-server) held 12.7 GB and spilled 1.7 GB into shared memory. Everything else held ~2.4 GB, led by dwm (2.1-2.4 GB per-process). Each other app held under 0.35 GB. Per-app numbers add up to more than the adapter total, because shared surfaces count in every process that uses them.
- **The 8.6 GB seen before the model loaded** was not visible anymore when checked. LM Studio opened at 13:19, the current model server at 13:26. `kill-optimizer top vram` shows it next time.
- **Wallpaper Engine on the iGPU:** 5080 dedicated VRAM fell 42 MB on the first try and 133 MB on the second (15,070 â†’ 14,937 MB). The iGPU then ran at 84% 3D load. Wallpaper Engine used 0.0% of the 5080's 3D engine while idle. 14 apps now have the iGPU preference (list in `igpu-offload.txt`); the others switch at their next launch, not measured yet.
  - **Explained the same evening:** this test launched WE from inside Claude's process tree, which saw the preference. Apps started at login never did, because the preference was only in Claude's private registry copy. See "iGPU offload, built" below.
- **Dry-run build:** binary 250,368 bytes, zero dependencies, 7/7 tests pass. Snapshot of ~430 processes: first call 8.0 ms, then warm mean 5.2-6.2 ms, worst 7.4-8.3 ms (20 runs). That is above the 1-3 ms estimate. Game scan 0.3 ms, rules 0.07 ms.
- **Estimated frees (private bytes of what would be killed, not yet measured after a real kill):** normal ~1.8 GB RAM / 0.13 GB VRAM; aggressive ~7.9 GB RAM / 0.6 GB VRAM.

## Live action tests (2026-12-06, only Notepad and CurseForge, config `tests/notepad-curseforge.txt`)

| Test | Result |
|---|---|
| Throttle Notepad (passive) | Priority Normal â†’ BelowNormal, EcoQoS and low memory priority set; restore put it back to Normal. Pass. |
| Freeze Notepad (normal) | 38 of 38 threads suspended, working set paged out to 0 MB; restore resumed all threads, window responding. Pass. |
| Kill CurseForge (normal) | 9 processes killed, tree first. Measured 1.5 s later: available RAM +363 MB, committed âˆ’946 MB, GPU dedicated âˆ’56 MB. Restore relaunched it with its original `--minimized` flag, parent explorer.exe. Pass. |
| Kill Notepad (aggressive) | Killed, then relaunched by restore from its WindowsApps path (packaged app), parent explorer.exe. Pass. |
| Journal | Written before each change, deleted after a full restore. |

How it works: the journal lives at `%LOCALAPPDATA%\Kill-Optimizer\journal.txt`. `--apply` restores any previous session first. Killed apps are relaunched with explorer.exe as their parent, so they get the desktop user's token and environment, even once the tool runs elevated. Throttle uses below-normal priority, not idle, so Discord voice keeps up when a game loads the CPU. Measurement noise on "available RAM" is about Â±50 MB (a throttle-only run showed +54 MB).

**Not tested yet:** stopping services (needs admin, so it waits for the install step) and real modes with the full `config.txt`. Both only with your OK, never while you play.

## iGPU offload, built (2026-12-06 evening)

Asked for: "turning the optimizer on moves most background tasks, browser included, to the iGPU". You said every MB counts: twenty apps at 40 MB each is 800 MB. Games and Bionic/LM Studio always keep the 5080.

### Root cause: the preferences were never in the real registry
- Claude Desktop is a packaged (MSIX) app. Everything started from inside it, this tool included when Claude runs it, writes HKCU into **Claude's private registry copy**.
- The 14 `GpuPreference=1` entries written this morning existed only there. A `reg query` launched from outside showed none of them.
- So every app started at login (by Explorer) saw no preference and took the 5080. Apps started from Claude's tree saw them and went to the iGPU. That is why the preference looked "ignored" by Chromium and Wallpaper Engine.
- Proven with CurseForge, same exe, no switch:
  - from Claude's tree: iGPU;
  - from Claude's tree with its preference removed: 5080;
  - from WMI or Explorer: 5080.
- **Fix:**
  - `offload` was re-run from outside Claude's tree (through WMI). The real registry now holds 15 preferences.
  - `offload` now refuses to run inside a packaged app's process tree and says why.
  - `plan` prints a note when it runs there.
- Bionic.exe came off the offload list. A Vulkan llama backend would follow the preference onto the iGPU, and AI apps get the 5080.

### What moves an app (measured)
| App kind | How | Result |
|---|---|---|
| Chromium/Electron/CEF (Discord, CurseForge, Hydra) | The Windows preference (real registry) works. On restart the tool also adds Chromium's `--use-adapter-luid=<high>,<low>` right after the exe; it is forwarded to the GPU process and doesn't depend on the registry. The LUID changes every boot and is read through DXGI `EnumAdapterByGpuPreference(MINIMUM_POWER)`. | Discord: 197 â†’ 27 MB on the 5080, 6 â†’ 129 MB on the iGPU. CurseForge: 67 â†’ 18 MB on the 5080. |
| Firefox/Zen | The Windows preference, plain restart. The tool closes its single window cleanly (WM_CLOSE): `browser.startup.page = 3` reopens the session and no crash is counted. | 772 â†’ 27 MB on the 5080, 0 â†’ 740 MB on the iGPU. **The whole 5080 fell 550 MB** (adapter total 25 s later). |
| Qt WebEngine (Radeon Software, SignalRGB) | The switch through `QTWEBENGINE_CHROMIUM_FLAGS` in the relaunched app's environment. | Radeon: 61 â†’ 13 MB on the 5080, 38 MB on the iGPU. SignalRGB: unchanged (19 MB); its Qt Quick view picks its adapter itself. Removed from `[igpu]` so it isn't restarted every session. Next: try `QT_D3D_ADAPTER_INDEX`. |
| Wallpaper Engine | The Windows preference. Its CEF part takes Chromium flags through `cefcommandline` in its config.json. That worked (CEF GPU 139 â†’ 73 MB on the 5080) but was **reverted**: the LUID dies at reboot, and a dead LUID may drop it to software rendering. | Now 115 MB on the 5080, 225 MB on the iGPU (it was 540 MB on the 5080). Open issue: started by Explorer or WMI right after several forced kills, it hung at startup (17 MB, no CPU). From a shell it started fine. Re-check after a reboot. |
| Steam UI | The Windows preference (steam.exe and steamwebhelper). Steam passes no custom switches. Tested CPU rendering: `-cef-disable-gpu` freed ~82 MB at 2.15x idle CPU, `-cef-disable-gpu-compositing` ~82 MB at 1.38x, `-cef-use-vulkan` made it worse. Not applied. | 13 MB on the 5080, 50 MB on the iGPU after a Steam restart. |

A moved app keeps about 20-30 MB of presentation surfaces on the GPU that drives the monitor (more while its window is visible). So an app counts as moved when it holds more on the iGPU than on the 5080, and a session never restarts it twice.

### Built
- New `[igpu]` section in `config.txt`, with a flag per app: none = Chromium switch, `qt` = switch via `QTWEBENGINE_CHROMIUM_FLAGS`, `noswitch` = Windows preference only. Claude is left out on purpose: this tool may run inside it.
- `plan ... --apply` restarts `[igpu]` apps still on the 5080 before the mode runs:
  1. journal `I`;
  2. open the app's top process first, and touch nothing if that fails;
  3. clean close (single-window non-Chromium apps) or terminate;
  4. wait for the real exit;
  5. relaunch with explorer.exe as parent (the shell found by `GetShellWindow`);
  6. journal `i` (done), so `restore` won't start an app you closed yourself later;
  7. wait up to 10 s for its GPU process;
  8. re-plan on the new processes, so the mode's throttle and freeze still apply;
  9. print a `check` line per app saying which GPU it landed on.
- `--no-igpu` turns this off.
- A restart kills **only the app's own processes**: its exe name, or images inside its install folder. It never touches:
  - protected processes (games, AI apps, their launchers and children);
  - another app with its own rule (Zen opened from a Discord link);
  - a program with its own window (Notepad opened from a download).
  
  Mode kills skip those too.
- A restart drops one-shot arguments: everything after `--`, `scheme://` links, and `-osint`/`-url <link>`. Restarting never reopens the link an app was started with.
- An app is skipped while it is protected, killed by the mode, already on the iGPU, started with the current switch and still on the 5080 (so it ignores the switch), in a call (Windows shows its microphone or camera in use), or owning the foreground window.
- `top vram` has an iGPU column. `gpu::read` picks the discrete GPU as the busiest adapter that isn't DXGI's low-power one, so moving apps can't make the iGPU look discrete.
- An independent Opus review found 10 issues. All are fixed except the elevation case (below):
  - switch placement;
  - one-shot arguments replayed on restart;
  - restart loop;
  - unchecked exit wait;
  - half-killed apps;
  - restore relaunching apps closed on purpose;
  - adapter pick;
  - Firefox crash counting;
  - PDH status 1;
  - Explorer choice.
- Binary 342 KB (was 296), zero dependencies, 13/13 tests.

### Where the 5080's VRAM is now (AI session, llama-server loaded)
- llama-server 11.6 GB, plus 2.76 GB spilled into shared memory.
- **LM Studio speech-to-text (Voxtral Realtime 4B, CUDA):**
  - It took 5.8 GB at app start, because `voice.autoLoadModel = true` (`~\.lmstudio\apps\bionic\.internal\settings.json`).
  - It was resident when the LLM loaded, which is why the LLM spilled. Windows has since paged most of it out (927 MB resident).
  - **Your setting:** turn off auto-load of the voice model in LM Studio, then reload the model. Expected: the spill goes away. Tokens/s not measured.
- Windows shell ~2 GB (dwm 1.65 GB, explorer 130, csrss 94, input/start/search/lock hosts ~100): fixed while the monitor is on the 5080.
- Left on the 5080 by background apps: Claude 111 MB (moves at its next start, preference now real), Discord 27-91 MB (presentation; grows while its window is open), Wallpaper Engine 115, SignalRGB 19, WebView2 20 (Windows Search; moves at its next start), Copilot 52 (killed by every mode).

### Monitor on the iGPU (frees the shell's ~2 GB): not recommended for gaming
- The board (ASUS ROG STRIX B850-A) has DP 1.4, which should carry 1440p at 240 Hz (inferred from the bandwidth; ASUS doesn't list it). Its HDMI is capped at 4K60.
- Costs:
  - G-Sync would no longer control the panel.
  - Reflex may not apply.
  - Every frame takes an extra cross-GPU copy. Microsoft's own figures for that copy path are about 16% FPS and 27% display latency.
  
  None of these costs has been measured by an independent reviewer.
- Possibly worth it on days with only LLM work. A/B test it with PresentMon before deciding.

### Done later the same evening (you asked me to do everything I could)
- **LM Studio voice auto-load off.**
  - What changed: `voice.autoLoadModel = false` in `~\.lmstudio\apps\bionic\.internal\settings.json`. The backup is in `%LOCALAPPDATA%\Kill-Optimizer\backups\`.
  - Takes effect at LM Studio's next start: the 5.8 GB Voxtral model no longer loads with the app.
  - Its log shows Voxtral also has an idle TTL, but the app reloaded it 5 s after each TTL unload (14:20:07 â†’ 14:20:12), so the switch is what matters.
- **Bloat cut (passive mode, applied):**
  - Copilot, Widgets, Start feed and Phone Link resume were killed: 13 processes, âˆ’64 MB on the 5080, âˆ’701 MB committed RAM (measured).
  - The Intel telemetry and driver-assistant services need admin (the one-time install).
- **SignalRGB: stays.** Neither Qt's `QT_D3D_ADAPTER_INDEX=1` nor the Chromium flag moved its 19.7 MB. It talks to NVIDIA's driver to control the card's RGB, so that context likely has to live on the 5080.
- **Windows Search WebView2: stays.** After a restart it came back at 46 MB on the 5080. Windows' own shell apps follow the display GPU.
- **Model server and VRAM:**
  - LM Studio starts llama-server with `--fit on --fit-ctx 32000`, so llama.cpp sizes the GPU placement to the VRAM that is free at load time.
  - At 17:28 Voxtral and the background apps were still on the 5080, hence the 2.76 GB spill.
  - **Measured at 18:3x, no reload needed:** Windows moved the spilled part back into VRAM as the background apps left.
    - llama-server in VRAM: 11,624 â†’ **14,050 MB**.
    - Spilled to system RAM: 2,756 â†’ **326 MB**.
    - 5080 total: 15.45 GB, the card is effectively full.
    - A reload would be worse: llama.cpp `--fit` keeps a safety margin at load time.
    - Tokens/s were not measured: the model was busy serving requests and the "before" state was gone.
  - What's left for the model: Voxtral's ~0.93 GB still resident. LM Studio's next start without it, plus `--fit` at load, should give the model that space too.

### Open items
- **Elevation:** relaunching with Explorer as parent gives apps the desktop user's token. A future elevated install still needs the real registry, which a normal-terminal or Task Scheduler run provides.
- SignalRGB's Qt Quick adapter (`QT_D3D_ADAPTER_INDEX`).
- Wallpaper Engine startup when launched by Explorer: check after a reboot.
- Confirm after a reboot that login-started apps land on the iGPU on their own.

## Startup agent, built (2026-12-06 night)

Asked for: an executable that starts at sign-in. First thing, it forces everything non-essential to the iGPU and puts it in efficiency mode, so VRAM and RAM go to what matters. Only foreground apps use resources freely.

- **`opti-loader.exe`:** a second binary over the same library (`src/lib.rs`, `src/agent.rs`), built windowless (`windows_subsystem = "windows"`), so no console flashes at sign-in.
  - **Install:** `--install` copies it, the CLI and the config to `%LOCALAPPDATA%\Programs\Opti-Loader`, writes HKCU `Run\OptiLoader` and starts it with Explorer as parent. Run from inside Claude's container, it reruns itself outside first, because writes to AppData and the registry would otherwise land in Claude's private copy (measured: the `Kill-Optimizer` folder written from Claude's shell doesn't exist outside it).
  - **Other commands:** `--stop` and `--uninstall` release everything. `--for <s>` is for tests.
- **iGPU pass** at start, then at 30 s, 90 s, 3 min and 5 min (apps that start late at sign-in), then discovery every 10 min.
  - It restarts the `[igpu]` apps still on the 5080.
  - Discovery gives the Windows iGPU preference only to background processes on the 5080 that are:
    - windowless (no visible window for that exe name);
    - older than 3 min;
    - using under 512 MB;
    - not a game, AI app, `[keep-gpu]` app or part of Windows.
    
    So Blender or Roblox Studio are never moved behind your back. Each preference it sets is logged and listed in `agent-igpu.txt`.
- **Efficiency mode** (EcoQoS, below-normal priority, low memory priority) applies to every process in your session except:
  - the foreground app's group: its exe name everywhere, plus everything it started (Claude's tools, for example), unless it is the shell;
  - protected processes: games and their trees, AI apps and their trees (Claude too in an AI session), system processes, real-time audio and capture apps (`[protect]`);
  - apps that set themselves above normal (SignalRGB runs High, Firefox raises its GPU process).
  
  A foreground hook (`EVENT_SYSTEM_FOREGROUND`) re-plans on every app switch with no polling, and a 15 s sweep picks up new processes. The current set is kept in `agent-journal.txt`, released on exit, sign-out or `--stop`, and replayed after a crash.
- **Live test** (60 s run outside Claude):
  - 83 processes went into efficiency mode.
  - The foreground app (Discord at that moment) stayed free.
  - At exit all 83 were released and their priorities were back to normal.
  - Discovery set one preference (Snipping Tool, 107 MB on the 5080).
- **Installed** at 18:49. Run key verified from outside, agent running (parent Explorer), 93 processes in efficiency mode.
  - Cost: 0.23 s CPU in its first minute, 6.6 MB private. A steady-state measurement follows below.
  - Binaries: agent 302 KB, CLI 346 KB.

### Opus review of the agent: fixed and reinstalled 19:10
- **HIGH: games inherited efficiency mode from Steam.**
  - A child process inherits its parent's below-normal priority and low memory priority. The agent had slowed `steam.exe`, and it never touches games, so a game launched from Steam would have run slowed for its whole session.
  - Fixes:
    - New `[launchers]` list (Steam, Riot, Epic, Battle.net, EA, Ubisoft, GOG, Playnite, Heroic, Xbox). The agent never slows these.
    - Processes that show the exact efficiency signature without being ours are recorded with their real state (normal).
    - The foreground app and AI apps that inherited it are lifted back to normal. Games are never opened.
  - Checked live: steam.exe Normal, Steam's UI (steamwebhelper) BelowNormal.
- **HIGH: helpers of capture and creative apps** (obs-browser-page, obs-ffmpeg-mux) were slowed and could be offloaded. Everything a `[keep-gpu]` app started is now left alone. Snipping Tool, Screen Clipping, NVIDIA Overlay and ShareX were added to `[keep-gpu]`, and the Snipping Tool preference the first run set was removed.
- **No iGPU restarts while a game runs:** they wait for the next pass.
- **Shell and input:** SearchHost, ShellHost, LockApp and ApplicationFrameHost, plus input-hook apps (AutoHotkey, G HUB, Razer, PowerToys), are in `[protect]`. Apps in a call (microphone or camera in use, read from Windows' own tracker) stay at full power.
- **Alt-Tab:** the shell no longer counts as a foreground app, and switches are debounced by 75 ms (it used to slow and free the app you were leaving twice per switch).
- **Lifecycle:**
  - `--stop` waits for the agent's process to exit.
  - The installer refuses to continue if the old agent doesn't exit.
  - The outside relaunch can't recurse (`--outside` marker, and no plain-child fallback).
  - Failed releases stay in the journal for a retry.
  - `--stop` and `--uninstall` replay a crashed run's journal.
  - Old journals that saved an inherited slowed state as "original" are restored to normal.
- **Not done yet:**
  - iGPU restarts still run on the agent's only thread (at most 15 s per app, at sign-in only). A sign-out in that window waits for them.
  - Running the CLI's `plan --apply` while the agent runs can save the agent's slowed state as "original" (rare).
- **Measured during the review:** 0.86 s CPU in 9.3 min, 7.2 MB private memory, 131 handles (stable), 1 thread. Snapshot 4.0 ms mean / 7.2 ms worst at 497 processes.

### VRAM: the model's load margin
- llama-server is started by LM Studio with `--fit on`, which keeps a 1 GB margin per GPU by default. This build reads `LLAMA_ARG_FIT_TARGET` from the environment, so it is set to 256 (MB) as a user variable, written outside Claude's container. LM Studio has to be restarted to pick it up (done 19:00).
- Loading from the LM Studio window is what applies `--fit`. A CLI load (`lms load`) instead passed a fixed `--n-gpu-layers 14` and left the model almost entirely off the GPU.
- LM Studio's model-loading guardrail (Custom 15.5 GB) blocks this 31.8 GB model; you set it to Relaxed.
- To undo the margin change: `reg delete HKCU\Environment /v LLAMA_ARG_FIT_TARGET /f`.
- Baseline before the margin change: 14.1 GB of the model in VRAM, 326 MB spilled, 60.8 / 62.6 / 72.5 tok/s (200-token runs, greedy).
- **256 MB was too tight.**
  - The card went to 16.55 GB used on 16.30 physical. Windows paged the model in and out of VRAM, the GPU sat idle, and the first prompt hung at "Processing prompt 0%" for over 5 minutes.
  - After the LM Studio restart, the CPU half of the model was also faulted in from a cold disk cache (19k page reads/s).
- **512 MB works (you confirmed it):**
  - The model has 14,554 MB in VRAM (+444 MB over default), now at 64k context.
  - The 5080 is at 15,729 / 16,303 MB (96.5%).
  - Benchmarked at 512 (same test, 64k context): 66.9 / 62.6 / 63.4 tok/s, mean 64.3, against 65.3 at the default margin with 32k context. Same speed within noise. The extra VRAM bought double the context, not speed: this MoE touches ~3B parameters per token, and the extra 444 MB is ~1.5% of its weights.
- **Loading:** start LM Studio normally, not as admin (as admin, `lms` and PDH queries can't reach it). After a restart the first load reads the model from disk (~2.5 min instead of 25 s); turning off "Try mmap()" avoids slow lazy page-ins on the first prompt.

## Tray UI, AI Mode, Relaunch, Apps and Settings (2026-12-06 night, built while you gamed)

Asked for: settings, per-app customization, a SUPER aggressive "AI Mode" that closes everything except the system and Bionic, and a "Relaunch apps" button that brings back apps like Discord, Claude and Zen but not bloat like CurseForge.

- **`src/ui.rs`: the tray icon and flyout,** native Win32 per `.impeccable/surfaces/src-ui-rs.md`.
  - **Tray icon:** a ✻ generated at runtime: clay in Efficient, a clay disc in AI Mode, grey when Off. Tooltip "Opti-Loader · mode · N apps slowed". Right-click opens a menu.
  - **Flyout (360x460):**
    - header and session caption;
    - an Off / Efficient / AI Mode segmented control with the clay pill;
    - the serif result sentence with the ✻ (it pulses while AI Mode closes apps and fades in when the result changes, unless Windows animations are off);
    - a 32 px list (Closed in red, Left open, Slowed, with MB);
    - footer with the hotkey caption and the clay "Relaunch apps (N)" button;
    - the Apps and Settings pages.
  - **Implementation:** owner-drawn real buttons (Tab, Enter/Space, Esc close, Fluent dual focus ring). Theme follows Windows, High Contrast uses system colors, DPI per monitor, DWM rounded corners, closes on focus loss.
- **`src/aimode.rs`: AI Mode.**
  - **Never closes:**
    - Windows itself (images under %SystemRoot%);
    - processes started by a service or by Windows other than Explorer;
    - `[protect]` (anti-cheat, audio, input hooks, capture);
    - the AI apps and their trees;
    - `[essential]` and your "Never close" apps;
    - this tool.
  - **How it closes:** Restart Manager asks the apps to shut down the way Windows Update does. One still showing a window is left open and listed (probably asking to save); the rest are terminated, deepest first. It runs on a worker thread, and the result comes back with freed RAM and VRAM measured.
- **"Relaunch apps":** relaunches closed apps with Explorer as parent, dropping one-shot arguments.
  - **Relaunched:** apps you set to Relaunch, `[relaunch]` (Discord, Claude, Zen, VS Code, Spotify, Steam, OneDrive) and any app that had a window.
  - **Never relaunched:** `[no-relaunch]` (CurseForge, Hydra, launchers' background parts, Copilot, Edge background).
- **`src/prefs.rs`:** mode, settings and your per-app choices in `%LOCALAPPDATA%\Kill-Optimizer\settings.txt`. The mode is remembered, but AI Mode never re-runs at sign-in.
- **Dry run while you played:**
  - AI Mode would close 26 apps: Steam (and the game under it, since "AI Mode also closes games" is on by default), Wallpaper Engine, SignalRGB, Discord, Zen, Radeon Software, ASUS DriverHub, Intel telemetry and others.
  - It would not close anything of Windows, LM Studio and its model server, NVIDIA Broadcast, NZXT CAM, G HUB or Explorer.
  - The first dry run caught Windows helpers outside the Windows folder (Defender's session helper, Search's WebView2, AMD service helpers) and the agent itself. All fixed before anything ever ran for real.
- **Not yet tested live** (it waits for you to stop gaming): the flyout on screen, the tray icon, a real AI Mode run, Relaunch.

### Claude Opus reviews the apps (MCP)

Asked for: "Opus review of apps if there's a connection to the internet and a valid MCP to Claude Code".

- **`src/mcp.rs`:** `opti-loader --mcp` is a stdio MCP server (initialize, tools/list, tools/call, ping) with two tools:
  - `list_apps`: the Apps page's list with path (user folder hidden), running, window, MB, choice and who set it (you, config, claude, default);
  - `set_app_choices`: every decision in one call. The first version took one call per app, and each tool call is a full model turn.
- **"Review with Claude"** (Apps page) checks for Claude Code (PATH, then `~\.local\bin`) and a TCP connection to api.anthropic.com. It then runs `claude -p --model opus --effort medium --tools "" --restricted --strict-mcp-config` with only this server, on a worker thread, with a 5-minute limit.
- **Claude only fills gaps.** Your choices and anything in `config.txt` ([essential], [relaunch], [no-relaunch], norestart rules) are left alone, enforced both in the server and when the agent applies the result. The Apps page marks Claude's choices, and changing one makes it yours.
- **Measured** (real runs, `--review-dry-run`, outside Claude's package):
  - Protocol test: replies for every id, a bad path and a bad choice skipped with reasons, unknown method -32601, no username in the output.
  - First real run: 31 s, 43 decisions. It set CurseForge, Hydra, Epic and Riot to Relaunch, overriding `[no-relaunch]`. That led to the config protection.
  - After the fix: 3 turns, 19 s, $0.09 at API prices, 18 decisions. Fan and pump software stays Never close (from config), Claude's MCP helpers and telemetry Stay closed, SignalRGB and Deadlock Mod Manager Relaunch.

## Four modes, AI Workload pauses, a real window (2026-12-06, 20:30)

Asked for: a movable window with a taskbar button, a full-page view, and four modes: Passive, Normal, Aggressive, and AI Workload ("special, pausing everything"), shown as a wide but thin bar under the other three.

Decided with you:
- **AI Workload pauses instead of closing.** Apps still holding over 200 MB on the 5080 are closed instead, because pausing doesn't free VRAM.
- **Passive kills the heaviest, least used apps** (CurseForge, Deadlock Mod Manager…).

What each mode does (each includes the one before it):

| Mode | What it does |
|---|---|
| Passive | Closes idle bloat: top-level "Stay closed" apps not in front for 10 min, 150 MB+. A game's launchers count as in use while it runs. |
| Normal | Adds efficiency mode for background apps (the old "Efficient"). |
| Aggressive | Idle priority plus trimmed memory; bloat goes after 2 min from 50 MB. |
| AI Workload | Pauses every app but Windows, the AI apps and Never close. Closes 5080 VRAM holders (> 200 MB) and `[no-pause]` apps. Leaves apps in a call and the clipboard owner running. Leaving it resumes everything and relaunches what it closed. |

- **`[no-pause]`:** Discord, ShareX, Flow Launcher, Wox, Listary, Ditto. A paused process with a low-level keyboard or mouse hook makes every key press wait for the hook's timeout, until Windows drops the hook. Those apps get closed instead.
- **Crash safety:** paused.txt is written before anything is suspended. The agent resumes everything in it at start, at exit, and when Windows asks to sign out (a paused app can't answer).
- **Built with Super Army:**
  - Opus built the UI (ui.rs): taskbar window, movable header, full page with three columns, 4 modes plus the AI bar.
  - Sonnet built the engine (aimode.rs, act.rs, rules.rs, config.txt): a shared `plan()` and `close()`, `pause_all`, `resume_all`, `close_bloat`.
  - I wrote the agent wiring.

## Pausing froze the PC; every mode now kills (Opti-Loader, 2026-12-06, 22:00)

**What happened.** You turned on AI Workload during a Deadlock match. Deadlock got a close request, but its window was still up after 500 ms, so it was left running; Steam was then paused. The game hung in fullscreen with the mouse captured, and the mouse lagged badly until Resume 35 s later.

**Research (3 agents).**
- Suspending any GUI process stalls the shell and broadcast messages (Raymond Chen).
- A suspended or starved low-level hook owner stalls every input event until its 300 ms timeout, about 10 times, then Windows silently removes the hook.
- Restart Manager is an installer tool: one app saying no cancels the whole close.
- Process Lasso and GameShift never suspend and never use idle priority; they use below-normal priority plus EcoQoS.
- VRAM is freed only when a process exits.

**Decided with you.** Kill, never pause, and only apps you aren't using.

| Mode | Kills |
|---|---|
| Passive | Heaviest bloat: Stay closed apps, 150 MB+, unused 10 min. |
| Normal | All bloat unused 2 min. Also efficiency mode for background apps. |
| Aggressive | Also any app unused 5 min (Discord while you play); bloat after 30 s. Trims background memory. |
| AI Workload | Everything but Windows, AI apps and Never close apps, at once. Afterwards, anything that starts by itself; apps you open by hand stay. |

- **Never killed by sweeps:**
  - the app in front;
  - games, and their launchers and helpers while they run;
  - apps in a call;
  - apps playing sound (WASAPI);
  - apps over 5% of a core;
  - apps something keeps restarting (3 kills in 10 min).
- **Never close by default:** Zen and Claude.
- **How it kills:**
  1. WM_CLOSE to the app's windows.
  2. Wait 3 s (5 s for games, which go before their launchers).
  3. Terminate the top process, then its helpers.
  4. Sweep for children started meanwhile.
  - A modal "Save changes?" keeps the app alive.
- **Renamed to Opti-Loader.** The installer stops the old agent and removes its folder and its sign-in entry.
- **Reviews.** An Opus review of the ladder found 2 high and 5 medium issues, all fixed:
  - a respawn sweep that could kill kept children;
  - a rounding bug that made hand-opened apps look like strays;
  - kills right after an install;
  - killed save prompts;
  - an old agent that might not have exited.

  A pre-existing bug was fixed too: whole exes were read on the UI thread.
- **Not yet measured:** RAM and VRAM before/after in Aggressive and in AI Workload (you're capturing them). Live kill tests wait until you say you're free.

## Local model tuning, measured (2026-12-06, 23:00)

Setup: Qwen4-35B-A3B Q3_K_XL in Bionic (LM Studio), 5080, Flash Attention on. Benchmarks through the Bionic connector, run one at a time with the GPU idle.

| Setup | Short prompt | 11k prompt, first token | Generation at 11k depth | Spill |
|---|---|---|---|---|
| f16 KV, 64k | 80.6 / 80.2 tok/s | 10.3 s | 48.1 tok/s | 216 MB |
| **Q8 KV, 64k** | 77.9 / 78.1 / 79.0 (other load: 73.5 / 72.6) | 8.9 s (9.8) | **71.1 (67.7)** | 219 (258) MB |
| Q8 + MTP, guesses always | 63.7 / 65.2 | 10.4 s | 75.8 | n/a |
| Q8 + MTP, guesses at 0.75 | 45.2 / 44.3 | n/a | n/a | 425 MB |
| **Q8 KV, 131k context (kept)** | 70.4 / 71.8 | 10.1 s | 70.8 | 349 MB |

- **Q8 KV cache:** −3–9% on short prompts, **+40–48% deep in a conversation**. Kept.
- **MTP:** slower on this mixture-of-experts model (its heads take VRAM, and checking guesses wakes more experts). Off.
- **131k context:** costs about 2%. Kept.
- **Variation between loads:** about 5%, because auto-fit places the model differently each time. Check spill after a reload.
- **Other settings:** Keep Model in Memory on, reasoning budget 12288, repeat penalty 1.0, temperature 0.6 suggested.
- **Not changed:** Bionic's built-in skills (no off switch) cost about 6.6k tokens per chat, now 5% of the window.
## Next steps

1. **Watcher cost:** at 5-6 ms per snapshot, polling every 4 s costs ~0.15% of one core, over the < 0.1% budget. Drive it by events instead: `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` for games (zero cost while idle), plus a slow 15-30 s poll for LM Studio's model server. Measure before and after.
2. ~~Real actions behind `--apply` and `restore`~~ done (see above).
3. Tray icon, flyout and hotkeys per `.impeccable/surfaces/src-ui-rs.md`, then the impeccable finish review and DESIGN.md.
4. One-time install (elevated scheduled task).
5. Measure the effect: free RAM/VRAM before and after each mode, plus LLM tokens/s with and without the spill. Ask before benchmarking.
6. Try separately: LM Studio KV-cache at Q8 may remove the 1.7 GB spill. That is a quality/speed trade, so measure tokens/s and quality before deciding.
7. Repository: https://github.com/F-F-Bukharin/Opti-Offloader

## Open questions

- None blocking.
