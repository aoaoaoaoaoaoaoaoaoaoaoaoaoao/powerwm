use wm_common::{
  FloatingStateConfig, LayerBandPreset, LayerBandsConfig, LayerZoneRect,
  MonitorSelector, WindowState,
};
use wm_platform::{Point, Rect};

use crate::{
  commands::{
    container::{flatten_split_container, move_container_within_tree},
    window::update_window_state,
  },
  models::{Monitor, WindowContainer},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Which drag layer is active:
/// - `Default` = Layer 0 (no modifier; only uses custom zones if explicitly enabled)
/// - `Alt` = Layer 1
/// - `Shift` = Layer 2
/// - `Ctrl` = Layer 3
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DragLayer {
  Default,
  Alt,
  Shift,
  Ctrl,
}

/// Snapshot of the currently held modifier keys for exact combo matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModifierState {
  pub alt: bool,
  pub shift: bool,
  pub ctrl: bool,
}

impl ModifierState {
  #[must_use]
  pub fn current() -> Self {
    Self {
      alt: wm_platform::is_alt_down(),
      shift: wm_platform::is_shift_down(),
      ctrl: wm_platform::is_ctrl_down(),
    }
  }

  #[must_use]
  pub fn parse(spec: &str) -> Option<Self> {
    let s = spec.trim().to_ascii_lowercase();
    if s.is_empty() || s == "none" || s == "default" {
      return Some(Self {
        alt: false,
        shift: false,
        ctrl: false,
      });
    }
    let mut st = Self {
      alt: false,
      shift: false,
      ctrl: false,
    };
    for part in s.split('+') {
      match part.trim() {
        "alt" => st.alt = true,
        "shift" => st.shift = true,
        "ctrl" | "control" => st.ctrl = true,
        _ => return None,
      }
    }
    Some(st)
  }

  #[must_use]
  pub fn is_free_move(self) -> bool {
    self.ctrl && self.shift && !self.alt
  }
}

/// Returns `true` when both `Ctrl` and `Shift` are held during a drag to
/// bypass all layers, zones, and tiling and drop the window free-floating.
#[must_use]
pub fn is_free_move_active() -> bool {
  ModifierState::current().is_free_move()
}

/// Returns the `(snap_rect, preview_rgb, target_monitor, layer_id, swap_occupied)`
/// matching the currently held modifier keys on the monitor under `cursor_pos`.
#[must_use]
pub fn resolve_active_layer_target(
  cursor_pos: &Point,
  state: &WmState,
  config: &UserConfig,
) -> Option<(Rect, (u8, u8, u8), Monitor, u8, bool)> {
  let held = ModifierState::current();
  resolve_layer_target_for_modifiers(held, cursor_pos, state, config)
}

fn resolve_layer_target_for_modifiers(
  held: ModifierState,
  cursor_pos: &Point,
  state: &WmState,
  config: &UserConfig,
) -> Option<(Rect, (u8, u8, u8), Monitor, u8, bool)> {
  let monitors = state.monitors();
  let (mon_idx, monitor) = monitors
    .iter()
    .enumerate()
    .find(|(_, m)| m.native_properties().bounds.contains_point(cursor_pos))?;

  let props = monitor.native_properties();
  let mon_cfg = config
    .value
    .general
    .layers
    .iter()
    .find(|entry| monitor_matches_props(&entry.monitor, mon_idx, &props))?;

  let (bounds, inner_gap) = monitor_zone_bounds(monitor, config);

  // 1. Check user-added extra_layers first so custom combos (including
  //    explicit `ctrl+shift` if desired) take priority.
  for (i, extra) in mon_cfg.extra_layers.iter().enumerate() {
    if !extra.enabled || extra.zones.is_empty() {
      continue;
    }
    let Some(req) = ModifierState::parse(&extra.modifier) else {
      continue;
    };
    if req == held {
      let rect =
        resolve_custom_zone_rect(&extra.zones, cursor_pos, &bounds, inner_gap)?;
      let layer_id = 10u8.saturating_add(i as u8);
      return Some((
        rect,
        parse_hex_rgb(&extra.color),
        monitor.clone(),
        layer_id,
        extra.swap_occupied,
      ));
    }
  }

  // Reserve `Ctrl + Shift` for free-move unless bound to an extra layer above.
  if held.is_free_move() {
    return None;
  }

  // 2. Check built-in layer slots respecting `removed` and custom `modifier`.
  let slots: [(u8, &str, &LayerBandsConfig); 4] = [
    (1, "alt", &mon_cfg.alt),
    (2, "shift", &mon_cfg.shift),
    (3, "ctrl", &mon_cfg.ctrl),
    (0, "none", &mon_cfg.default),
  ];

  for (id, default_mod, band_cfg) in slots {
    if band_cfg.removed || !band_cfg.enabled {
      continue;
    }
    let mod_spec = band_cfg.modifier.as_deref().unwrap_or(default_mod);
    let Some(req) = ModifierState::parse(mod_spec) else {
      continue;
    };
    if req != held {
      continue;
    }
    let rgb = parse_hex_rgb(&band_cfg.color);
    if !band_cfg.zones.is_empty() {
      let rect = resolve_custom_zone_rect(
        &band_cfg.zones,
        cursor_pos,
        &bounds,
        inner_gap,
      )?;
      return Some((rect, rgb, monitor.clone(), id, band_cfg.swap_occupied));
    }
    let h = bounds.height().max(3);
    let rel_y = (cursor_pos.y - bounds.top).clamp(0, h - 1);
    if let Some(preset) = pick_band_preset(band_cfg, rel_y, h) {
      let rect = resolve_preset_rect(preset, cursor_pos.x, &bounds, inner_gap);
      return Some((rect, rgb, monitor.clone(), id, band_cfg.swap_occupied));
    }
  }

  None
}

impl DragLayer {
  /// Numeric ID for per-layer Z-order isolation (`0`=default, `1`=Alt,
  /// `2`=Shift, `3`=Ctrl).
  #[must_use]
  pub fn id(self) -> u8 {
    match self {
      Self::Default => 0,
      Self::Alt => 1,
      Self::Shift => 2,
      Self::Ctrl => 3,
    }
  }

  /// Returns the currently held modifier layer, if any.
  /// Priority: Shift (Layer 2) -> Ctrl (Layer 3) -> Alt (Layer 1).
  #[must_use]
  pub fn active() -> Option<Self> {
    if is_free_move_active() {
      None
    } else if wm_platform::is_shift_down() {
      Some(Self::Shift)
    } else if wm_platform::is_ctrl_down() {
      Some(Self::Ctrl)
    } else if wm_platform::is_alt_down() {
      Some(Self::Alt)
    } else {
      None
    }
  }
}

/// Computes the outer-gapped working bounds and inner gap (physical pixels)
/// for a monitor.
#[must_use]
pub fn monitor_zone_bounds(
  monitor: &Monitor,
  config: &UserConfig,
) -> (Rect, i32) {
  let props = monitor.native_properties();
  let scale = if config.value.gaps.scale_with_dpi {
    props.scale_factor
  } else {
    1.0
  };
  let work = &props.working_area;
  let outer = &config.value.gaps.outer_gap;
  let top = outer.top.to_px(work.height(), Some(scale));
  let right = outer.right.to_px(work.width(), Some(scale));
  let bottom = outer.bottom.to_px(work.height(), Some(scale));
  let left = outer.left.to_px(work.width(), Some(scale));
  let inner = config
    .value
    .gaps
    .inner_gap
    .to_px(work.width(), Some(scale))
    .max(0);
  let bounds = Rect::from_ltrb(
    work.left + left,
    work.top + top,
    (work.right - right).max(work.left + left + 1),
    (work.bottom - bottom).max(work.top + top + 1),
  );
  (bounds, inner)
}

