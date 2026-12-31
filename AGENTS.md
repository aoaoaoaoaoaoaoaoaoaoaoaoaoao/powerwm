# AGENTS.md — PowerWM Agent Guide

Guide for AI coding assistants working on **PowerWM**, a Windows-first fork of [glzr-io/glazewm](https://github.com/glzr-io/glazewm) combining optional tiling with PowerToys FancyZones-style fraction zones, 4 independent hold-and-drop layers, Window Homes, and Layout Presets.

## Crate Structure

- **`packages/wm`** (`powerwm.exe`): Core window manager, custom layers/zones, homes, presets, taskbar sync, and embedded web Settings UI (`http://127.0.0.1:6124`).
  - `src/custom/layers.rs`: Hold-and-drop layer preview, zone snapping, and same-layer `swap_occupied`.
  - `src/custom/homes.rs`: Window Homes persistence (`~/.glzr/glazewm/window_homes.json`).
  - `src/custom/taskbar.rs`: Per-monitor native taskbar hide/restore sync.
  - `src/custom/settings_ui.rs`: Local HTTP server + single-file HTML/CSS/JS fraction zone editor.
- **`packages/wm-watcher`** (`powerwm-watcher.exe`): Watchdog ensuring cleanup (e.g. taskbar restore) if `powerwm.exe` exits unexpectedly.
- **`packages/wm-common`**: Shared config schema (`parsed_config.rs`), commands (`app_command.rs`), and types.
- **`packages/wm-platform`**: OS wrappers (`native_drop_preview.rs`, `native_taskbar.rs`, `maximized_drag_hook.rs`). Keep Win32 API calls here.
- **`packages/wm-cli`** & **`packages/wm-ipc-client`**: CLI and WebSocket IPC client.

## Key Invariants (Do Not Break)

1. **Pure `Alt` is reserved for Layer 1 zones.** Do not bind bare `Alt` drag to gap-divider resizing or other global gestures.
2. **Layer 0 tiling is optional and off by default** (`general.layer0_tiling_enabled: false`). Plain dragging releases zone-snapped windows to free-floating unless Layer 0 tiling or custom Layer 0 zones are enabled.
3. **Same-layer scoping:** `swap_occupied` (`maybe_swap_occupant`) only swaps windows belonging to the same layer.
4. **No batch Z-order raising:** Raising a window in `platform_sync.rs` must only raise that single window, never pull untouched sibling windows or other layers to the front.
5. **Focus restore:** `focus_target_after_removal()` in `wm_state.rs` prefers a non-minimized window from the same process and avoids hopping fullscreen → fullscreen across unrelated apps.
6. **Stable monitor identity:** Match monitors by hardware ID / device path instead of transient `\\.\DISPLAYx` indices.
7. **Taskbar safety:** Any taskbar hidden by `native_taskbar.rs` must be restored on clean exit and reload.
8. **Cross-monitor DPI moves:** Keep the double-`SetWindowPos` DPI adjustment flag (`has_pending_dpi_adjustment(true)`) when moving windows between displays.
9. **Settings UI port & JS check:** Keep the embedded server bound to `127.0.0.1:6124` (with fallback to `:0`). Always syntax-check the embedded `<script>` block with `node --check` before building.
10. **Free-move & restore:** Preserve `Ctrl + Shift` drag free-move and `Ctrl + Shift + Space` (`restore-original-size`).

## Build & Run (Windows / PowerShell)

```powershell
# Build release binaries
cargo build --release -p wm -p wm-watcher

# Outputs:
#   target\release\powerwm.exe
#   target\release\powerwm-watcher.exe

# Graceful stop / config reload via IPC
.\target\release\powerwm.exe command wm-exit
.\target\release\powerwm.exe command wm-reload-config

# Force stop if unresponsive (do not use Stop-Process on shell processes)
taskkill /F /IM powerwm.exe
taskkill /F /IM powerwm-watcher.exe
```

User config and state live in `~/.glzr/glazewm/`:
- `config.yaml` (preserve user edits; never overwrite blindly)
- `window_homes.json`
- `presets.json`
- `errors.log`

## Repository Hygiene

- Keep `LICENSE.md` (GPL-3.0) intact.
- Never commit local scratch notes (e.g. `CONTEXT.md`), personal filesystem paths, monitor hardware IDs, emails, or real desktop screenshots.
- Keep commits concise and focused; verify builds before pushing.
