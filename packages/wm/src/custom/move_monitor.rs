use wm_common::{FloatingStateConfig, WindowState};
use wm_platform::{Direction, Rect};

use crate::{
  commands::{
    container::{flatten_split_container, move_container_within_tree},
    window::update_window_state,
  },
  custom::layers::monitor_zone_bounds,
  models::{Monitor, WindowContainer},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Moves **only the single focused window** to the monitor in `direction`
/// (left/right), preserving its visual aspect/size (clamped to fit) and
/// leaving every unrelated window on both monitors untouched.
pub fn move_single_window_to_monitor(
  window: WindowContainer,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(current_monitor) = window.monitor() else {
    return Ok(());
  };

  let Some(target_monitor) =
    pick_monitor_in_direction(&current_monitor, direction, &state.monitors())
  else {
    return Ok(());
  };

  let Some(target_ws) = target_monitor.displayed_workspace() else {
    return Ok(());
  };

  let parent = window.parent();
  let was_tiling = matches!(window.state(), WindowState::Tiling);
  let old_frame = window.native_properties().frame;

  // Ensure it moves as an independent floating window so it doesn't
  // force unrelated windows on the destination monitor to reshuffle.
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

  if let WindowContainer::NonTilingWindow(ref nt) = floated {
    nt.set_insertion_target(None);
  }

  move_container_within_tree(
    &floated.clone().into(),
    &target_ws.clone().into(),
    target_ws.child_count(),
    state,
  )?;

  let (target_bounds, _) = monitor_zone_bounds(&target_monitor, config);
  let new_w = old_frame.width().min(target_bounds.width()).max(320);
  let new_h = old_frame.height().min(target_bounds.height()).max(240);
  let new_x = target_bounds.left + (target_bounds.width() - new_w) / 2;
  let new_y = target_bounds.top + (target_bounds.height() - new_h) / 2;
  let target_rect = Rect::from_xy(new_x, new_y, new_w, new_h);
  let frame_rect = target_rect.apply_delta(&floated.border_delta(), None);

  floated.set_floating_placement(frame_rect);
  floated.set_has_custom_floating_placement(true);
  let _ = old_frame;
  state.pending_sync.queue_container_to_redraw(floated.clone());
  state.pending_sync.queue_focus_change();

  if was_tiling {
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

  Ok(())
}

pub fn pick_monitor_in_direction(
  current: &Monitor,
  direction: &Direction,
  monitors: &[Monitor],
) -> Option<Monitor> {
  if monitors.len() < 2 {
    return None;
  }

  let cur_center = current.native_properties().bounds.center_point();

  // First try the nearest monitor strictly in `direction`.
  let direct = monitors
    .iter()
    .filter(|m| m.id() != current.id())
    .filter(|m| {
      let c = m.native_properties().bounds.center_point();
      match direction {
        Direction::Left => c.x < cur_center.x,
        Direction::Right => c.x > cur_center.x,
        Direction::Up => c.y < cur_center.y,
        Direction::Down => c.y > cur_center.y,
      }
    })
    .min_by_key(|m| {
      let c = m.native_properties().bounds.center_point();
      let dx = i64::from(c.x - cur_center.x);
      let dy = i64::from(c.y - cur_center.y);
      dx * dx + dy * dy
    })
    .cloned();

  if direct.is_some() {
    return direct;
  }

  // Wrap around like native Windows Win+Shift+Left/Right (e.g. rightmost -> leftmost).
  match direction {
    Direction::Right => monitors
      .iter()
      .min_by_key(|m| m.native_properties().bounds.center_point().x)
      .cloned(),
    Direction::Left => monitors
      .iter()
      .max_by_key(|m| m.native_properties().bounds.center_point().x)
      .cloned(),
    Direction::Down => monitors
      .iter()
      .min_by_key(|m| m.native_properties().bounds.center_point().y)
      .cloned(),
    Direction::Up => monitors
      .iter()
      .max_by_key(|m| m.native_properties().bounds.center_point().y)
      .cloned(),
  }
}