/// Matches a `MonitorSelector` against a monitor's stable hardware/device
/// identifiers first (`device_path`, `hardware_id`), with fallback to the
/// Windows adapter name (`DISPLAY1`, etc.) and 1-based position index.
#[must_use]
pub fn monitor_matches_props(
  selector: &MonitorSelector,
  mon_idx_0: usize,
  props: &crate::models::NativeMonitorProperties,
) -> bool {
  let device_name = props.device_name.as_str();
  let short = device_name.strip_prefix(r"\\.\").unwrap_or(device_name);
  match selector {
    MonitorSelector::Index(i) => *i == mon_idx_0 + 1,
    MonitorSelector::Name(name) => {
      #[cfg(target_os = "windows")]
      {
        if props
          .device_path
          .as_deref()
          .is_some_and(|dp| name.eq_ignore_ascii_case(dp))
        {
          return true;
        }
        if props
          .hardware_id
          .as_deref()
          .is_some_and(|hw| name.eq_ignore_ascii_case(hw))
        {
          return true;
        }
      }
      name.eq_ignore_ascii_case(device_name) || name.eq_ignore_ascii_case(short)
    }
  }
}

/// Parses a `#RRGGBB` hex string into `(r, g, b)`.
#[must_use]
pub fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
  let s = hex.strip_prefix('#').unwrap_or(hex);
  if s.len() >= 6 {
    if let (Ok(r), Ok(g), Ok(b)) = (
      u8::from_str_radix(&s[0..2], 16),
      u8::from_str_radix(&s[2..4], 16),
      u8::from_str_radix(&s[4..6], 16),
    ) {
      return (r, g, b);
    }
  }
  (141, 188, 255)
}

/// Returns the `(snap_rect, preview_rgb, target_monitor)` for the currently
/// held modifier layer and cursor position.
#[must_use]
pub fn resolve_layer_target(
  layer: DragLayer,
  cursor_pos: &Point,
  state: &WmState,
  config: &UserConfig,
) -> Option<(Rect, (u8, u8, u8), Monitor)> {
  let monitors = state.monitors();
  let (mon_idx, monitor) = monitors
    .iter()
    .enumerate()
    .find(|(_, m)| m.native_properties().bounds.contains_point(cursor_pos))?;

  let props = monitor.native_properties();
  let mon_cfg = config
    .value
    .general
    .layers
    .iter()
    .find(|entry| monitor_matches_props(&entry.monitor, mon_idx, &props))?;

  let band_cfg: &LayerBandsConfig = match layer {
    DragLayer::Default => &mon_cfg.default,
    DragLayer::Alt => &mon_cfg.alt,
    DragLayer::Shift => &mon_cfg.shift,
    DragLayer::Ctrl => &mon_cfg.ctrl,
  };

  if !band_cfg.enabled {
    return None;
  }

  let (bounds, inner_gap) = monitor_zone_bounds(monitor, config);
  let rgb = parse_hex_rgb(&band_cfg.color);

  // If custom cut zones are defined, resolve directly against them (supports
  // vertical stacking, grids, arbitrary dragged ratios, etc.).
  if !band_cfg.zones.is_empty() {
    let rect =
      resolve_custom_zone_rect(&band_cfg.zones, cursor_pos, &bounds, inner_gap)?;
    return Some((rect, rgb, monitor.clone()));
  }

  let h = bounds.height().max(3);
  let rel_y = (cursor_pos.y - bounds.top).clamp(0, h - 1);

  // Legacy band mode fallback (top 36%, middle 28%, bottom 36%).
  let preset = pick_band_preset(band_cfg, rel_y, h)?;
  let rect = resolve_preset_rect(preset, cursor_pos.x, &bounds, inner_gap);

  Some((rect, rgb, monitor.clone()))
}

/// Resolves the hovered (or nearest) custom normalized zone to physical pixels,
/// applying half of `inner_gap` on every interior edge so adjacent zones share
/// a crisp GlazeWM gap without overlapping.
#[must_use]
fn resolve_custom_zone_rect(
  zones: &[LayerZoneRect],
  cursor_pos: &Point,
  bounds: &Rect,
  inner_gap: i32,
) -> Option<Rect> {
  let total_w = bounds.width().max(1) as f32;
  let total_h = bounds.height().max(1) as f32;
  let nx = ((cursor_pos.x - bounds.left) as f32 / total_w).clamp(0.0, 1.0);
  let ny = ((cursor_pos.y - bounds.top) as f32 / total_h).clamp(0.0, 1.0);

  let valid = zones
    .iter()
    .filter(|z| z.w > 0.001 && z.h > 0.001);

  // Collect all zones containing the cursor. When multiple zones overlap,
  // partition the overlap vertically so every zone is reachable (PowerToys-style):
  // top bands pick smaller zones (e.g. left/right halves) and bottom bands pick
  // larger zones (e.g. centered 16:9 spanning across them).
  let mut hits: Vec<&LayerZoneRect> = valid
    .clone()
    .filter(|z| nx >= z.x && nx <= z.x + z.w && ny >= z.y && ny <= z.y + z.h)
    .collect();

  let containing = if hits.len() == 1 {
    Some(hits[0])
  } else if hits.len() > 1 {
    hits.sort_by(|a, b| {
      (a.w * a.h)
        .partial_cmp(&(b.w * b.h))
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
        .then_with(|| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal))
    });
    let overlap_y0 = hits.iter().map(|z| z.y).fold(f32::NEG_INFINITY, f32::max);
    let overlap_y1 = hits
      .iter()
      .map(|z| z.y + z.h)
      .fold(f32::INFINITY, f32::min);
    let span = (overlap_y1 - overlap_y0).max(0.001);
    let rel_y = ((ny - overlap_y0) / span).clamp(0.0, 0.9999);
    let idx = (rel_y * hits.len() as f32).floor() as usize;
    Some(hits[idx.min(hits.len() - 1)])
  } else {
    None
  };

  // Fallback to the nearest zone when hovering inside a gap.
  let chosen = containing.or_else(|| {
    valid.min_by(|a, b| {
      let da = {
        let cx = nx.clamp(a.x, a.x + a.w);
        let cy = ny.clamp(a.y, a.y + a.h);
        (nx - cx) * (nx - cx) + (ny - cy) * (ny - cy)
      };
      let db = {
        let cx = nx.clamp(b.x, b.x + b.w);
        let cy = ny.clamp(b.y, b.y + b.h);
        (nx - cx) * (nx - cx) + (ny - cy) * (ny - cy)
      };
      da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
    })
  })?;

  let x0 = chosen.x.clamp(0.0, 1.0);
  let y0 = chosen.y.clamp(0.0, 1.0);
  let x1 = (chosen.x + chosen.w).clamp(x0, 1.0);
  let y1 = (chosen.y + chosen.h).clamp(y0, 1.0);

  let half_gap_l = if x0 > 0.001 { inner_gap / 2 } else { 0 };
  let half_gap_t = if y0 > 0.001 { inner_gap / 2 } else { 0 };
  let half_gap_r = if x1 < 0.999 {
    inner_gap - inner_gap / 2
  } else {
    0
  };
  let half_gap_b = if y1 < 0.999 {
    inner_gap - inner_gap / 2
  } else {
    0
  };

  let left = bounds.left + (x0 * total_w).round() as i32 + half_gap_l;
  let top = bounds.top + (y0 * total_h).round() as i32 + half_gap_t;
  let right = bounds.left + (x1 * total_w).round() as i32 - half_gap_r;
  let bottom = bounds.top + (y1 * total_h).round() as i32 - half_gap_b;

  Some(Rect::from_ltrb(
    left,
    top,
    right.max(left + 1),
    bottom.max(top + 1),
  ))
}

