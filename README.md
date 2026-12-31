<div align="center">
  <img src="resources/assets/icon.png" width="96" alt="PowerWM Icon" />
  <h1>PowerWM</h1>
  <p>A Windows-first fork of <a href="https://github.com/glzr-io/glazewm">GlazeWM</a> combining tiling management with PowerToys FancyZones-style <b>fraction zones</b>, <b>4 independent hold-and-drop layers</b>, <b>Window Homes</b>, and <b>Layout Presets</b>.</p>
</div>

![PowerWM 4 Hold-and-Drop Layers](./docs/powerwm-layers.svg)

## Why PowerWM? (vs. GlazeWM vs. PowerToys FancyZones)

| Feature | Stock GlazeWM | PowerToys FancyZones | **PowerWM** |
| :--- | :---: | :---: | :---: |
| Real tiling engine (splits, gaps, keyboard tree) | Yes | No | **Optional (Layer 0, off by default)** |
| Multiple independent hold-and-drop layers (`Alt`, `Shift`, `Ctrl`) | No | Single active layout | **Yes (4 layers per monitor)** |
| Visual drag-and-drop zone editor | No (YAML only) | Yes (pixel/relative) | **Yes (fraction-based web UI)** |
| Snap zones by exact fractions (`1/2`, `1/3`, `2/3`, `3/4`, `16:9`) | No | No | **Yes** |
| Allow overlapping zones in editor & on desktop | No | Limited | **Yes (per-monitor, per-layer)** |
| Auto-swap when dropping into an occupied zone | Tiling only | No | **Yes (scoped to same layer)** |
| Remember each window's "Home" across restarts | Window rules only | Basic app restore | **Yes (toggleable + reset UI)** |
| Named multi-monitor Layout Presets (one hotkey) | No | No | **Yes (`Ctrl + Alt + 1..3`)** |
| Stable monitor matching by hardware ID | Partial | Yes | **Yes (`device_path` / `hardware_id`)** |
| Per-monitor native Windows taskbar hiding | No | No | **Yes (auto-restores on exit)** |
| Drag-restore maximized windows with Windows Snap off | No | No | **Yes (with live layer drop)** |
| Cross-monitor DPI scaling & display profile remapping | Partial | Partial | **Yes** |

## Key Features

- **4 Independent Hold-and-Drop Layers**
  - **Layer 0 (`Default`, Blue `#8dbcff`):** **Optional and off by default.** When off (along with `initial_state: floating`), opening and dragging windows behaves like normal Windows (free-floating, no snapping) until you hold `Alt`, `Shift`, or `Ctrl`. Turn **Enable Layer 0 tiling** on in **Settings → Zones & Layers → Layer 0** (or enable custom Layer 0 zones) whenever you want tiling.
  - **Layer 1 (`Alt`, Green `#4ee0a8`):** Custom fraction zones. Pure `Alt` is reserved exclusively for Layer 1.
  - **Layer 2 (`Shift`, Yellow `#ffc864`):** Custom fraction zones (e.g. centered `16:9` overlapping two `1/2` halves — calculated against usable working area minus taskbar).
  - **Overlapping zone selection:** When zones overlap (like `16:9` centered over left/right `1/2`), PowerWM splits the overlap vertically (PowerToys-style): drag into the **top half** for the smaller zones (`1/2`) and the **bottom half** for the larger zone (`16:9`). With keyboard arrows (`Win + Modifier + Arrow`), overlapping layers **cycle deterministically by zone number** (`Right`/`Down` = next, `Left`/`Up` = previous) instead of ambiguous spatial jumps, while non-overlapping layers use normal spatial directions.
  - **Layer 3 (`Ctrl`, Purple `#be78ff`):** Custom fraction zones.
  - **Same-layer swaps:** `Auto-swap occupied zones` (`swap_occupied`) only swaps windows on the **same** layer. Uncheck it to allow free overlapping inside that layer.
  - **No batch-raising surprises:** Clicking a window only raises that window itself — it never pulls untouched sibling windows or other layers to the front.

