use anyhow::Context;
use tracing::info;
use wm_common::WmEvent;
use wm_platform::Display;

use crate::{
  commands::{
    container::{attach_container, move_container_within_tree},
    workspace::{activate_workspace, sort_workspaces},
  },
  models::{Monitor, NativeMonitorProperties, Workspace},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn add_monitor(
  native_display: Display,
  native_properties: NativeMonitorProperties,
  state: &mut WmState,
) -> anyhow::Result<Monitor> {
  // Create `Monitor` instance. This uses the working area of the monitor
  // instead of the bounds of the display. The working area excludes
  // taskbars and other reserved display space.
  let monitor = Monitor::new(native_display, native_properties);

  attach_container(
    &monitor.clone().into(),
    &state.root_container.clone().into(),
    None,
  )?;

  info!("Monitor added: {monitor}");

  state.emit_event(WmEvent::MonitorAdded {
    added_monitor: monitor.to_dto()?,
  });

  Ok(monitor)
}

pub fn move_bounded_workspaces_to_new_monitor(
  monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let bound_workspace_configs = config
    .value
    .workspaces
    .iter()
    .filter(|config| {
      config.bind_to_monitor.is_some_and(|monitor_index| {
        monitor.index() == monitor_index as usize
      })
    })
    .collect::<Vec<_>>();

  for workspace_config in bound_workspace_configs {
    let existing_workspace =
      state.workspace_by_name(&workspace_config.name);

    if let Some(existing_workspace) = existing_workspace {
      // Move workspaces that should be bound to the newly added monitor.
      move_workspace_to_monitor(
        &existing_workspace,
        monitor,
        state,
        config,
      )?;
    } else if workspace_config.keep_alive {
      // Activate all `keep_alive` workspaces for this monitor.
      activate_workspace(
        Some(&workspace_config.name),
        Some(monitor.clone()),
        state,
        config,
      )?;
    }
  }

  // Make sure the monitor has at least one workspace (borrowing an extra or
  // synthesizing a temporary fallback if all configured ones are active).
  ensure_monitor_has_workspace(monitor, state, config)?;

  Ok(())
}

/// Guarantees that `monitor` has at least one workspace attached so sleep/wake
/// and monitor reconnects never leave a monitor empty.
pub fn ensure_monitor_has_workspace(
  monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if monitor.child_count() > 0 {
    return Ok(());
  }

  // 1. Normal path: activate a bound or unused configured workspace.
  if activate_workspace(None, Some(monitor.clone()), state, config).is_ok() {
    return Ok(());
  }

  // 2. Borrow an extra workspace from a monitor holding > 1 workspace
  //    (preferring empty, non-displayed workspaces first).
  let candidate = state
    .monitors()
    .into_iter()
    .filter(|m| m.id() != monitor.id() && m.child_count() > 1)
    .flat_map(|m| {
      let displayed_id = m.displayed_workspace().map(|ws| ws.id());
      m.workspaces().into_iter().map(move |ws| {
        let is_empty = !ws.has_children();
        let is_hidden = displayed_id != Some(ws.id());
        ((is_empty as u8) * 2 + (is_hidden as u8), ws)
      })
    })
    .max_by_key(|(score, _)| *score)
    .map(|(_, ws)| ws);

  if let Some(ws) = candidate {
    tracing::warn!(
      "No inactive workspace config left for monitor {monitor}; borrowing workspace '{}'.",
      ws.config().name
    );
    move_workspace_to_monitor(&ws, monitor, state, config)?;
    return Ok(());
  }

  // 3. Last resort: synthesize a temporary fallback workspace.
  let active_names: std::collections::HashSet<String> = state
    .workspaces()
    .into_iter()
    .map(|ws| ws.config().name)
    .collect();
  let mut next_num = config.value.workspaces.len() + 1;
  let fallback_name = loop {
    let candidate = next_num.to_string();
    if !active_names.contains(&candidate) {
      break candidate;
    }
    next_num += 1;
  };

  tracing::warn!(
    "No workspace config available for monitor {monitor}; creating temporary workspace '{fallback_name}'."
  );

  let monitor_rect = monitor.to_rect()?;
  let tiling_direction = if monitor_rect.height() > monitor_rect.width() {
    wm_common::TilingDirection::Vertical
  } else {
    wm_common::TilingDirection::Horizontal
  };
  let fallback_ws = Workspace::new(
    wm_common::WorkspaceConfig {
      name: fallback_name,
      display_name: None,
      bind_to_monitor: None,
      keep_alive: false,
    },
    config.value.gaps.clone(),
    tiling_direction,
  );
  attach_container(
    &fallback_ws.clone().into(),
    &monitor.clone().into(),
    None,
  )?;
  state.emit_event(WmEvent::WorkspaceActivated {
    activated_workspace: fallback_ws.to_dto()?,
  });

  Ok(())
}

// TODO: Move to its own file once `swap-workspace` PR is merged.
// Ref: https://github.com/glzr-io/glazewm/pull/980.
pub fn move_workspace_to_monitor(
  workspace: &Workspace,
  target_monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let origin_monitor = workspace.monitor().context("No monitor.")?;

  move_container_within_tree(
    &workspace.clone().into(),
    &target_monitor.clone().into(),
    target_monitor.child_count(),
    state,
  )?;

  let windows = workspace
    .descendants()
    .filter_map(|descendant| descendant.as_window_container().ok());

  for window in windows {
    window.set_has_pending_dpi_adjustment(true);

    window.set_floating_placement(
      window
        .floating_placement()
        .translate_to_center(&workspace.to_rect()?),
    );
  }

  // Get currently displayed workspace on the target monitor.
  let displayed_workspace = target_monitor
    .displayed_workspace()
    .context("No displayed workspace.")?;

  state
    .pending_sync
    .queue_container_to_redraw(workspace.clone())
    .queue_container_to_redraw(displayed_workspace);

  match origin_monitor.child_count() {
    0 => {
      // Prevent origin monitor from having no workspaces.
      activate_workspace(None, Some(origin_monitor), state, config)?;
    }
    _ => {
      // Redraw the workspace on the origin monitor.
      state.pending_sync.queue_container_to_redraw(
        origin_monitor
          .displayed_workspace()
          .context("No displayed workspace.")?,
      );
    }
  }

  sort_workspaces(target_monitor, config)?;

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: workspace.to_dto()?,
  });

  Ok(())
}
