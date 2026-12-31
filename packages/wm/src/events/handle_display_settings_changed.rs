use wm_common::try_warn;
use wm_platform::Rect;

use crate::{
  commands::monitor::{
    add_monitor, move_bounded_workspaces_to_new_monitor, remove_monitor,
    sort_monitors, update_monitor,
  },
  models::{Monitor, NativeMonitorProperties},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

struct SavedMonitorPlacement {
  monitor_id: uuid::Uuid,
  old_work: Rect,
  old_frame: Rect,
}

pub fn handle_display_settings_changed(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  tracing::info!("Display settings changed.");

  // Snapshot each floating/snapped window's position relative to its current
  // monitor BEFORE `update_monitor` overwrites monitor origins/resolutions.
  // That way switching primary display (Ultrawide <-> 4K) translates every
  // window by exact `(dx, dy)`, and changing resolution (3440x1440 <-> 16:9)
  // scales it proportionally so nothing jumps or gets pushed off-screen.
  let saved_placements: std::collections::HashMap<
    uuid::Uuid,
    SavedMonitorPlacement,
  > = state
    .windows()
    .into_iter()
    .filter(|w| w.has_custom_floating_placement())
    .filter_map(|w| {
      let mon = w.monitor()?;
      let old_frame = w.floating_placement();
      if old_frame.left < -10_000 || old_frame.top < -10_000 {
        return None;
      }
      Some((
        w.id(),
        SavedMonitorPlacement {
          monitor_id: mon.id(),
          old_work: mon.native_properties().working_area,
          old_frame,
        },
      ))
    })
    .collect();

  // Ignore the event if retrieval of the displays or their properties
  // fails (can happen transiently during sleep/wake).
  let displays = try_warn!(state
    .dispatcher
    .sorted_displays()
    .map_err(anyhow::Error::from)
    .and_then(|displays| {
      displays
        .into_iter()
        .map(|display| {
          let properties = NativeMonitorProperties::try_from(&display)?;
          Ok((display, properties))
        })
        .try_collect::<Vec<_>>()
    }));

  let mut pending_monitors = state.monitors();
  let mut unmatched_displays = Vec::new();

  // Match each display to an existing monitor and update it.
  for (display, properties) in displays {
    match find_matching_monitor(&pending_monitors, &properties) {
      Some((monitor, index)) => {
        update_monitor(monitor, &display, properties, state)?;
        pending_monitors.remove(index);
      }
      None => unmatched_displays.push((display, properties)),
    }
  }

  let mut new_monitors: Vec<Monitor> = Vec::new();

  // Pair unmatched displays with unmatched monitors, or add new ones.
  for (display, properties) in unmatched_displays {
    if pending_monitors.is_empty() {
      let monitor = add_monitor(display, properties, state)?;
      new_monitors.push(monitor);
    } else {
      let monitor = pending_monitors.remove(0);
      update_monitor(&monitor, &display, properties, state)?;
    }
  }

  // Remove monitors that no longer have a corresponding display and move
  // their workspaces to other monitors.
  //
  // Prevent removal of the last monitor (i.e. for when all monitors are
  // disconnected). This will cause the WM's monitors to temporarily
  // mismatch the OS monitor state, however, it'll be updated correctly
  // when a new monitor is connected again.
  for monitor in pending_monitors {
    if state.monitors().len() > 1 {
      if let Err(err) = remove_monitor(monitor, state, config) {
        tracing::warn!("Failed to remove disconnected monitor: {err}");
      }
    }
  }

  // Sort monitors by position.
  sort_monitors(&state.root_container)?;

  // Re-apply per-monitor taskbar hiding and reclaim working area on updated
  // monitors.
  crate::custom::taskbar::sync_monitor_taskbars(state, config);

  for new_monitor in new_monitors {
    if let Err(err) =
      move_bounded_workspaces_to_new_monitor(&new_monitor, state, config)
    {
      tracing::warn!("Failed to attach workspaces to new monitor: {err}");
    }
  }

  // Safety net: ensure no existing monitor was left without a workspace after
  // rapid sleep/wake display transitions.
  for monitor in state.monitors() {
    if monitor.child_count() == 0 {
      if let Err(err) =
        crate::commands::monitor::ensure_monitor_has_workspace(
          &monitor, state, config,
        )
      {
        tracing::warn!("Failed to ensure workspace on monitor: {err}");
      }
    }
  }

  for window in state.windows() {
    // Display setting changes can spread windows out sporadically, so mark
    // all windows as needing a DPI adjustment (just in case).
    window.set_has_pending_dpi_adjustment(true);

    let Some(workspace) = window.workspace() else {
      continue;
    };
    let Some(monitor) = window.monitor() else {
      continue;
    };

    // If this window stayed on the same physical monitor, remap its frame
    // relative to that monitor's updated `working_area`:
    // - Same size, shifted origin (e.g. primary switched Ultrawide <-> 4K):
    //   translate by exact `(dx, dy)` with zero rounding drift.
    // - Different size (e.g. Ultrawide 3440x1440 <-> 16:9):
    //   scale proportionally and keep inside the new working area.
    if let Some(saved) = saved_placements.get(&window.id()) {
      if saved.monitor_id == monitor.id() {
        let new_work = monitor.native_properties().working_area;
        if new_work == saved.old_work {
          continue;
        }
        let remapped = if new_work.width() == saved.old_work.width()
          && new_work.height() == saved.old_work.height()
        {
          let dx = new_work.left - saved.old_work.left;
          let dy = new_work.top - saved.old_work.top;
          Rect::from_xy(
            saved.old_frame.left + dx,
            saved.old_frame.top + dy,
            saved.old_frame.width(),
            saved.old_frame.height(),
          )
        } else {
          let old_w = saved.old_work.width().max(1) as f64;
          let old_h = saved.old_work.height().max(1) as f64;
          let new_w = new_work.width().max(1) as f64;
          let new_h = new_work.height().max(1) as f64;
          let rx = (saved.old_frame.left - saved.old_work.left) as f64 / old_w;
          let ry = (saved.old_frame.top - saved.old_work.top) as f64 / old_h;
          let rw = saved.old_frame.width() as f64 / old_w;
          let rh = saved.old_frame.height() as f64 / old_h;
          let left = new_work.left + (rx * new_w).round() as i32;
          let top = new_work.top + (ry * new_h).round() as i32;
          let w = ((rw * new_w).round() as i32)
            .clamp(50, new_work.width().max(50));
          let h = ((rh * new_h).round() as i32)
            .clamp(50, new_work.height().max(50));
          let max_left = (new_work.right - w).max(new_work.left);
          let max_top = (new_work.bottom - h).max(new_work.top);
          Rect::from_xy(
            left.clamp(new_work.left, max_left),
            top.clamp(new_work.top, max_top),
            w,
            h,
          )
        };
        window.set_floating_placement(remapped);
        continue;
      }
    }

    let should_recenter = if window.has_custom_floating_placement() {
      let workspace_rect = workspace.to_rect()?;

      // Keep the placement if it still intersects the workspace, since
      // `PlatformEvent::DisplaySettingsChanged` can be triggered by
      // non-monitor changes (e.g. unplugging a USB device).
      window
        .floating_placement()
        .intersection_area(&workspace_rect)
        == 0
    } else {
      true
    };

    if should_recenter {
      window.set_floating_placement(
        window
          .floating_placement()
          .translate_to_center(&workspace.to_rect()?),
      );
    }
  }

  // Redraw full container tree.
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());

  Ok(())
}

