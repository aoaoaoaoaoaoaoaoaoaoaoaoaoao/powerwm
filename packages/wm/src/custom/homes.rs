use std::{
  collections::{HashMap, HashSet},
  fs,
  path::PathBuf,
};

use serde::{Deserialize, Serialize};
use wm_common::{FloatingStateConfig, WindowState};
use wm_platform::Rect;

use crate::{
  commands::{
    container::move_container_within_tree, window::update_window_state,
  },
  models::{Monitor, WindowContainer},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Stable per-app key for identifying a window across restarts.
///
/// Keyed by process + window class (never dynamic window title) so browsers
/// and chat apps don't accumulate duplicate entries as tabs or chats change.
#[must_use]
pub fn window_home_key(window: &WindowContainer) -> Option<String> {
  let props = window.native_properties();
  let proc_lower = props.process_name.trim().to_ascii_lowercase();
  if proc_lower.is_empty() {
    return None;
  }
  #[cfg(target_os = "windows")]
  let class = props.class_name.trim().to_string();
  #[cfg(not(target_os = "windows"))]
  let class = String::new();

  Some(format!("{proc_lower}|{class}|*"))
}

/// Fallback wildcard key (`process|class|*`) for preset matching.
fn window_wildcard_key(window: &WindowContainer) -> Option<String> {
  let props = window.native_properties();
  let proc_lower = props.process_name.trim().to_ascii_lowercase();
  if proc_lower.is_empty() {
    return None;
  }
  #[cfg(target_os = "windows")]
  let class = props.class_name.trim().to_string();
  #[cfg(not(target_os = "windows"))]
  let class = String::new();
  Some(format!("{proc_lower}|{class}|*"))
}

/// Returns the most stable identifier for `monitor` (hardware ID preferred).
#[must_use]
pub fn monitor_stable_id(monitor: &Monitor) -> String {
  let props = monitor.native_properties();
  #[cfg(target_os = "windows")]
  if let Some(hw) = props.hardware_id.filter(|s| !s.is_empty()) {
    return hw;
  }
  props
    .device_name
    .strip_prefix(r"\\.\")
    .unwrap_or(&props.device_name)
    .to_string()
}

/// Finds a live monitor matching `monitor_id` (checks `device_path`,
/// `hardware_id`, and `DISPLAYx` name case-insensitively).
#[must_use]
fn find_monitor_by_id(state: &WmState, monitor_id: &str) -> Option<Monitor> {
  state.monitors().into_iter().find(|m| {
    let props = m.native_properties();
    #[cfg(target_os = "windows")]
    {
      if props
        .device_path
        .as_deref()
        .is_some_and(|dp| dp.eq_ignore_ascii_case(monitor_id))
      {
        return true;
      }
      if props
        .hardware_id
        .as_deref()
        .is_some_and(|hw| hw.eq_ignore_ascii_case(monitor_id))
      {
        return true;
      }
    }
    let short = props
      .device_name
      .strip_prefix(r"\\.\")
      .unwrap_or(&props.device_name);
    props.device_name.eq_ignore_ascii_case(monitor_id)
      || short.eq_ignore_ascii_case(monitor_id)
  })
}

fn is_valid_frame(frame: &Rect) -> bool {
  frame.width() > 20
    && frame.height() > 20
    && frame.left > -10_000
    && frame.top > -10_000
}

fn homes_path() -> Option<PathBuf> {
  home::home_dir().map(|h| h.join(".glzr").join("glazewm").join("window_homes.json"))
}

pub fn presets_path() -> Option<PathBuf> {
  home::home_dir().map(|h| h.join(".glzr").join("glazewm").join("presets.json"))
}

fn write_json_atomic<T: Serialize>(path: &PathBuf, value: &T) {
  if let Some(parent) = path.parent() {
    let _ = fs::create_dir_all(parent);
  }
  let Ok(json) = serde_json::to_string_pretty(value) else {
    return;
  };
  let tmp = path.with_extension("json.tmp");
  if fs::write(&tmp, json).is_ok() {
    let _ = fs::rename(&tmp, path);
  }
}

/// Saved "home" location for a single window.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WindowHome {
  pub monitor_id: String,
  pub workspace_name: Option<String>,
  pub is_zone: bool,
  #[serde(default)]
  pub layer_id: Option<u8>,
  pub x: i32,
  pub y: i32,
  pub w: i32,
  pub h: i32,
}

/// Saved entry inside a named layout preset.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PresetEntry {
  pub key: String,
  pub wildcard_key: String,
  pub process_name: String,
  pub title: String,
  pub monitor_id: String,
  pub workspace_name: Option<String>,
  /// `"zone"`, `"floating"`, or `"tiling"`.
  pub mode: String,
  #[serde(default)]
  pub layer_id: Option<u8>,
  pub x: i32,
  pub y: i32,
  pub w: i32,
  pub h: i32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PresetsFile {
  pub presets: HashMap<String, Vec<PresetEntry>>,
}

fn ensure_homes_loaded(state: &mut WmState) {
  if state.custom.homes_loaded {
    return;
  }
  state.custom.homes_loaded = true;
  if let Some(path) = homes_path() {
    if let Ok(raw) = fs::read_to_string(&path) {
      if let Ok(map) = serde_json::from_str::<HashMap<String, WindowHome>>(&raw) {
        let cleaned = normalize_homes(map);
        let changed = cleaned.len() != raw_key_count(&raw);
        state.custom.window_homes = cleaned;
        if changed {
          write_json_atomic(&path, &state.custom.window_homes);
        }
      }
    }
  }
}

fn raw_key_count(raw: &str) -> usize {
  serde_json::from_str::<HashMap<String, serde_json::Value>>(raw)
    .map(|m| m.len())
    .unwrap_or(0)
}

/// Drops legacy floating homes and collapses title-keyed entries
/// (`process|class|title`) into a single per-app key (`process|class|*`).
fn normalize_homes(map: HashMap<String, WindowHome>) -> HashMap<String, WindowHome> {
  let mut out: HashMap<String, WindowHome> = HashMap::new();
  for (key, home) in map {
    if !home.is_zone {
      continue;
    }
    let mut parts = key.splitn(3, '|');
    let proc_lower = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let class = parts.next().unwrap_or("").trim();
    if proc_lower.is_empty() {
      continue;
    }
    let norm_key = format!("{proc_lower}|{class}|*");
    let replace = match out.get(&norm_key) {
      None => true,
      Some(existing) => existing.layer_id.is_none() && home.layer_id.is_some(),
    };
    if replace {
      out.insert(norm_key, home);
    }
  }
  out
}

/// Saves a zone-snapped window's current monitor (hardware ID), workspace,
/// layer, and exact frame as its persistent home. Free-floating windows are
/// intentionally not remembered (and any prior home is cleared when released).
pub fn remember_home(
  window: &WindowContainer,
  frame: &Rect,
  is_zone: bool,
  state: &mut WmState,
) {
  if !is_zone {
    forget_home(window, state);
    return;
  }
  if !is_valid_frame(frame) {
    return;
  }
  let Some(key) = window_home_key(window) else {
    return;
  };
  let Some(monitor) = state
    .monitor_at_point(&frame.center_point())
    .or_else(|| window.monitor())
  else {
    return;
  };
  ensure_homes_loaded(state);

  let entry = WindowHome {
    monitor_id: monitor_stable_id(&monitor),
    workspace_name: window.workspace().map(|ws| ws.config().name),
    is_zone: true,
    layer_id: state.custom.window_layers.get(&window.id()).copied(),
    x: frame.left,
    y: frame.top,
    w: frame.width(),
    h: frame.height(),
  };

  state.custom.window_homes.insert(key, entry);
  if let Some(path) = homes_path() {
    write_json_atomic(&path, &state.custom.window_homes);
  }
}

/// Clears a window's saved home (e.g. when toggled back to tiling).
pub fn forget_home(window: &WindowContainer, state: &mut WmState) {
  let Some(key) = window_home_key(window) else {
    return;
  };
  ensure_homes_loaded(state);
  if state.custom.window_homes.remove(&key).is_some() {
    if let Some(path) = homes_path() {
      write_json_atomic(&path, &state.custom.window_homes);
    }
  }
}

/// Returns `true` if `window`'s process name is listed in
/// `general.manual_only_apps` (never auto-restored on launch, but still
/// allowed to be manually snapped into zones).
#[must_use]
pub fn is_manual_only(window: &WindowContainer, config: &UserConfig) -> bool {
  let proc_name = window.native_properties().process_name;
  let proc_clean = proc_name
    .trim()
    .strip_suffix(".exe")
    .unwrap_or(proc_name.trim());
  if proc_clean.is_empty() {
    return false;
  }
  config.value.general.manual_only_apps.iter().any(|entry| {
    let e = entry.trim().strip_suffix(".exe").unwrap_or(entry.trim());
    !e.is_empty() && e.eq_ignore_ascii_case(proc_clean)
  })
}

/// Restores a newly managed window to its saved home if one exists and its
/// monitor is currently connected.
pub fn try_restore_home(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> Option<WindowContainer> {
  if !config.value.general.window_homes_enabled {
    return None;
  }
  if is_manual_only(window, config) {
    return None;
  }
  // Never unminimize a window that is currently minimized (e.g. on WM restart).
  if matches!(window.state(), WindowState::Minimized)
    || window.native().is_minimized().unwrap_or(false)
  {
    return None;
  }
  ensure_homes_loaded(state);
  let key = window_home_key(window)?;
  let home = state.custom.window_homes.get(&key)?.clone();
  if !home.is_zone {
    return None;
  }
  let target_monitor = find_monitor_by_id(state, &home.monitor_id)?;

  let frame = Rect::from_xy(home.x, home.y, home.w, home.h);
  if !is_valid_frame(&frame) {
    return None;
  }

  let floated = place_window_on_monitor(
    window,
    &target_monitor,
    home.workspace_name.as_deref(),
    &frame,
    home.is_zone,
    home.layer_id,
    state,
    config,
  )
  .ok()?;

  Some(floated)
}

fn place_window_on_monitor(
  window: &WindowContainer,
  target_monitor: &Monitor,
  workspace_name: Option<&str>,
  frame: &Rect,
  is_zone: bool,
  layer_id: Option<u8>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let floated = if matches!(window.state(), WindowState::Floating(_)) {
    window.clone()
  } else {
    update_window_state(
      window.clone(),
      WindowState::Floating(FloatingStateConfig {
        centered: false,
        ..config.value.window_behavior.state_defaults.floating.clone()
      }),
      state,
      config,
    )?
  };

  let target_ws = workspace_name
    .and_then(|name| {
      target_monitor
        .workspaces()
        .into_iter()
        .find(|ws| ws.config().name == name)
    })
    .or_else(|| target_monitor.displayed_workspace());

  if let Some(ws) = target_ws {
    if floated.workspace().is_none_or(|cur| cur.id() != ws.id()) {
      let has_dpi_diff = floated
        .monitor()
        .and_then(|cur| cur.has_dpi_difference(&target_monitor.clone().into()).ok())
        .unwrap_or(false);
      if let WindowContainer::NonTilingWindow(ref nt) = floated {
        nt.set_insertion_target(None);
      }
      move_container_within_tree(
        &floated.clone().into(),
        &ws.clone().into(),
        ws.child_count(),
        state,
      )?;
      if has_dpi_diff {
        floated.set_has_pending_dpi_adjustment(true);
      }
    }
  }

  floated.set_floating_placement(frame.clone());
  floated.set_has_custom_floating_placement(true);
  if is_zone {
    state.custom.snapped_windows.insert(floated.id());
    if let Some(lid) = layer_id {
      state.custom.window_layers.insert(floated.id(), lid);
    }
  } else {
    state.custom.snapped_windows.remove(&floated.id());
    state.custom.window_layers.remove(&floated.id());
  }
  state.pending_sync.queue_container_to_redraw(floated.clone());

  Ok(floated)
}

/// Loads `presets.json` from disk (returns empty map if missing).
#[must_use]
pub fn load_presets_file() -> PresetsFile {
  let Some(path) = presets_path() else {
    return PresetsFile::default();
  };
  let Ok(raw) = fs::read_to_string(path) else {
    return PresetsFile::default();
  };
  serde_json::from_str(&raw).unwrap_or_default()
}

/// Snapshots all open non-minimized windows into a named preset.
pub fn save_preset(name: &str, state: &WmState) -> anyhow::Result<usize> {
  let preset_name = name.trim();
  if preset_name.is_empty() {
    anyhow::bail!("Preset name cannot be empty.");
  }

  let mut entries = Vec::new();
  for window in state.windows() {
    if matches!(window.state(), WindowState::Minimized) {
      continue;
    }
    let frame = window.native_properties().frame;
    if !is_valid_frame(&frame) {
      continue;
    }
    let Some(key) = window_home_key(&window) else {
      continue;
    };
    let Some(wildcard_key) = window_wildcard_key(&window) else {
      continue;
    };
    let Some(monitor) = window
      .monitor()
      .or_else(|| state.monitor_at_point(&frame.center_point()))
    else {
      continue;
    };
    let mode = if state.custom.snapped_windows.contains(&window.id()) {
      "zone"
    } else if matches!(window.state(), WindowState::Floating(_)) {
      "floating"
    } else {
      "tiling"
    };
    let props = window.native_properties();
    entries.push(PresetEntry {
      key,
      wildcard_key,
      process_name: props.process_name,
      title: props.title,
      monitor_id: monitor_stable_id(&monitor),
      workspace_name: window.workspace().map(|ws| ws.config().name),
      mode: mode.to_string(),
      layer_id: if mode == "zone" {
        state.custom.window_layers.get(&window.id()).copied()
      } else {
        None
      },
      x: frame.left,
      y: frame.top,
      w: frame.width(),
      h: frame.height(),
    });
  }

  let count = entries.len();
  let mut file = load_presets_file();
  file.presets.insert(preset_name.to_string(), entries);
  if let Some(path) = presets_path() {
    write_json_atomic(&path, &file);
  }
  tracing::info!("Saved layout preset '{preset_name}' ({count} windows).");
  Ok(count)
}

/// Applies a named layout preset to all matching currently open windows.
pub fn apply_preset(
  name: &str,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<usize> {
  let preset_name = name.trim();
  let file = load_presets_file();
  let Some(entries) = file.presets.get(preset_name) else {
    anyhow::bail!("Preset '{preset_name}' not found.");
  };

  let mut used_ids: HashSet<uuid::Uuid> = HashSet::new();
  let mut applied = 0usize;

  for entry in entries {
    let Some(target_monitor) = find_monitor_by_id(state, &entry.monitor_id) else {
      continue;
    };

    // Prefer exact key match first, then wildcard `process|class|*`.
    let candidate = state
      .windows()
      .into_iter()
      .filter(|w| !used_ids.contains(&w.id()))
      .find(|w| window_home_key(w).as_deref() == Some(entry.key.as_str()))
      .or_else(|| {
        state
          .windows()
          .into_iter()
          .filter(|w| !used_ids.contains(&w.id()))
          .find(|w| {
            window_wildcard_key(w).as_deref()
              == Some(entry.wildcard_key.as_str())
          })
      });

    let Some(win) = candidate else {
      continue;
    };
    used_ids.insert(win.id());

    if entry.mode == "tiling" {
      state.custom.snapped_windows.remove(&win.id());
      state.custom.window_layers.remove(&win.id());
      let tiled = if matches!(win.state(), WindowState::Tiling) {
        win
      } else {
        update_window_state(win, WindowState::Tiling, state, config)?
      };
      let target_ws = entry
        .workspace_name
        .as_deref()
        .and_then(|n| {
          target_monitor
            .workspaces()
            .into_iter()
            .find(|ws| ws.config().name == n)
        })
        .or_else(|| target_monitor.displayed_workspace());
      if let Some(ws) = target_ws {
        if tiled.workspace().is_none_or(|cur| cur.id() != ws.id()) {
          let has_dpi_diff = tiled
            .monitor()
            .and_then(|cur| cur.has_dpi_difference(&target_monitor.clone().into()).ok())
            .unwrap_or(false);
          move_container_within_tree(
            &tiled.clone().into(),
            &ws.clone().into(),
            ws.child_count(),
            state,
          )?;
          if has_dpi_diff {
            tiled.set_has_pending_dpi_adjustment(true);
          }
        }
        state.pending_sync.queue_container_to_redraw(ws);
      }
      applied += 1;
    } else {
      let frame = Rect::from_xy(entry.x, entry.y, entry.w, entry.h);
      if !is_valid_frame(&frame) {
        continue;
      }
      let is_zone = entry.mode == "zone";
      let placed = place_window_on_monitor(
        &win,
        &target_monitor,
        entry.workspace_name.as_deref(),
        &frame,
        is_zone,
        entry.layer_id,
        state,
        config,
      )?;
      remember_home(&placed, &frame, is_zone, state);
      applied += 1;
    }
  }

  tracing::info!("Applied layout preset '{preset_name}' ({applied} windows).");
  Ok(applied)
}

/// Deletes a named layout preset from `presets.json`.
pub fn delete_preset(name: &str) {
  let mut file = load_presets_file();
  if file.presets.remove(name.trim()).is_some() {
    if let Some(path) = presets_path() {
      write_json_atomic(&path, &file);
    }
  }
}

/// Loads all saved window homes from `window_homes.json` for display in the
/// Settings UI.
#[must_use]
pub fn load_homes_file() -> HashMap<String, WindowHome> {
  let Some(path) = homes_path() else {
    return HashMap::new();
  };
  let Ok(raw) = fs::read_to_string(path) else {
    return HashMap::new();
  };
  let Ok(map) = serde_json::from_str::<HashMap<String, WindowHome>>(&raw) else {
    return HashMap::new();
  };
  normalize_homes(map)
}

/// Removes a single saved window home by key from both memory and disk.
pub fn delete_home_by_key(key: &str, state: &mut WmState) {
  ensure_homes_loaded(state);
  state.custom.window_homes.remove(key);
  if let Some(path) = homes_path() {
    write_json_atomic(&path, &state.custom.window_homes);
  }
}

/// Clears all saved window homes from both memory and disk.
pub fn clear_all_homes(state: &mut WmState) {
  state.custom.homes_loaded = true;
  state.custom.window_homes.clear();
  if let Some(path) = homes_path() {
    write_json_atomic(&path, &state.custom.window_homes);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample_home(is_zone: bool, layer_id: Option<u8>) -> WindowHome {
    WindowHome {
      monitor_id: "MON1".to_string(),
      workspace_name: Some("1".to_string()),
      is_zone,
      layer_id,
      x: 0,
      y: 0,
      w: 1200,
      h: 900,
    }
  }

  #[test]
  fn normalize_homes_drops_floating_and_deduplicates_titles() {
    let mut raw = HashMap::new();
    raw.insert("clips|PopupClass|*".to_string(), sample_home(false, None));
    raw.insert(
      "zen|MozillaWindowClass|Tab One".to_string(),
      sample_home(true, None),
    );
    raw.insert(
      "zen|MozillaWindowClass|Tab Two".to_string(),
      sample_home(true, Some(1)),
    );

    let cleaned = normalize_homes(raw);
    assert_eq!(cleaned.len(), 1);
    let zen = cleaned.get("zen|MozillaWindowClass|*").unwrap();
    assert!(zen.is_zone);
    assert_eq!(zen.layer_id, Some(1));
  }

  #[test]
  fn normalize_homes_lowercases_process_and_ignores_empty_process() {
    let mut raw = HashMap::new();
    raw.insert("Telegram|QtClass|*".to_string(), sample_home(true, Some(3)));
    raw.insert("|OrphanClass|*".to_string(), sample_home(true, Some(1)));

    let cleaned = normalize_homes(raw);
    assert_eq!(cleaned.len(), 1);
    assert!(cleaned.contains_key("telegram|QtClass|*"));
  }

  #[test]
  fn normalize_homes_preserves_layer_id_over_none_regardless_of_order() {
    let mut raw = HashMap::new();
    raw.insert(
      "code|Chrome_WidgetWin_1|file_a.rs".to_string(),
      sample_home(true, Some(2)),
    );
    raw.insert(
      "code|Chrome_WidgetWin_1|file_b.rs".to_string(),
      sample_home(true, None),
    );

    let cleaned = normalize_homes(raw);
    assert_eq!(cleaned.len(), 1);
    assert_eq!(
      cleaned.get("code|Chrome_WidgetWin_1|*").unwrap().layer_id,
      Some(2)
    );
  }
}