/// Converts a single normalized `LayerZoneRect` into physical pixels inside
/// `bounds`, insetting interior edges by half of `inner_gap`.
#[must_use]
fn zone_to_px_rect(z: &LayerZoneRect, bounds: &Rect, inner_gap: i32) -> Rect {
  let total_w = bounds.width().max(1) as f32;
  let total_h = bounds.height().max(1) as f32;
  let x0 = z.x.clamp(0.0, 1.0);
  let y0 = z.y.clamp(0.0, 1.0);
  let x1 = (z.x + z.w).clamp(x0, 1.0);
  let y1 = (z.y + z.h).clamp(y0, 1.0);

  let half_gap_l = if x0 > 0.001 { inner_gap / 2 } else { 0 };
  let half_gap_t = if y0 > 0.001 { inner_gap / 2 } else { 0 };
  let half_gap_r = if x1 < 0.999 {
    inner_gap - inner_gap / 2
  } else {
    0
  };
  let half_gap_b = if y1 < 0.999 {
    inner_gap - inner_gap / 2
  } else {
    0
  };

  let left = bounds.left + (x0 * total_w).round() as i32 + half_gap_l;
  let top = bounds.top + (y0 * total_h).round() as i32 + half_gap_t;
  let right = bounds.left + (x1 * total_w).round() as i32 - half_gap_r;
  let bottom = bounds.top + (y1 * total_h).round() as i32 - half_gap_b;

  Rect::from_ltrb(left, top, right.max(left + 1), bottom.max(top + 1))
}

/// Enumerates all zone rects belonging to a legacy `LayerBandPreset` inside
/// a vertical band `(y0..y0+h)` of `bounds`.
#[must_use]
fn legacy_preset_rects(
  preset: LayerBandPreset,
  y0: f32,
  h: f32,
  bounds: &Rect,
  inner_gap: i32,
) -> Vec<Rect> {
  let mk = |x: f32, w: f32| {
    zone_to_px_rect(&LayerZoneRect { x, y: y0, w, h }, bounds, inner_gap)
  };
  match preset {
    LayerBandPreset::Off => vec![],
    LayerBandPreset::Full => vec![mk(0.0, 1.0)],
    LayerBandPreset::Halves => vec![mk(0.0, 0.5), mk(0.5, 0.5)],
    LayerBandPreset::Thirds => {
      vec![mk(0.0, 1.0 / 3.0), mk(1.0 / 3.0, 1.0 / 3.0), mk(2.0 / 3.0, 1.0 / 3.0)]
    }
    LayerBandPreset::TwoThirdsOneThird => {
      vec![mk(0.0, 2.0 / 3.0), mk(2.0 / 3.0, 1.0 / 3.0)]
    }
    LayerBandPreset::OneThirdTwoThirds => {
      vec![mk(0.0, 1.0 / 3.0), mk(1.0 / 3.0, 2.0 / 3.0)]
    }
    LayerBandPreset::Quarters => {
      vec![mk(0.0, 0.25), mk(0.25, 0.25), mk(0.5, 0.25), mk(0.75, 0.25)]
    }
    LayerBandPreset::ThreeQuartersOneQuarter => vec![mk(0.0, 0.75), mk(0.75, 0.25)],
    LayerBandPreset::OneQuarterThreeQuarters => vec![mk(0.0, 0.25), mk(0.25, 0.75)],
    LayerBandPreset::Center169 => {
      let total_w = bounds.width().max(1) as f32;
      let total_h = bounds.height().max(1) as f32;
      let target_w = ((total_h * h) * 16.0) / 9.0;
      let w = (target_w / total_w).clamp(0.05, 1.0);
      vec![mk((1.0 - w) * 0.5, w)]
    }
  }
}

/// Returns all physical-pixel zone rects for `layer` on `monitor`, or `None`
/// if that layer is disabled or has no zones on `monitor`.
#[must_use]
pub fn monitor_layer_zones(
  monitor: &Monitor,
  mon_idx: usize,
  layer: DragLayer,
  config: &UserConfig,
) -> Option<Vec<Rect>> {
  let props = monitor.native_properties();
  let mon_cfg = config
    .value
    .general
    .layers
    .iter()
    .find(|entry| monitor_matches_props(&entry.monitor, mon_idx, &props))?;

  let band_cfg = match layer {
    DragLayer::Default => &mon_cfg.default,
    DragLayer::Alt => &mon_cfg.alt,
    DragLayer::Shift => &mon_cfg.shift,
    DragLayer::Ctrl => &mon_cfg.ctrl,
  };
  if !band_cfg.enabled {
    return None;
  }

  let (bounds, inner_gap) = monitor_zone_bounds(monitor, config);
  let rects = if !band_cfg.zones.is_empty() {
    band_cfg
      .zones
      .iter()
      .filter(|z| z.w > 0.001 && z.h > 0.001)
      .map(|z| zone_to_px_rect(z, &bounds, inner_gap))
      .collect::<Vec<_>>()
  } else {
    let active: Vec<LayerBandPreset> = [band_cfg.top, band_cfg.middle, band_cfg.bottom]
      .into_iter()
      .filter(|p| *p != LayerBandPreset::Off)
      .collect();
    if active.is_empty() {
      return None;
    }
    let step = 1.0 / active.len() as f32;
    let mut out = Vec::new();
    for (i, preset) in active.into_iter().enumerate() {
      out.extend(legacy_preset_rects(preset, i as f32 * step, step, &bounds, inner_gap));
    }
    out
  };

  if rects.is_empty() {
    None
  } else {
    Some(rects)
  }
}

/// Checks if a tiling window has another tiling container further in
/// `direction` inside its current workspace (without flipping workspace
/// orientation).
fn has_tiling_neighbor_in_direction(
  window: &crate::models::TilingWindow,
  direction: &wm_platform::Direction,
) -> bool {
  use wm_common::TilingDirection;
  use crate::traits::TilingDirectionGetters;

  let desired_dir = TilingDirection::from_direction(direction);
  let is_prev = matches!(
    direction,
    wm_platform::Direction::Left | wm_platform::Direction::Up
  );

  // Walk upward from the window through matching-direction ancestors.
  let mut child: crate::models::Container = window.clone().into();
  let mut parent_opt = child.parent();
  while let Some(parent) = parent_opt {
    if let Ok(dir_container) = parent.as_direction_container() {
      if dir_container.tiling_direction() == desired_dir {
        let has_neighbor = if is_prev {
          child
            .prev_siblings()
            .any(|s| s.as_tiling_container().is_ok())
        } else {
          child
            .next_siblings()
            .any(|s| s.as_tiling_container().is_ok())
        };
        if has_neighbor {
          return true;
        }
      }
    }
    child = parent.clone();
    parent_opt = parent.parent();
  }
  false
}