/// Finds the monitor matching the given display properties.
///
/// Returns the monitor and its index within the list of monitors.
fn find_matching_monitor<'a>(
  monitors: &'a [Monitor],
  properties: &NativeMonitorProperties,
) -> Option<(&'a Monitor, usize)> {
  monitors.iter().enumerate().find_map(|(index, monitor)| {
    let existing = monitor.native_properties();

    let is_match = {
      #[cfg(target_os = "macos")]
      {
        existing.device_uuid == properties.device_uuid
      }

      // On Windows, match the monitor by:
      // 1. Its handle
      // 2. Its device path
      // 3. Its hardware ID (if unique)
      //
      // Monitor handles and device paths are unique, but can change over
      // time. The hardware ID is not guaranteed to be unique, so we
      // match against that last.
      #[cfg(target_os = "windows")]
      {
        existing.handle == properties.handle
          || existing.device_path.as_deref().is_some_and(|device_path| {
            properties.device_path.as_deref() == Some(device_path)
          })
          || existing.hardware_id.as_deref().is_some_and(|hardware_id| {
            let is_unique = monitors
              .iter()
              .filter(|other_monitor| {
                other_monitor.native_properties().hardware_id.as_deref()
                  == Some(hardware_id)
              })
              .count()
              == 1;

            is_unique
              && properties.hardware_id.as_deref() == Some(hardware_id)
          })
      }
    };

    is_match.then_some((monitor, index))
  })
}
