pub mod homes;
pub mod layers;
pub mod move_monitor;
pub mod settings_ui;
pub mod taskbar;

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

/// Consolidated runtime state for PowerWM fusion:
/// stock upstream GlazeWM + visual zone cutter + editable Alt/Shift/Ctrl
/// hold-and-drop layers + Ctrl+Shift free-move + window homes + presets.
#[derive(Default)]
pub struct CustomState {
  /// Click-through rounded overlay used for layer and tiling drop previews.
  #[cfg(target_os = "windows")]
  pub drop_preview: Option<wm_platform::NativeDropPreview>,

  /// Windows currently snapped into a layer zone.
  pub snapped_windows: HashSet<Uuid>,

  /// Tracks which modifier layer (`0`=default, `1`=Alt, `2`=Shift, `3`=Ctrl)
  /// each snapped window belongs to so clicking inside one layer only raises
  /// that layer's windows (never flashing windows from other layers).
  pub window_layers: HashMap<Uuid, u8>,

  /// Persistent map of window homes (`window_homes.json`) keyed by
  /// `process|class|title` (multi-window apps) or `process|class|*`.
  pub window_homes: HashMap<String, homes::WindowHome>,

  /// Whether `window_homes.json` has been loaded from disk yet.
  pub homes_loaded: bool,

  /// Native Windows taskbar HWNDs hidden via `general.hidden_taskbar_monitors`,
  /// always restored on exit or reload.
  #[cfg(target_os = "windows")]
  pub hidden_taskbar_hwnds: Vec<isize>,

  /// Initial `(width, height)` captured when a window is first managed so
  /// `restore-original-size` (`Ctrl + Shift + Space`) can pop it back out of
  /// tiling/zones to its spawn dimensions.
  pub original_sizes: HashMap<Uuid, (i32, i32)>,

  /// Port the local Settings UI HTTP server is listening on.
  pub settings_port: Option<u16>,
}