/// Moves a window keyboard-style inside `layer` (`tiling`, `alt`, `shift`,
/// `ctrl`):
/// - First moves to the next slot/zone in `direction` on the current monitor.
/// - When already at the edge in `direction`, wraps to the next monitor in
///   `direction` on the same layer (filling it if empty on Layer 1).
pub fn move_window_in_layer(
  window: WindowContainer,
  layer_name: &str,
  direction: &wm_platform::Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  match layer_name.to_ascii_lowercase().as_str() {
    "tiling" | "default" | "layer0" | "0" => {
      // If Layer 0 custom zones are explicitly enabled on this monitor,
      // navigate those zones; otherwise use regular GlazeWM tiling.
      if let Some(cur_mon) = window.monitor() {
        let monitors = state.monitors();
        if let Some(idx) = monitors.iter().position(|m| m.id() == cur_mon.id())
        {
          if monitor_layer_zones(&cur_mon, idx, DragLayer::Default, config)
            .is_some()
          {
            return move_window_in_zone_layer(
              window,
              DragLayer::Default,
              direction,
              state,
              config,
            );
          }
        }
      }
      if !config.value.general.layer0_tiling_enabled {
        // When Layer 0 tiling is off, still let Win+Left/Right move maximized
        // or fullscreen windows cleanly across monitors (preserving state + DPI).
        if matches!(window.state(), WindowState::Fullscreen(_))
          && matches!(
            direction,
            wm_platform::Direction::Left | wm_platform::Direction::Right
          )
        {
          let Some(current_monitor) = window.monitor() else {
            return Ok(());
          };
          let monitors = state.monitors();
          let Some(target_monitor) =
            crate::custom::move_monitor::pick_monitor_in_direction(
              &current_monitor,
              direction,
              &monitors,
            )
          else {
            return Ok(());
          };
          if target_monitor.id() != current_monitor.id() {
            move_to_monitor_workspace(&window, &target_monitor, state)?;
            if current_monitor
              .has_dpi_difference(&target_monitor.clone().into())
              .unwrap_or(false)
            {
              window.set_has_pending_dpi_adjustment(true);
            }
            state.pending_sync.queue_container_to_redraw(window);
            state.pending_sync.queue_focus_change();
          }
        }
        return Ok(());
      }
      move_window_in_tiling_layer(window, direction, state, config)
    }
    "alt" | "layer1" | "1" => {
      move_window_in_zone_layer(window, DragLayer::Alt, direction, state, config)
    }
    "shift" | "layer2" | "2" => {
      move_window_in_zone_layer(window, DragLayer::Shift, direction, state, config)
    }
    "ctrl" | "layer3" | "3" => {
      move_window_in_zone_layer(window, DragLayer::Ctrl, direction, state, config)
    }
    _ => Ok(()),
  }
}

fn move_window_in_tiling_layer(
  window: WindowContainer,
  direction: &wm_platform::Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(current_monitor) = window.monitor() else {
    return Ok(());
  };

  // If the window isn't on Layer 1 yet (floating / Layer 2–4 / maximized),
  // pull it onto Layer 1 on the current monitor first.
  if !matches!(window.state(), WindowState::Tiling) {
    state.custom.snapped_windows.remove(&window.id());
    state.custom.window_layers.remove(&window.id());
    crate::custom::homes::forget_home(&window, state);
    let tiled = update_window_state(window, WindowState::Tiling, state, config)?;
    state.pending_sync.queue_container_to_redraw(tiled);
    state.pending_sync.queue_focus_change();
    return Ok(());
  }

  let WindowContainer::TilingWindow(ref tw) = window else {
    return Ok(());
  };

  // If there is another tiling slot in `direction` on this monitor, move/swap
  // into it using regular GlazeWM tiling.
  if has_tiling_neighbor_in_direction(tw, direction) {
    return crate::commands::window::move_window_in_direction(
      window, direction, state, config,
    );
  }

  // Already at the edge of this monitor — jump to the next monitor in
  // `direction` (with wrap-around) staying on Layer 1!
  let monitors = state.monitors();
  let Some(target_monitor) =
    crate::custom::move_monitor::pick_monitor_in_direction(
      &current_monitor,
      direction,
      &monitors,
    )
  else {
    return Ok(());
  };
  let Some(target_ws) = target_monitor.displayed_workspace() else {
    return Ok(());
  };

  let old_parent = window.parent();
  let old_ws = window.workspace();

  // Enter on the near edge of the destination monitor (or fill if empty).
  let insert_idx = match direction {
    wm_platform::Direction::Right | wm_platform::Direction::Down => 0,
    wm_platform::Direction::Left | wm_platform::Direction::Up => {
      target_ws.child_count()
    }
  };

  move_container_within_tree(
    &window.clone().into(),
    &target_ws.clone().into(),
    insert_idx,
    state,
  )?;

  if current_monitor
    .has_dpi_difference(&target_monitor.clone().into())
    .unwrap_or(false)
  {
    window.set_has_pending_dpi_adjustment(true);
  }

  state.pending_sync.queue_container_to_redraw(target_ws.clone());
  state.pending_sync.queue_workspace_to_reorder(target_ws);
  if let Some(old_ws) = old_ws {
    state.pending_sync.queue_container_to_redraw(old_ws);
  }
  cleanup_old_tiling_parent(&window, old_parent, state);
  state.pending_sync.queue_focus_change();

  Ok(())
}

fn pick_entry_edge_zone(
  zones: &[Rect],
  direction: &wm_platform::Direction,
) -> Option<Rect> {
  match direction {
    wm_platform::Direction::Right => {
      zones.iter().min_by_key(|r| r.center_point().x).cloned()
    }
    wm_platform::Direction::Left => {
      zones.iter().max_by_key(|r| r.center_point().x).cloned()
    }
    wm_platform::Direction::Down => {
      zones.iter().min_by_key(|r| r.center_point().y).cloned()
    }
    wm_platform::Direction::Up => {
      zones.iter().max_by_key(|r| r.center_point().y).cloned()
    }
  }
}

fn next_zone_in_direction(
  zones: &[Rect],
  current_idx: usize,
  direction: &wm_platform::Direction,
) -> Option<Rect> {
  if zones.len() <= 1 {
    return None;
  }

  let cur = zones[current_idx].center_point();
  zones
    .iter()
    .enumerate()
    .filter(|(i, _)| *i != current_idx)
    .filter(|(_, r)| {
      let c = r.center_point();
      match direction {
        wm_platform::Direction::Right => c.x > cur.x + 8,
        wm_platform::Direction::Left => c.x < cur.x - 8,
        wm_platform::Direction::Down => c.y > cur.y + 8,
        wm_platform::Direction::Up => c.y < cur.y - 8,
      }
    })
    .min_by_key(|(_, r)| {
      let c = r.center_point();
      let dx = i64::from((c.x - cur.x).abs());
      let dy = i64::from((c.y - cur.y).abs());
      match direction {
        wm_platform::Direction::Left | wm_platform::Direction::Right => {
          (dx, dy)
        }
        wm_platform::Direction::Up | wm_platform::Direction::Down => (dy, dx),
      }
    })
    .map(|(_, r)| r.clone())
}

