# Product

<!-- impeccable:product-schema 1 -->

## Platform

windows

(Native Win32 desktop app on Windows 11. Not one of Impeccable's web/ios/android/adaptive values; no native platform reference applies.)

## Stack

Rust, `windows-sys` only, no web runtime, no UI framework. Binary budget < 500 KB. UI drawing technology: delegated (plain Win32 window with system-drawn text and shapes; chosen at build time inside the budget).

## Users

One user: the owner of this PC (Windows 11, RTX 5080 16 GB plus an AMD Radeon iGPU, 62 GB RAM, one 2560x1440 239 Hz monitor). They play PC games (Steam, Epic, Riot with Vanguard) and run local AI in LM Studio (Bionic.exe, llama-server). Claude desktop and Claude Code run all day with ~40 MCP-server child processes. Everyday apps they want kept within reach: Discord, Wallpaper Engine, Zen browser, Steam, SignalRGB, NZXT CAM.

Job: before a game or an AI run, get RAM, VRAM and background CPU back from apps that don't matter right now, without breaking the apps that do. Afterwards, get everything back.

## Product Purpose

Kill-Optimizer culls non-essential background apps while a game or local AI runs, then restores them. Three modes: passive (obvious bloatware only), normal (everyday), aggressive (also Discord and Wallpaper Engine; for the heaviest tasks). Success means measured RAM/VRAM freed, nothing the user needs broken, and nothing left frozen after the session.

## Positioning

- Protection follows the process tree, not names: anything Claude or LM Studio started is safe, so killing "bun" or "node" never breaks Claude.
- Every change is journaled and undone on session end, crash or reboot.
- It reports what it measured (MB of RAM and VRAM freed), never claimed FPS gains. Game boosters' FPS claims are unproven; the one controlled test found 3072 vs 3074.
- Background apps can be moved to the iGPU (Windows per-app GPU preference) so the 5080 is left to games and AI.

## Operating Context

- Mostly automatic: a watcher detects games and LM Studio and applies the current mode, then restores on exit.
- Manual: hotkeys Ctrl+Alt+F9 (cycle mode) and Ctrl+Alt+F12 (restore), the tray icon, and a CLI.
- The UI is opened for seconds at a time, usually right before or after launching a game or loading a model, in a dim room lit by monitor and RGB.
- Feedback is the tray icon only (mode shown on the icon, details on hover). No popups or toasts, especially mid-game.
- Rules live in a plain `config.txt`; there is no rules editor window.

## Capabilities and Constraints

- Actions per app: kill, freeze (suspend + page out), throttle (EcoQoS + low priority), stop service, and GPU offload to the iGPU (persistent; applies at the app's next launch).
- Never touched: Windows core processes, Defender, audio, GPU drivers, anti-cheat (Vanguard, EasyAntiCheat, BattlEye, FACEIT), the game itself, LM Studio's model server.
- No handle is ever opened to a game or anti-cheat process.
- Elevation through a one-time UAC install (elevated scheduled task); no UAC prompts afterwards.
- Budgets (targets, unmeasured): idle watcher < 0.1% of one core and < 5 MB; binary < 500 KB.
- UI surface (decided): tray icon, a small flyout on left-click (three modes, Restore, freed RAM/VRAM readout), a native menu on right-click. Nothing else.

## Brand Commitments

- Name: Kill-Optimizer.
- Binding visual constraint from the user: minimalist.
- Voice: plain and direct; numbers over adjectives.

## Evidence on Hand

Measured on this PC on 2026-12-06 (not marketing claims):
- With the model loaded, apps other than llama-server held ~2.4 GB of the 5080's VRAM. dwm was the largest at ~2.1 GB per-process. The model spilled 1.7 GB into shared memory.
- Moving Wallpaper Engine to the iGPU lowered 5080 dedicated VRAM by 42 MB on the first run and 133 MB on the second.

No FPS, frame-time or tokens/s measurements exist yet. Do not state any.

## Product Principles

1. Measure, don't claim. Every number shown was measured on this machine.
2. Never break what you keep. When unsure, leave it alone.
3. Everything comes back. Restore is always one action away and also runs on its own.
4. Invisible until needed. No interruptions; the icon carries the state.
5. Smallest footprint. The tool must cost less than it frees.
