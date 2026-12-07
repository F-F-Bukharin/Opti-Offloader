# Opti-Offloader (kill-optimizer)

A tiny Windows 11 tool that clears background apps out of the way while you game or run local AI.
- **Culls** background apps by mode:
  - kills bloat;
  - freezes and pages out apps whose state you want back;
  - throttles the keepers (EcoQoS plus below-normal priority).
- **Offloads** background apps (browser, Discord, Wallpaper Engine, Steam UI, …) to the integrated GPU, so the discrete GPU's VRAM is left to the game or the model.
- **Restores** everything afterwards from a journal.

Zero dependencies, about 340 KB.

Games and local-AI apps (LM Studio, llama-server) always come first. They, their launchers and every process they started are protected, and they are never moved to the iGPU.

## The startup agent (opti-offloader.exe)

A windowless background program that runs at every sign-in.

- **First:** moves background GPU work to the iGPU.
  - Restarts the `[igpu]` apps that are still on the discrete GPU.
  - Gives every windowless background app that touches the discrete GPU the Windows "power saving GPU" preference, so it starts on the iGPU from then on.
  - It never does this to apps that own a window (you use those), games, AI apps or anything in `[keep-gpu]`.
- **Then, all the time:** the mode you picked. Each mode does what the one before it does, and more.
  - **Passive** closes idle bloat: your "Stay closed" apps (CurseForge, Deadlock Mod Manager, launchers' background parts…) once they haven't been the app in front for 10 minutes and use 150 MB or more. Nothing is slowed. A game's launcher is never closed while the game runs.
  - **Normal** (the default) adds efficiency mode for every non-essential background process: EcoQoS, below-normal priority and low memory priority, so Windows takes RAM from them first. Only the app in front runs at full power; switching apps flips this instantly, through a foreground hook with no polling.
  - **Aggressive** slows background apps to idle priority, trims their memory, and closes bloat after 2 minutes from 50 MB.
  - **AI Workload** pauses every app except Windows, the AI apps (LM Studio / Bionic and everything they started) and your "Never close" apps. Paused apps keep their state and give their RAM to the pagefile. Apps holding over 200 MB on the discrete GPU are closed instead (pausing doesn't free VRAM), as are `[no-pause]` apps (Discord and others with global keyboard hooks, which would lag every key press while paused). Apps in a call and the clipboard's owner are left running. Leaving AI Workload resumes everything and relaunches what it closed.
  - Never slowed: games and everything they started, AI apps and everything they started, Windows itself, real-time audio and capture apps, and apps that raised their own priority.
- **On sign-out, `--stop` or a crash:** everything is put back: slowed apps from `agent-journal.txt`, paused apps from `paused.txt` (both in `%LOCALAPPDATA%\Kill-Optimizer`, so even a crashed agent's next start wakes them).
- **Log:** `%LOCALAPPDATA%\Kill-Optimizer\agent.log`.

**Window.** Click the ✻ in the tray: Windows' shape, Claude's warm colors. It has a taskbar button, can be moved by its header, and the expand button opens a full page with everything side by side.
- **Passive · Normal · Aggressive**, and under them the thin **AI Workload** bar.
- **Resume apps** (in AI Workload) brings everything back; **Relaunch apps** otherwise restarts what was closed and is wanted back.
- **Apps** sets, per app: Auto, Relaunch, Stay closed (closed when idle), or Never close.
- **Review with Claude** (on the Apps page) has Claude Opus sort the apps nobody has decided yet: fan, pump and input software to Never close, apps you use to Relaunch, updaters and bloat to Stay closed.
  - Needs an internet connection and [Claude Code](https://claude.com/claude-code) signed in. Both are checked first; without them the button says why.
  - It runs `claude -p --model opus` headless with no built-in tools, none of your settings, plugins or hooks, and one MCP server: this exe (`opti-offloader --mcp`) with two tools, `list_apps` and `set_app_choices`.
  - It never changes an app you set yourself or one listed in `config.txt`. Paths are sent with your user folder replaced by `%USERPROFILE%`.
  - Measured: 3 turns, about 20 s, $0.09 at API prices (on a subscription it counts toward your plan's usage).
- **Settings:** start at sign-in, iGPU move, closing idle bloat, whether AI Workload also pauses games, and hotkeys (Ctrl+Alt+F9 cycles Passive/Normal/Aggressive, twice toggles AI Workload; Ctrl+Alt+F12 resumes or relaunches).

Your choices live in `%LOCALAPPDATA%\Kill-Optimizer\settings.txt`, so updates never overwrite them.

```powershell
opti-offloader --install     # copy to %LOCALAPPDATA%\Programs\Opti-Offloader, start at sign-in, start now
opti-offloader --open        # open the flyout of the running agent
opti-offloader --ai-dry-run  # list what AI Workload would pause or close (ai-dry-run.txt), touching nothing
opti-offloader --resume      # resume what AI Workload paused, relaunch what it closed
opti-offloader --review-dry-run  # Claude's app review without applying it (review-dry-run.txt)
opti-offloader --stop        # stop it (everything released)
opti-offloader --uninstall   # stop it and remove it from sign-in
```

Measured cost: about 0.25 s of CPU in its first minute and 6.6 MB of private memory.

## Build

Needs Windows 10 1803+ or 11 and the Rust stable toolchain (MSVC target).

```powershell
cargo build --release
cargo test --release
```

The binaries are `target\release\kill-optimizer.exe` (the CLI) and `target\release\opti-offloader.exe` (the agent). Put `config.txt` next to them, or run them from the project folder. `opti-offloader --install` copies both binaries plus the config.

## Use

```powershell
kill-optimizer plan normal              # dry run: what normal mode would kill, freeze, throttle or move
kill-optimizer plan aggressive --apply  # do it (every change is journaled first)
kill-optimizer restore                  # undo: resume, unthrottle, relaunch killed apps, restart services
kill-optimizer top vram                 # VRAM per app on the discrete GPU and on the iGPU
kill-optimizer offload                  # set the Windows "power saving GPU" preference for [offload] apps
```

**Modes:**
- `passive` cuts only obvious bloat.
- `normal` also kills launchers and throttles chat, browser and RGB apps.
- `aggressive` also freezes the browser and kills Discord and Wallpaper Engine.

**Sessions:** the session is detected automatically (a game under a `[game-paths]` folder, or an `[ai]` app running). Force one with `--game` or `--ai`. `--no-igpu` skips the iGPU restarts.

## How the iGPU offload works

- `offload` writes `GpuPreference=1;` to `HKCU\Software\Microsoft\DirectX\UserGpuPreferences` for each running `[offload]` app. Apps follow it from their next start.
- `plan … --apply` restarts the `[igpu]` apps that still sit on the discrete GPU:
  - Chromium/Electron apps get `--use-adapter-luid=<iGPU>`.
  - Qt WebEngine apps get the same switch through `QTWEBENGINE_CHROMIUM_FLAGS`.
  - Firefox-based apps are closed cleanly so they reopen their session.
- A restart only touches the app's own processes. It skips apps in a call (microphone or camera in use), the app in the foreground, and anything protected.
- **Run `offload` from a normal terminal or Task Scheduler.** Inside a packaged (MSIX) app's process tree (for example a terminal opened from Claude Desktop), Windows redirects the registry writes into that app's private copy, where no other app sees them. The tool detects this and refuses.

## Config

All rules live in `config.txt`:
- `[apps]` (per-mode actions);
- `[services]`;
- `[protect]`;
- `[ai]` / `[ai-protect]`;
- `[game-paths]` / `[not-games]`;
- `[igpu]`;
- `[offload]`.

The file documents its own format.

## Docs

- `PLAN.md`: design, decisions, measurements and next steps.
- `PRODUCT.md`: the product record.
- `.impeccable/surfaces/src-ui-rs.md`: the tray UI direction (not built yet).

## License

MIT
