use crate::{
  custom::layers::monitor_matches_props, user_config::UserConfig,
  wm_state::WmState,
};

/// Hides or shows each monitor's native Windows taskbar according to
/// `general.hidden_taskbar_monitors` and updates `working_area` so snapped
/// windows reclaim the full screen height cleanly.
#[cfg(target_os = "windows")]
pub fn sync_monitor_taskbars(state: &mut WmState, config: &UserConfig) {
  let selectors = &config.value.general.hidden_taskbar_monitors;
  let taskbars = wm_platform::all_taskbars();
  let mut newly_hidden = Vec::new();

  for (idx, monitor) in state.monitors().into_iter().enumerate() {
    let mut props = monitor.native_properties();
    let should_hide = selectors
      .iter()
      .any(|sel| monitor_matches_props(sel, idx, &props));

    for &(tb_hwnd, tb_monitor) in &taskbars {
      if tb_monitor == props.handle {
        wm_platform::set_taskbar_visible(tb_hwnd, !should_hide);
        if should_hide {
          newly_hidden.push(tb_hwnd);
        }
      }
    }

    let desired_working_area = if should_hide {
      props.bounds.clone()
    } else {
      monitor
        .native()
        .working_area()
        .unwrap_or_else(|_| props.working_area.clone())
    };

    if props.working_area != desired_working_area {
      props.working_area = desired_working_area;
      monitor.set_native_properties(props);
      if let Some(ws) = monitor.displayed_workspace() {
        state.pending_sync.queue_container_to_redraw(ws);
      }
    }
  }

  for old_hwnd in &state.custom.hidden_taskbar_hwnds {
    if !newly_hidden.contains(old_hwnd) {
      wm_platform::set_taskbar_visible(*old_hwnd, true);
    }
  }
  state.custom.hidden_taskbar_hwnds = newly_hidden;
}

#[cfg(not(target_os = "windows"))]
pub fn sync_monitor_taskbars(_state: &mut WmState, _config: &UserConfig) {}

/// Re-hides any configured taskbar that Windows Explorer re-showed (e.g. after
/// wake, display reconnect, or Start menu interaction). Only issues `ShowWindow`
/// when a taskbar actually became visible again.
#[cfg(target_os = "windows")]
pub fn enforce_hidden_taskbars(state: &mut WmState, config: &UserConfig) {
  if config.value.general.hidden_taskbar_monitors.is_empty() {
    return;
  }
  let any_visible = state
    .custom
    .hidden_taskbar_hwnds
    .iter()
    .any(|&hwnd| wm_platform::is_taskbar_visible(hwnd));
  if any_visible || state.custom.hidden_taskbar_hwnds.is_empty() {
    sync_monitor_taskbars(state, config);
  }
}

#[cfg(not(target_os = "windows"))]
pub fn enforce_hidden_taskbars(_state: &mut WmState, _config: &UserConfig) {}

/// Always restores any native Windows taskbars hidden by config on exit.
#[cfg(target_os = "windows")]
pub fn restore_all_taskbars(state: &mut WmState) {
  for hwnd in state.custom.hidden_taskbar_hwnds.drain(..) {
    wm_platform::set_taskbar_visible(hwnd, true);
  }
}

#[cfg(not(target_os = "windows"))]
pub fn restore_all_taskbars(_state: &mut WmState) {}
