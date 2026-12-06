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

## Build

Needs Windows 10 1803+ or 11 and the Rust stable toolchain (MSVC target).

```powershell
cargo build --release
cargo test --release
```

The binary is `target\release\kill-optimizer.exe`. Put `config.txt` next to it, or run it from the project folder.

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
