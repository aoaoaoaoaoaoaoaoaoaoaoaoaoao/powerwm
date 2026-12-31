use tracing::info;
use wm_common::{try_warn, WindowState};
use wm_platform::NativeWindow;

use crate::{
  commands::window::update_window_state,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_minimize_ended(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  // Update the window's state to not be minimized.
  if let Some(window) = found_window {
    let is_minimized = try_warn!(window.native().is_minimized());

    window.update_native_properties(|properties| {
      properties.is_minimized = is_minimized;
    });

    if !is_minimized && window.state() == WindowState::Minimized {
      info!("Window minimize ended: {window}");

      let target_state = window
        .prev_state()
        .unwrap_or(WindowState::default_from_config(&config.value));

      let restored =
        update_window_state(window.clone(), target_state, state, config)?;

      // If this window was minimized when PowerWM started, record its real
      // size now and restore any saved zone home.
      if !state.custom.original_sizes.contains_key(&restored.id()) {
        if let Ok(frame) = restored.native().frame() {
          if frame.width() > 120
            && frame.height() > 100
            && frame.left > -10_000
            && frame.top > -10_000
          {
            state
              .custom
              .original_sizes
              .insert(restored.id(), (frame.width(), frame.height()));
          }
        }
      }

      if !state.custom.snapped_windows.contains(&restored.id()) {
        let _ =
          crate::custom::homes::try_restore_home(&restored, state, config);
      }
    }
  }

  Ok(())
}
