---
version: 1
slug: "src-ui-rs"
primary_target: "src/ui.rs"
related_targets: []
---

# Surface: tray flyout (src/ui.rs)

Mode: Operate. Opened from the tray icon for a few seconds before or after starting a game or loading a model, often in a dim room. Job: see which mode is on, what was freed, and what got culled; switch mode or restore; close. Constraints: native Win32 only, part of a < 500 KB binary (dry-run build measured 250 KB), no web runtime. Feedback outside the flyout is the tray icon only (mode on the icon, details in the tooltip); no toasts.

Sources the user supplied for this direction: `Faculdade\Design Templates\claude\DESIGN.md` and `Faculdade\Design Templates\microsoft-fluent\DESIGN.md`. Read both before building.

Controls stay standard Windows controls: real BUTTON controls (owner-drawn), Tab order, Enter/Space to press, Esc and focus loss close the flyout, Fluent dual focus ring. Sizes scale with the window DPI. Theme follows the Windows app theme (AppsUseLightTheme); dark is the user's default. In High Contrast, drop the palette and use system colours.

## Direction contract

THESIS: Windows owns the structure, Claude owns the voice. A Windows 11 tray flyout in shape and behaviour, made of Claude's warm material, with the result told as one calm serif sentence. It refuses booster chrome (gauges, a BOOST button, neon) and the cold grey stock flyout.

OWN-WORLD: Dark: base #262624, rows #30302e, sunken #1f1e1d, hairline #3d3c39, text #faf9f5, muted #c2c0b6, subtle #9c9a92. Light: base #faf9f5, rows #ffffff, sunken #f0eee6, hairline #e8e6dc, text #141413, muted #3d3d3a, subtle #73726c. One accent, clay: dark #d97757 with #141413 text, light #b4502c with white text. Killed text #e87070 dark / #b53333 light is the only other colour. No cool greys. Segoe UI Variable Text 14/20 for all chrome, 12/16 captions; the summary sentence in Sitka Text 20/28 regular (Georgia fallback), never bold. 8px flyout corners and shadow from DWM, 4px controls, 1px hairlines, solid base (no acrylic, gradient or glow). Sentence case.

STORY: In under two seconds the user knows the mode, the memory freed, and which apps were culled. They press a mode or Restore all, then leave.

FIRST VIEWPORT: 360x460 at 100%, anchored above the tray, 16 px padding. Header: "Kill-Optimizer" 14 semibold left; session caption right ("AI session · LM Studio"), muted. Mode selector: three-segment control, 32 px, the selected segment on the row fill with a 3x16 px clay pill under its label. Summary: "Freed 1,3 GB of memory and 0,1 GB of video memory." in the serif, locale decimal separator. List: 32 px rows, app left, state word right ("Killed" in killed red; "Frozen", "Slowed", "Kept" muted), MB subtle. Footer: hotkey caption left, the one clay button "Restore all" right.

FORM: User-pinned blend of their Claude and Fluent 2 templates; the rolled Departure Board (seed:de603945888d92b0) was overridden by the user. Signature move: a small clay ✻ glyph (generic, not Anthropic's mark) left of the summary pulses (opacity 0.4 to 1, 1.2 s) while a cull or restore runs, then rests; the new sentence fades in over 200 ms with a decelerate curve. With animations off, both are static. Kept from the roll: culled apps stay listed, rows never move between modes, red only means Killed.

FINISH: unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance

## Unresolved

- Tray icon glyph per mode: design with the build.