fn move_window_in_zone_layer(
  window: WindowContainer,
  layer: DragLayer,
  direction: &wm_platform::Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(current_monitor) = window.monitor() else {
    return Ok(());
  };
  let monitors = state.monitors();
  let cur_mon_idx = monitors
    .iter()
    .position(|m| m.id() == current_monitor.id())
    .unwrap_or(0);
  let frame = window.native_properties().frame;
  let frame_center = frame.center_point();

  // Check if current monitor has this layer enabled.
  if let Some(cur_zones) =
    monitor_layer_zones(&current_monitor, cur_mon_idx, layer, config)
  {
    // Match the zone the window is currently closest to (center + size).
    let Some((best_idx, best_score)) = cur_zones
      .iter()
      .enumerate()
      .map(|(i, r)| {
        let dc = {
          let c = r.center_point();
          i64::from((c.x - frame_center.x).abs())
            + i64::from((c.y - frame_center.y).abs())
        };
        let ds = i64::from((r.width() - frame.width()).abs())
          + i64::from((r.height() - frame.height()).abs());
        (i, dc + ds / 2)
      })
      .min_by_key(|(_, s)| *s)
    else {
      return Ok(());
    };

    // Already snapped to this zone (or close to it): step to the next zone
    // strictly in `direction` on this monitor.
    if best_score < 160 && state.custom.snapped_windows.contains(&window.id()) {
      if let Some(next_rect) =
        next_zone_in_direction(&cur_zones, best_idx, direction)
      {
        return snap_window_to_rect(
          &window,
          layer,
          &next_rect,
          &current_monitor,
          state,
          config,
        );
      }
    } else {
      // Not yet snapped to this layer: snap into the nearest zone on this
      // monitor in `direction` (or the closest zone overall).
      let target_rect = cur_zones
        .iter()
        .filter(|r| {
          let c = r.center_point();
          match direction {
            wm_platform::Direction::Right => c.x > frame_center.x + 8,
            wm_platform::Direction::Left => c.x < frame_center.x - 8,
            wm_platform::Direction::Down => c.y > frame_center.y + 8,
            wm_platform::Direction::Up => c.y < frame_center.y - 8,
          }
        })
        .min_by_key(|r| {
          let c = r.center_point();
          i64::from((c.x - frame_center.x).abs())
            + i64::from((c.y - frame_center.y).abs())
        })
        .cloned()
        .unwrap_or_else(|| cur_zones[best_idx].clone());
      return snap_window_to_rect(
        &window,
        layer,
        &target_rect,
        &current_monitor,
        state,
        config,
      );
    }
  }

  // Already at the edge of the current monitor (or layer disabled here):
  // step to the next monitor in `direction` (with wrap-around) that has
  // this layer enabled.
  let mut probe = current_monitor.clone();
  for _ in 0..monitors.len() {
    let Some(next_mon) =
      crate::custom::move_monitor::pick_monitor_in_direction(
        &probe, direction, &monitors,
      )
    else {
      break;
    };
    if next_mon.id() == current_monitor.id() {
      break;
    }
    if let Some(next_idx) = monitors.iter().position(|m| m.id() == next_mon.id())
    {
      if let Some(next_zones) =
        monitor_layer_zones(&next_mon, next_idx, layer, config)
      {
        if let Some(entry_rect) = pick_entry_edge_zone(&next_zones, direction) {
          return snap_window_to_rect(
            &window,
            layer,
            &entry_rect,
            &next_mon,
            state,
            config,
          );
        }
      }
    }
    probe = next_mon;
  }

  Ok(())
}

fn snap_window_to_rect(
  window: &WindowContainer,
  layer: DragLayer,
  zone_rect: &Rect,
  target_monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let was_tiling = matches!(window.state(), WindowState::Tiling);
  let parent = window.parent();
  let drop_origin = window.native_properties().frame;

  let floated = ensure_floating(window, state, config)?;
  maybe_swap_occupant(
    &floated,
    &drop_origin,
    zone_rect,
    target_monitor,
    layer,
    state,
    config,
  );
  move_to_monitor_workspace(&floated, target_monitor, state)?;

  let frame_rect = zone_rect.apply_delta(&floated.border_delta(), None);
  floated.set_floating_placement(frame_rect.clone());
  floated.set_has_custom_floating_placement(true);
  floated.set_active_drag(None);
  state.custom.snapped_windows.insert(floated.id());
  state.custom.window_layers.insert(floated.id(), layer.id());
  state.pending_sync.queue_container_to_redraw(floated.clone());
  state.pending_sync.queue_focus_change();
  crate::custom::homes::remember_home(&floated, &frame_rect, true, state);

  if was_tiling {
    cleanup_old_tiling_parent(&floated, parent, state);
  }

  Ok(())
}

fn pick_band_preset(
  cfg: &LayerBandsConfig,
  rel_y: i32,
  total_h: i32,
) -> Option<LayerBandPreset> {
  let has_top = cfg.top != LayerBandPreset::Off;
  let has_mid = cfg.middle != LayerBandPreset::Off;
  let has_bot = cfg.bottom != LayerBandPreset::Off;

  match (has_top, has_mid, has_bot) {
    (false, false, false) => None,
    (true, false, false) => Some(cfg.top),
    (false, true, false) => Some(cfg.middle),
    (false, false, true) => Some(cfg.bottom),
    (true, false, true) => {
      if rel_y < total_h / 2 {
        Some(cfg.top)
      } else {
        Some(cfg.bottom)
      }
    }
    (true, true, false) => {
      if rel_y < total_h / 2 {
        Some(cfg.top)
      } else {
        Some(cfg.middle)
      }
    }
    (false, true, true) => {
      if rel_y < total_h / 2 {
        Some(cfg.middle)
      } else {
        Some(cfg.bottom)
      }
    }
    (true, true, true) => {
      let top_end = (total_h * 36) / 100;
      let mid_end = (total_h * 64) / 100;
      if rel_y < top_end {
        Some(cfg.top)
      } else if rel_y < mid_end {
        Some(cfg.middle)
      } else {
        Some(cfg.bottom)
      }
    }
  }
}

/// Computes the exact full-height zone rect inside `bounds` for a preset.
#[must_use]
fn resolve_preset_rect(
  preset: LayerBandPreset,
  cursor_x: i32,
  bounds: &Rect,
  inner_gap: i32,
) -> Rect {
  let total_w = bounds.width().max(4);
  let rel_x = (cursor_x - bounds.left).clamp(0, total_w - 1);
  let span = |cols: i32, start_col: i32, end_col: i32| -> Rect {
    let total_gaps = inner_gap * (cols - 1);
    let col_w = ((total_w - total_gaps) / cols).max(1);
    let left = bounds.left + start_col * (col_w + inner_gap);
    let right = if end_col >= cols {
      bounds.right
    } else {
      (bounds.left + end_col * col_w + (end_col - 1) * inner_gap)
        .min(bounds.right)
    };
    Rect::from_ltrb(left, bounds.top, right.max(left + 1), bounds.bottom)
  };

  match preset {
    LayerBandPreset::Off | LayerBandPreset::Full => bounds.clone(),
    LayerBandPreset::Halves => {
      let idx = ((rel_x * 2) / total_w).clamp(0, 1);
      span(2, idx, idx + 1)
    }
    LayerBandPreset::Thirds => {
      let idx = ((rel_x * 3) / total_w).clamp(0, 2);
      span(3, idx, idx + 1)
    }
    LayerBandPreset::TwoThirdsOneThird => {
      if rel_x * 3 < total_w * 2 {
        span(3, 0, 2)
      } else {
        span(3, 2, 3)
      }
    }
    LayerBandPreset::OneThirdTwoThirds => {
      if rel_x * 3 < total_w {
        span(3, 0, 1)
      } else {
        span(3, 1, 3)
      }
    }
    LayerBandPreset::Quarters => {
      let idx = ((rel_x * 4) / total_w).clamp(0, 3);
      span(4, idx, idx + 1)
    }
    LayerBandPreset::ThreeQuartersOneQuarter => {
      if rel_x * 4 < total_w * 3 {
        span(4, 0, 3)
      } else {
        span(4, 3, 4)
      }
    }
    LayerBandPreset::OneQuarterThreeQuarters => {
      if rel_x * 4 < total_w {
        span(4, 0, 1)
      } else {
        span(4, 1, 4)
      }
    }
    LayerBandPreset::Center169 => {
      // Exact 16:9 centered inside the monitor bounds (no side wings).
      let target_w = ((bounds.height() as f32 * 16.0) / 9.0).round() as i32;
      if target_w >= total_w {
        return bounds.clone();
      }
      let margin = (total_w - target_w) / 2;
      Rect::from_ltrb(
        bounds.left + margin,
        bounds.top,
        bounds.left + margin + target_w,
        bounds.bottom,
      )
    }
  }
}