- **FancyZones-Style Fraction Editor (`http://127.0.0.1:6124`)**
  - Open from **Tray → Settings...** — bound to fixed port **`6124`** so refreshing your tab works across restarts.
  - **True aspect-ratio monitor cards** showing each display's shape, resolution, and hardware ID.
  - **12 visual templates** (`Full`, `2/3 Columns`, `2/3 Rows`, `2/3 | 1/3`, `3/4 | 1/4`, `1 + 2 Right`, `2×2 Grid`, `Priority`, `Center 16:9`, `Overlap Stack`).
  - **Free-form fraction canvas:** Drag any zone body to move, resize from all 8 edges/corners, overlap freely, delete down to 0 zones (`×` / `Clear All`) to build from scratch, and snap cleanly to a selectable fraction grid (`1/2`, `1/3`, `1/4`, `1/6`, `1/8`, `1/12`). Hold `Shift` while dragging for freehand.

- **Window Homes & Layout Presets**
  - Automatically remembers each window's monitor (by hardware ID), workspace, layer, and exact frame in `~/.glzr/glazewm/window_homes.json` (skips minimized windows on restart).
  - Toggle **Enable Window Homes**, inspect every saved home with its layer badge and dimensions, remove individual entries, or click **Reset All Homes** in **Settings → Presets & Homes**.
  - Save your entire multi-monitor layout as a named **Preset** (`presets.json`) and recall it anytime with `Ctrl + Alt + 1..3`.

- **Windows-Friendly Fixes**
  - **Maximized titlebar drag-restore:** Drag a maximized window's titlebar even when Windows Snap (`WindowArrangementActive`) is disabled, and drop straight into any `Alt`/`Shift`/`Ctrl` layer or `Ctrl + Shift` free-move.
  - **Per-monitor taskbar hiding:** Hide selected taskbars and reclaim full screen height; always restored cleanly on exit.
  - **Display profile preservation:** Switching primary monitor or changing resolutions translates/scales floating and snapped windows relative to their physical monitor instead of scattering them.
  - **Smart focus restore:** Closing a fullscreen overlay (e.g. a video viewer) returns focus to the same process instead of hopping to an unrelated borderless fullscreen game.
  - **DPI-aware cross-monitor moves:** Triggers GlazeWM's double `SetWindowPos` fix when jumping between different DPI scales (e.g. `200%` ↔ `125%`).

## Controls & Default Hotkeys

| Action | Binding |
| :--- | :--- |
| Snap into Layer 1 / 2 / 3 while dragging | Hold **`Alt`** / **`Shift`** / **`Ctrl`** + Drop |
| Move inside Layer 0 (tiling, wraps monitors) | **`Win + Arrow`** |
| Move inside Layer 1 / 2 / 3 | **`Win + Alt / Shift / Ctrl + Arrow`** |
| Recall Layout Preset 1 / 2 / 3 | **`Ctrl + Alt + 1 / 2 / 3`** |
| Toggle floating (free move) | **`Alt + Shift + T`** |
| Restore original spawn size (centered floating) | **`Ctrl + Shift + Space`** |
| Maximize / Fullscreen | **`Alt + Shift + F`** |
| Minimize / Close | **`Alt + Shift + M`** / **`Alt + Shift + Q`** |
| Pause / Reload config / Exit | **`Alt + Shift + P`** / **`R`** / **`E`** |
| Free-move without snapping | Hold **`Ctrl + Shift`** + Drag |

> All `general.layers`, `layer0_tiling_enabled`, `hidden_taskbar_monitors`, and `window_homes_enabled` settings are stored in `~/.glzr/glazewm/config.yaml`.

## Building from Source (Windows)

```powershell
# Requires Rust nightly matching rust-toolchain.toml
cargo build --release -p wm -p wm-watcher

# Output binaries:
#   target\release\powerwm.exe
#   target\release\powerwm-watcher.exe
```

Run `target\release\powerwm.exe start` to launch, then right-click the tray icon → **Settings...** (or open `http://127.0.0.1:6124`).

> **Note:** Unsigned window managers with global mouse/keyboard hooks can occasionally trigger Windows Defender false positives. If quarantined, restore `target\release\powerwm.exe` in Windows Security → Protection history.

## Credits & License

PowerWM is forked from [glzr-io/glazewm](https://github.com/glzr-io/glazewm) and licensed under **GPL-3.0** (see [LICENSE.md](LICENSE.md)).

---

Built with AI assistance (Antigravity / Gemini).