/// Updates the translucent rounded preview overlay during an active move drag:
/// - `Ctrl`+`Shift` held -> hide preview (free move, no snap)
/// - `Alt`/`Shift`/`Ctrl` held + enabled layer on cursor monitor -> layer zone preview
/// - No modifier (plain drag) -> regular GlazeWM tiling drop preview
pub fn update_preview(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) {
  #[cfg(target_os = "windows")]
  {
    if let Ok(cursor_pos) = state.dispatcher.cursor_position() {
      if let Some((rect, rgb, _, _, _)) =
        resolve_active_layer_target(&cursor_pos, state, config)
      {
        let style = wm_platform::DropPreviewStyle {
          rgb,
          fill_alpha: 68,
          border_alpha: 232,
          border_px: 3,
          corner_radius: 10,
        };
        state.show_drop_preview(&rect, style);
        return;
      }
    }

    if is_free_move_active() {
      state.hide_drop_preview();
      return;
    }

    // Default (Layer 0 with custom zones disabled, or no modifier held):
    // only show classic GlazeWM tiling drop preview when Layer 0 tiling is
    // enabled; otherwise plain drag behaves like normal Windows (free-move).
    if !config.value.general.layer0_tiling_enabled {
      state.hide_drop_preview();
      return;
    }

    let is_tile_like = window
      .active_drag()
      .is_some_and(|d| {
        !d.is_from_floating || state.custom.snapped_windows.contains(&window.id())
      });
    if is_tile_like {
      if let Some(rect) = compute_tiling_preview_rect(window, state) {
        let style = wm_platform::DropPreviewStyle {
          rgb: (141, 188, 255),
          fill_alpha: 54,
          border_alpha: 215,
          border_px: 3,
          corner_radius: 10,
        };
        state.show_drop_preview(&rect, style);
        return;
      }
    }

    state.hide_drop_preview();
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = (window, state, config);
  }
}

/// Drop side relative to a target tiling container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TilingDropPosition {
  Top,
  Bottom,
  Left,
  Right,
}

/// Shared Layer 1 tiling drop target used by BOTH the live blue preview
/// overlay and the actual drop handler so they are guaranteed to match 100%.
#[derive(Debug, Clone)]
pub struct TilingDropTarget {
  pub target_id: uuid::Uuid,
  pub drop_pos: TilingDropPosition,
  pub target_rect: Rect,
}

/// Computes which half of a container corresponds to `mouse_pos`.
pub fn tiling_drop_position(
  mouse_pos: &Point,
  rect: &Rect,
) -> TilingDropPosition {
  let delta_x = mouse_pos.x - rect.center_point().x;
  let delta_y = mouse_pos.y - rect.center_point().y;

  if delta_x.abs() > delta_y.abs() {
    if delta_x > 0 {
      TilingDropPosition::Right
    } else {
      TilingDropPosition::Left
    }
  } else if delta_y > 0 {
    TilingDropPosition::Bottom
  } else {
    TilingDropPosition::Top
  }
}

/// Resolves the exact tiling drop target under the cursor for a plain
/// (Layer 1) drag. Returns `None` if there are no other tiling containers
/// in the target parent (in which case dropping fills the workspace).
pub fn resolve_tiling_drop_target(
  moved_window: &WindowContainer,
  state: &WmState,
) -> Option<TilingDropTarget> {
  use crate::{
    models::{DirectionContainer, TilingContainer},
    traits::PositionGetters,
  };

  let mouse_pos = state.dispatcher.cursor_position().ok()?;
  let mouse_workspace = state
    .monitor_at_point(&mouse_pos)
    .and_then(|monitor| monitor.displayed_workspace())
    .or_else(|| moved_window.workspace())?;

  let containers_at_pos = state
    .containers_at_point(&mouse_workspace.clone().into(), &mouse_pos)
    .into_iter()
    .filter(|container| container.id() != moved_window.id());

  let target_parent: DirectionContainer = containers_at_pos
    .filter_map(|container| container.as_direction_container().ok())
    .fold(mouse_workspace.into(), |acc, container| {
      if container.ancestors().count() > acc.ancestors().count() {
        container
      } else {
        acc
      }
    });

  let (nearest, rect): (TilingContainer, Rect) = target_parent
    .children()
    .into_iter()
    .filter_map(|container| container.as_tiling_container().ok())
    .filter(|container| container.id() != moved_window.id())
    .filter_map(|container| {
      let rect = container.to_rect().ok()?;
      let dist = rect.distance_to_point(&mouse_pos);
      Some((container, rect, dist))
    })
    .min_by(|a, b| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
    .map(|(c, r, _)| (c, r))?;

  let drop_pos = tiling_drop_position(&mouse_pos, &rect);
  Some(TilingDropTarget {
    target_id: nearest.id(),
    drop_pos,
    target_rect: rect,
  })
}

/// Computes the classic GlazeWM tiling drop-preview rect under the cursor.
#[cfg(target_os = "windows")]
fn compute_tiling_preview_rect(
  moved_window: &WindowContainer,
  state: &WmState,
) -> Option<Rect> {
  use crate::traits::PositionGetters;

  let Some(target) = resolve_tiling_drop_target(moved_window, state) else {
    let mouse_pos = state.dispatcher.cursor_position().ok()?;
    let mouse_workspace = state
      .monitor_at_point(&mouse_pos)
      .and_then(|monitor| monitor.displayed_workspace())
      .or_else(|| moved_window.workspace())?;
    return mouse_workspace.to_rect().ok();
  };

  let rect = target.target_rect;
  let half_w = rect.width() / 2;
  let half_h = rect.height() / 2;

  let preview = match target.drop_pos {
    TilingDropPosition::Right => {
      Rect::from_xy(rect.x() + half_w, rect.y(), rect.width() - half_w, rect.height())
    }
    TilingDropPosition::Left => {
      Rect::from_xy(rect.x(), rect.y(), half_w, rect.height())
    }
    TilingDropPosition::Bottom => {
      Rect::from_xy(rect.x(), rect.y() + half_h, rect.width(), rect.height() - half_h)
    }
    TilingDropPosition::Top => {
      Rect::from_xy(rect.x(), rect.y(), rect.width(), half_h)
    }
  };

  Some(preview.inset(4))
}

/// Releases a dragged window into free-floating at its dropped position
/// without snapping into any layer, zone, or tiling slot.
///
/// Returns `Ok(false)` if the window is still a `TilingWindow` (i.e. moved
/// less than the 10px float threshold during drag).
pub fn handle_free_move_drop(
  window: &WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<bool> {
  let WindowContainer::NonTilingWindow(nt) = window else {
    return Ok(false);
  };

  let Some(nearest_monitor) = state.nearest_monitor(&nt.native()) else {
    return Ok(false);
  };

  // Clear zone-snap ownership first so `update_floating_window_position`
  // persists this as a free-floating placement.
  state.custom.snapped_windows.remove(&nt.id());
  state.custom.window_layers.remove(&nt.id());
  crate::events::update_floating_window_position(
    nt,
    nt.native_properties().frame,
    &nearest_monitor,
    state,
  )?;

  nt.set_active_drag(None);
  if let Some(live_container) = state.container_by_id(nt.id()) {
    if let Ok(live_window) = live_container.as_window_container() {
      live_window.set_active_drag(None);
    }
  }

  Ok(true)
}

/// Attempts to handle a move-drop into an active modifier layer (`Alt`,
/// `Shift`, or `Ctrl`). Returns `Ok(true)` if snapped into a layer zone, or
/// `Ok(false)` so the caller falls through to regular GlazeWM tiling!
pub fn try_handle_layer_drop(
  window: &WindowContainer,
  was_tiling: bool,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  let Ok(cursor_pos) = state.dispatcher.cursor_position() else {
    return Ok(false);
  };
  let Some((zone_rect, _, target_monitor, layer_id, swap_enabled)) =
    resolve_active_layer_target(&cursor_pos, state, config)
  else {
    return Ok(false);
  };

  let parent = window.parent();
  let origin_frame = window
    .active_drag()
    .map(|d| d.initial_position)
    .unwrap_or_else(|| window.native_properties().frame);
  let floated = ensure_floating(window, state, config)?;
  if swap_enabled {
    let layer_for_swap = match layer_id {
      0 => Some(DragLayer::Default),
      1 => Some(DragLayer::Alt),
      2 => Some(DragLayer::Shift),
      3 => Some(DragLayer::Ctrl),
      _ => None,
    };
    if let Some(layer) = layer_for_swap {
      maybe_swap_occupant(
        &floated,
        &origin_frame,
        &zone_rect,
        &target_monitor,
        layer,
        state,
        config,
      );
    }
  }
  move_to_monitor_workspace(&floated, &target_monitor, state)?;

  let frame_rect = zone_rect.apply_delta(&floated.border_delta(), None);
  floated.set_floating_placement(frame_rect.clone());
  floated.set_has_custom_floating_placement(true);
  floated.set_active_drag(None);
  state.custom.snapped_windows.insert(floated.id());
  state.custom.window_layers.insert(floated.id(), layer_id);
  state.pending_sync.queue_container_to_redraw(floated.clone());
  crate::custom::homes::remember_home(&floated, &frame_rect, true, state);

  if was_tiling {
    cleanup_old_tiling_parent(&floated, parent, state);
  }

  Ok(true)
}

/// Returns whether `swap_occupied` is enabled for `layer` on `monitor`.
fn is_swap_occupied_enabled(
  monitor: &Monitor,
  mon_idx: usize,
  layer: DragLayer,
  config: &UserConfig,
) -> bool {
  let props = monitor.native_properties();
  let Some(mon_cfg) = config
    .value
    .general
    .layers
    .iter()
    .find(|entry| monitor_matches_props(&entry.monitor, mon_idx, &props))
  else {
    return false;
  };
  let band_cfg = match layer {
    DragLayer::Default => &mon_cfg.default,
    DragLayer::Alt => &mon_cfg.alt,
    DragLayer::Shift => &mon_cfg.shift,
    DragLayer::Ctrl => &mon_cfg.ctrl,
  };
  band_cfg.swap_occupied
}

/// If `swap_occupied` is enabled on `target_monitor` for `layer`, finds the
/// most recently focused snapped window already sitting inside `target_zone`
/// and swaps it into the moving window's previous zone (or an empty zone on
/// `target_monitor`).
fn maybe_swap_occupant(
  moved: &WindowContainer,
  origin_frame: &Rect,
  target_zone: &Rect,
  target_monitor: &Monitor,
  layer: DragLayer,
  state: &mut WmState,
  config: &UserConfig,
) {
  let monitors = state.monitors();
  let Some(target_mon_idx) = monitors.iter().position(|m| m.id() == target_monitor.id())
  else {
    return;
  };
  if !is_swap_occupied_enabled(target_monitor, target_mon_idx, layer, config) {
    return;
  }

  // Only swap/displace when the moving window is already on the same layer.
  // Moving a window from a different layer (or unassigned/floating) into an
  // occupied zone must leave the existing occupant in place.
  if state.custom.window_layers.get(&moved.id()).copied() != Some(layer.id()) {
    return;
  }

  let Some(target_ws) = target_monitor.displayed_workspace() else {
    return;
  };

  // Find the most recently focused non-minimized window snapped on the SAME
  // layer whose frame center sits inside `target_zone`. (Never displace a
  // window parked on a different layer, e.g. Telegram on Ctrl/Layer 3 when
  // snapping Zen into Alt/Layer 1!)
  let occupant = target_ws
    .descendant_focus_order()
    .filter_map(|c| c.as_window_container().ok())
    .find(|w| {
      if w.id() == moved.id()
        || matches!(w.state(), WindowState::Minimized)
        || !state.custom.snapped_windows.contains(&w.id())
        || state.custom.window_layers.get(&w.id()).copied() != Some(layer.id())
      {
        return false;
      }
      let wf = w.native_properties().frame;
      if !target_zone.contains_point(&wf.center_point()) {
        return false;
      }
      // Don't kick a smaller window out of its own zone when dropping into a
      // much larger overlapping zone (e.g. a 1x1 fullscreen zone covering a
      // 1/4 or 3/4 side zone). Let the larger zone simply cover it in place.
      let tw = target_zone.width().max(1);
      let th = target_zone.height().max(1);
      let w_ratio = wf.width() as f32 / tw as f32;
      let h_ratio = wf.height() as f32 / th as f32;
      (0.75..=1.25).contains(&w_ratio) && (0.75..=1.25).contains(&h_ratio)
    });

  let Some(occupant) = occupant else {
    return;
  };

  // Pick destination for the displaced occupant:
  // 1. The zone on the origin monitor matching `origin_frame` (excluding `target_zone`).
  // 2. Otherwise the first empty zone on `target_monitor`.
  // 3. Otherwise `origin_frame` directly.
  let origin_center = origin_frame.center_point();
  let origin_monitor = state
    .monitor_at_point(&origin_center)
    .unwrap_or_else(|| target_monitor.clone());
  let origin_mon_idx = monitors
    .iter()
    .position(|m| m.id() == origin_monitor.id())
    .unwrap_or(target_mon_idx);

  let mut dest: Option<(Rect, Monitor)> = None;
  if let Some(origin_zones) =
    monitor_layer_zones(&origin_monitor, origin_mon_idx, layer, config)
  {
    dest = origin_zones
      .iter()
      .filter(|r| {
        !(origin_monitor.id() == target_monitor.id()
          && (r.center_point().x - target_zone.center_point().x).abs() < 8
          && (r.center_point().y - target_zone.center_point().y).abs() < 8)
      })
      .find(|r| r.contains_point(&origin_center))
      .cloned()
      .map(|r| (r, origin_monitor.clone()));
  }

  if dest.is_none() {
    if let Some(target_zones) =
      monitor_layer_zones(target_monitor, target_mon_idx, layer, config)
    {
      let other_centers: Vec<Point> = target_ws
        .descendants()
        .filter_map(|c| c.as_window_container().ok())
        .filter(|w| {
          w.id() != moved.id()
            && w.id() != occupant.id()
            && !matches!(w.state(), WindowState::Minimized)
            && state.custom.snapped_windows.contains(&w.id())
            && state.custom.window_layers.get(&w.id()).copied() == Some(layer.id())
        })
        .map(|w| w.native_properties().frame.center_point())
        .collect();

      dest = target_zones
        .into_iter()
        .find(|r| {
          !(r.center_point().x == target_zone.center_point().x
            && r.center_point().y == target_zone.center_point().y)
            && !other_centers.iter().any(|p| r.contains_point(p))
        })
        .map(|r| (r, target_monitor.clone()));
    }
  }

  let (dest_rect, dest_monitor) =
    dest.unwrap_or_else(|| (origin_frame.clone(), origin_monitor));

  let Ok(occ_floated) = ensure_floating(&occupant, state, config) else {
    return;
  };
  let _ = move_to_monitor_workspace(&occ_floated, &dest_monitor, state);
  let occ_frame = dest_rect.apply_delta(&occ_floated.border_delta(), None);
  occ_floated.set_floating_placement(occ_frame.clone());
  occ_floated.set_has_custom_floating_placement(true);
  state.custom.snapped_windows.insert(occ_floated.id());
  state.custom.window_layers.insert(occ_floated.id(), layer.id());
  state
    .pending_sync
    .queue_container_to_redraw(occ_floated.clone());
  crate::custom::homes::remember_home(&occ_floated, &occ_frame, true, state);
}

fn ensure_floating(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  if matches!(window.state(), WindowState::Floating(_)) {
    return Ok(window.clone());
  }
  update_window_state(
    window.clone(),
    WindowState::Floating(FloatingStateConfig {
      centered: false,
      ..config.value.window_behavior.state_defaults.floating.clone()
    }),
    state,
    config,
  )
}

fn move_to_monitor_workspace(
  floated: &WindowContainer,
  target_monitor: &Monitor,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let Some(target_ws) = target_monitor.displayed_workspace() else {
    return Ok(());
  };
  if floated.workspace().is_some_and(|ws| ws.id() == target_ws.id()) {
    return Ok(());
  }
  let has_dpi_diff = floated
    .monitor()
    .and_then(|cur| cur.has_dpi_difference(&target_monitor.clone().into()).ok())
    .unwrap_or(false);
  if let WindowContainer::NonTilingWindow(ref nt) = floated {
    nt.set_insertion_target(None);
  }
  move_container_within_tree(
    &floated.clone().into(),
    &target_ws.clone().into(),
    target_ws.child_count(),
    state,
  )?;
  if has_dpi_diff {
    floated.set_has_pending_dpi_adjustment(true);
  }
  Ok(())
}

fn cleanup_old_tiling_parent(
  floated: &WindowContainer,
  parent: Option<crate::models::Container>,
  state: &mut WmState,
) {
  if let Some(parent) = parent {
    if let Some(split_parent) = parent.as_split() {
      if split_parent.child_count() == 1 {
        let _ = flatten_split_container(split_parent.clone());
      }
    }
    state
      .pending_sync
      .queue_containers_to_redraw(floated.tiling_siblings());
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn zone(x: f32, y: f32, w: f32, h: f32) -> LayerZoneRect {
    LayerZoneRect { x, y, w, h }
  }

  #[test]
  fn single_zone_resolves_to_working_area() {
    let bounds = Rect::from_ltrb(0, 0, 1000, 500);
    let zones = [zone(0.0, 0.0, 0.5, 1.0), zone(0.5, 0.0, 0.5, 1.0)];
    let left = resolve_custom_zone_rect(&zones, &Point { x: 100, y: 250 }, &bounds, 0).unwrap();
    let right = resolve_custom_zone_rect(&zones, &Point { x: 900, y: 250 }, &bounds, 0).unwrap();
    assert_eq!(left, Rect::from_ltrb(0, 0, 500, 500));
    assert_eq!(right, Rect::from_ltrb(500, 0, 1000, 500));
  }

  #[test]
  fn overlapping_zones_split_vertically_top_smaller_bottom_larger() {
    let bounds = Rect::from_ltrb(0, 0, 1000, 1000);
    // Centered 16:9-like zone (area 0.70) overlapping left/right 1/2 (area 0.50).
    let zones = [
      zone(0.15, 0.0, 0.70, 1.0),
      zone(0.0, 0.0, 0.50, 1.0),
      zone(0.50, 0.0, 0.50, 1.0),
    ];

    // Top-left overlap -> left 1/2
    let tl = resolve_custom_zone_rect(&zones, &Point { x: 300, y: 200 }, &bounds, 0).unwrap();
    assert_eq!(tl, Rect::from_ltrb(0, 0, 500, 1000));

    // Top-right overlap -> right 1/2
    let tr = resolve_custom_zone_rect(&zones, &Point { x: 700, y: 200 }, &bounds, 0).unwrap();
    assert_eq!(tr, Rect::from_ltrb(500, 0, 1000, 1000));

    // Bottom overlap (left or right of center) -> centered 16:9
    let bl = resolve_custom_zone_rect(&zones, &Point { x: 300, y: 800 }, &bounds, 0).unwrap();
    let br = resolve_custom_zone_rect(&zones, &Point { x: 700, y: 800 }, &bounds, 0).unwrap();
    assert_eq!(bl, Rect::from_ltrb(150, 0, 850, 1000));
    assert_eq!(br, Rect::from_ltrb(150, 0, 850, 1000));

    // Far bottom-left outside 16:9 -> left 1/2
    let far = resolve_custom_zone_rect(&zones, &Point { x: 50, y: 800 }, &bounds, 0).unwrap();
    assert_eq!(far, Rect::from_ltrb(0, 0, 500, 1000));
  }

  #[test]
  fn inner_gap_splits_shared_edge_between_adjacent_zones() {
    let bounds = Rect::from_ltrb(0, 0, 1000, 500);
    let zones = [zone(0.0, 0.0, 0.5, 1.0), zone(0.5, 0.0, 0.5, 1.0)];
    let left = resolve_custom_zone_rect(&zones, &Point { x: 100, y: 250 }, &bounds, 10).unwrap();
    let right = resolve_custom_zone_rect(&zones, &Point { x: 900, y: 250 }, &bounds, 10).unwrap();
    assert_eq!(left, Rect::from_ltrb(0, 0, 495, 500));
    assert_eq!(right, Rect::from_ltrb(505, 0, 1000, 500));
  }

  #[test]
  fn nested_two_zones_pick_smaller_on_top_and_larger_on_bottom() {
    let bounds = Rect::from_ltrb(0, 0, 1000, 1000);
    let zones = [zone(0.0, 0.0, 1.0, 1.0), zone(0.2, 0.2, 0.6, 0.6)];
    let top = resolve_custom_zone_rect(&zones, &Point { x: 500, y: 300 }, &bounds, 0).unwrap();
    let bottom = resolve_custom_zone_rect(&zones, &Point { x: 500, y: 700 }, &bounds, 0).unwrap();
    assert_eq!(top, Rect::from_ltrb(200, 200, 800, 800));
    assert_eq!(bottom, Rect::from_ltrb(0, 0, 1000, 1000));
  }

  #[test]
  fn gap_cursor_falls_back_to_nearest_zone() {
    let bounds = Rect::from_ltrb(0, 0, 1000, 500);
    let zones = [zone(0.0, 0.0, 0.4, 1.0), zone(0.6, 0.0, 0.4, 1.0)];
    let near_left = resolve_custom_zone_rect(&zones, &Point { x: 420, y: 250 }, &bounds, 0).unwrap();
    let near_right = resolve_custom_zone_rect(&zones, &Point { x: 580, y: 250 }, &bounds, 0).unwrap();
    assert_eq!(near_left, Rect::from_ltrb(0, 0, 400, 500));
    assert_eq!(near_right, Rect::from_ltrb(600, 0, 1000, 500));
  }

  #[test]
  fn empty_zone_list_returns_none() {
    let bounds = Rect::from_ltrb(0, 0, 1000, 500);
    assert!(resolve_custom_zone_rect(&[], &Point { x: 100, y: 100 }, &bounds, 0).is_none());
  }

  #[test]
  fn next_zone_in_direction_moves_spatially() {
    let zones = [
      Rect::from_ltrb(0, 0, 750, 1000),    // left 3/4
      Rect::from_ltrb(750, 0, 1000, 1000), // right 1/4
    ];

    assert_eq!(
      next_zone_in_direction(&zones, 0, &wm_platform::Direction::Right),
      Some(zones[1].clone())
    );
    assert_eq!(
      next_zone_in_direction(&zones, 1, &wm_platform::Direction::Left),
      Some(zones[0].clone())
    );
    assert_eq!(
      next_zone_in_direction(&zones, 0, &wm_platform::Direction::Left),
      None
    );
  }

  #[test]
  fn modifier_state_parses_single_and_combo_hotkeys() {
    assert_eq!(
      ModifierState::parse("alt"),
      Some(ModifierState { alt: true, shift: false, ctrl: false })
    );
    assert_eq!(
      ModifierState::parse("ctrl+alt"),
      Some(ModifierState { alt: true, shift: false, ctrl: true })
    );
    assert_eq!(
      ModifierState::parse("Shift + Control"),
      Some(ModifierState { alt: false, shift: true, ctrl: true })
    );
    assert_eq!(
      ModifierState::parse("none"),
      Some(ModifierState { alt: false, shift: false, ctrl: false })
    );
    assert!(ModifierState::parse("ctrl+shift").unwrap().is_free_move());
    assert!(!ModifierState::parse("ctrl+alt").unwrap().is_free_move());
    assert_eq!(ModifierState::parse("bogus"), None);
  }
}
