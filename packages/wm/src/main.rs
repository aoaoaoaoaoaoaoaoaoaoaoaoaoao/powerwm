// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(
  all(not(debug_assertions), target_os = "windows"),
  windows_subsystem = "windows"
)]
#![warn(clippy::all, clippy::pedantic)]
#![feature(iterator_try_collect)]

#[cfg(target_os = "macos")]
use std::io::IsTerminal;
use std::{env, path::PathBuf, process, time::Duration};

use anyhow::{Context, Error};
use tokio::{process::Command, signal};
use tracing::Level;
use tracing_subscriber::{
  fmt::{self, writer::MakeWriterExt},
  layer::SubscriberExt,
};
use wm_common::{AppCommand, InvokeCommand, Verbosity, WmEvent};
#[cfg(target_os = "macos")]
use wm_platform::DispatcherExtMacOs;
use wm_platform::{
  Dispatcher, DisplayListener, EventLoop, KeybindingListener,
  MouseEventKind, MouseListener, PlatformEvent, SingleInstance,
  WindowListener,
};

use crate::{
  ipc_server::IpcServer, sys_tray::SystemTray, user_config::UserConfig,
  wm::WindowManager,
};

mod commands;
mod custom;
mod events;
mod ipc_server;
mod models;
mod pending_sync;
mod sys_tray;
mod traits;
mod user_config;
mod wm;
mod wm_state;

#[cfg(test)]
mod test_utils;

/// Main entry point for the application.
///
/// Conditionally starts the WM or runs a CLI command based on the given
/// subcommand.
fn main() -> anyhow::Result<()> {
  let args = std::env::args().collect::<Vec<_>>();
  let app_command = AppCommand::parse_with_default(&args);

  if let AppCommand::Start {
    config_path,
    verbosity,
  } = app_command
  {
    let rt = tokio::runtime::Runtime::new()?;
    let (event_loop, dispatcher) = EventLoop::new()?;

    let task_handle = std::thread::spawn(move || {
      // Install a panic hook so release GUI builds (`windows_subsystem = "windows"`)
      // always log the exact panic message, file/line, and backtrace to `errors.log`
      // instead of dying silently while leaving the Settings UI port alive.
      std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let msg = format!("PANIC: {info}\n{bt}\n");
        if let Some(path) = home::home_dir().map(|h| {
          h.join(".glzr").join("glazewm").join("errors.log")
        }) {
          use std::io::Write;
          if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
          }
          if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
          {
            let _ = f.write_all(msg.as_bytes());
          }
        }
        tracing::error!("{msg}");
      }));

      let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
          let start_res =
            start_wm(config_path, verbosity, &dispatcher).await;

          if let Err(err) = &start_res {
            tracing::error!("{:?}", err);
            dispatcher.show_error_dialog("Fatal error", &err.to_string());
          }

          start_res
        })
      }));

      if let Err(err) = dispatcher.stop_event_loop() {
        tracing::error!("Failed to stop event loop gracefully: {}", err);
        process::exit(1);
      }

      match res {
        Ok(start_res) => start_res,
        Err(_) => {
          dispatcher.show_error_dialog(
            "PowerWM panicked",
            "PowerWM hit an unexpected panic and logged the details to ~/.glzr/glazewm/errors.log.",
          );
          Err(anyhow::anyhow!("PowerWM panicked; see errors.log"))
        }
      }
    });

    // Run event loop (blocks until shutdown). This must be on the main
    // thread for macOS compatibility.
    event_loop.run()?;

    // Wait for clean exit of the WM.
    task_handle.join().unwrap()
  } else {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(wm_cli::start(args))
  }
}

#[allow(clippy::too_many_lines)]
async fn start_wm(
  config_path: Option<PathBuf>,
  verbosity: Verbosity,
  dispatcher: &Dispatcher,
) -> anyhow::Result<()> {
  setup_logging(&verbosity)?;

  // Ensure that only one instance of the WM is running.
  let _single_instance = SingleInstance::new()?;

  #[cfg(target_os = "macos")]
  {
    if !dispatcher.has_ax_permission(true) {
      anyhow::bail!(
        "Accessibility permissions are not granted. In System Preferences, \
         go to Privacy & Security > Accessibility and enable GlazeWM."
      );
    }
  }

  // Parse and validate user config.
  let mut config = UserConfig::new(config_path)?;

  // Start local Settings UI HTTP server (tray menu -> Settings...).
  let (settings_cmd_tx, mut settings_cmd_rx) =
    tokio::sync::mpsc::unbounded_channel();
  let settings_server =
    custom::settings_ui::start_server(config.path.clone(), settings_cmd_tx);
  let settings_port = settings_server.as_ref().map(|(p, _)| *p);
  let settings_live = settings_server.as_ref().map(|(_, s)| s.clone());

  // Add application icon to system tray.
  let mut tray = SystemTray::new(&config.path, dispatcher.clone(), settings_port)?;

  let mut wm = WindowManager::new(&mut config, dispatcher.clone())?;
  wm.state.custom.settings_port = settings_port;
  custom::taskbar::sync_monitor_taskbars(&mut wm.state, &config);
  if let Some(ref live) = settings_live {
    sync_settings_ui_snapshot(&wm, live);
  }

  let mut ipc_server = IpcServer::start().await?;

  // On Windows, start watcher process for restoring hidden windows on
  // crash. macOS' hidden windows are always accessible.
  #[cfg(target_os = "windows")]
  if let Err(err) = start_watcher_process() {
    tracing::warn!(
      "Failed to start watcher process: {err}{}",
      cfg!(debug_assertions)
        .then_some(".\n Run `cargo build -p wm-watcher` to build it.")
        .unwrap_or_default()
    );
  }

  // On macOS, update the current process' PATH variable so that
  // `shell-exec` can resolve programs defined in the shell's PATH. Skip if
  // running via a terminal.
  #[cfg(target_os = "macos")]
  if !std::io::stdin().is_terminal() {
    update_path_env();
  }

  // Start listening for platform events after populating initial state.
  let mut window_listener = WindowListener::new(dispatcher)?;
  #[cfg(target_os = "windows")]
  let (maximized_drag_tx, mut maximized_drag_rx) =
    tokio::sync::mpsc::unbounded_channel();
  #[cfg(target_os = "windows")]
  let maximized_drag_hook =
    wm_platform::MaximizedDragHook::new(dispatcher, maximized_drag_tx)?;
  #[cfg(target_os = "windows")]
  sync_maximized_drag_handles(&wm, &maximized_drag_hook);
  let mut display_listener = DisplayListener::new(dispatcher)?;
  let mut mouse_listener = MouseListener::new(
    if config.value.general.focus_follows_cursor {
      &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
    } else {
      &[MouseEventKind::LeftButtonUp]
    },
    dispatcher,
  )?;
  let mut keybinding_listener = KeybindingListener::new(
    &config
      .active_keybinding_configs(&[], false)
      .flat_map(|kb| kb.bindings)
      .collect::<Vec<_>>(),
    dispatcher,
  )?;

  // Run user's startup commands.
  if let Err(err) = wm.process_commands(
    &config.value.general.startup_commands.clone(),
    None,
    &mut config,
  ) {
    tracing::error!("{:?}", err);
    dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
  }

  // Create an interval for periodically cleaning up invalid windows.
  let mut cleanup_interval = tokio::time::interval(Duration::from_secs(5));
  cleanup_interval
    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

  loop {
    let res = tokio::select! {
      _ = signal::ctrl_c() => {
        tracing::info!("Received SIGINT signal.");
        break;
      },
      Some(()) = wm.exit_rx.recv() => {
        tracing::info!("Exiting through WM command.");
        break;
      },
      Some(()) = tray.exit_rx.recv() => {
        tracing::info!("Exiting through system tray.");
        break;
      },
      Some(event) = mouse_listener.next_event() => {
        tracing::debug!("Received mouse event: {:?}", event);
        wm.process_event(PlatformEvent::Mouse(event), &mut config)
      },
      Some(event) = window_listener.next_event() => {
        tracing::debug!("Received window event: {:?}", event);
        wm.process_event(PlatformEvent::Window(event), &mut config)
      },
      Some(()) = display_listener.next_event() => {
        tracing::debug!("Received display settings changed event.");
        wm.process_event(PlatformEvent::DisplaySettingsChanged, &mut config)
      },
      Some(event) = keybinding_listener.next_event() => {
        tracing::debug!("Received keyboard event: {:?}", event);
        wm.process_event(PlatformEvent::Keybinding(event), &mut config)
      }
      _ = cleanup_interval.tick() => {
        if wm.state.is_paused {
          Ok(())
        } else {
          custom::taskbar::enforce_hidden_taskbars(&mut wm.state, &config);
          wm.state.cleanup_invalid_windows()
        }
      },
      Some((
        message,
        response_tx,
        disconnection_tx
      )) = ipc_server.message_rx.recv() => {
        tracing::info!("Received IPC message: {:?}", message);

        if let Err(err) = ipc_server.process_message(
          message,
          &response_tx,
          &disconnection_tx,
          &mut wm,
          &mut config,
        ) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(wm_event) = wm.event_rx.recv() => {
        tracing::debug!("Received WM event: {:?}", wm_event);

        // Disable mouse listener when the WM is paused.
        if let WmEvent::PauseChanged { is_paused } = wm_event {
          let _ = mouse_listener.enable(!is_paused);
        }

        // Update keybinding and mouse listeners on config changes.
        if matches!(
          wm_event,
          WmEvent::UserConfigChanged { .. }
            | WmEvent::BindingModesChanged { .. }
            | WmEvent::PauseChanged { .. }
        ) {
          keybinding_listener.update(
            &config
              .active_keybinding_configs(&wm.state.binding_modes, false)
              .flat_map(|kb| kb.bindings)
              .collect::<Vec<_>>(),
          );

          mouse_listener.set_enabled_events(
            if config.value.general.focus_follows_cursor {
              &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
            } else {
              &[MouseEventKind::LeftButtonUp]
            },
          )?;
        }

        if matches!(wm_event, WmEvent::UserConfigChanged { .. }) {
          custom::taskbar::sync_monitor_taskbars(&mut wm.state, &config);
        }

        if let Err(err) = ipc_server.process_event(wm_event) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(()) = tray.config_reload_rx.recv() => {
        wm.process_commands(
          &vec![InvokeCommand::WmReloadConfig],
          None,
          &mut config,
        ).map(|_| ())
      },
      Some(drag_ev) = maximized_drag_rx.recv() => {
        #[cfg(target_os = "windows")]
        {
          handle_maximized_drag_event(drag_ev, &mut wm, &config)
        }
        #[cfg(not(target_os = "windows"))]
        {
          let _ = drag_ev;
          Ok(())
        }
      },
      Some(cmd) = settings_cmd_rx.recv() => {
        let res = wm.process_commands(
          &vec![cmd],
          None,
          &mut config,
        ).map(|_| ());
        if let Some(ref live) = settings_live {
          sync_settings_ui_snapshot(&wm, live);
        }
        res
      },
    };

    if let Some(ref live) = settings_live {
      sync_settings_ui_snapshot(&wm, live);
    }
    #[cfg(target_os = "windows")]
    sync_maximized_drag_handles(&wm, &maximized_drag_hook);

    if let Err(err) = res {
      tracing::error!("{:?}", err);
      dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
    }
  }

  tracing::info!("Window manager shutting down.");
  custom::taskbar::restore_all_taskbars(&mut wm.state);
  wm.cleanup(&mut config, &mut ipc_server);

  Ok(())
}

/// Routes hook-driven maximized-titlebar drags into GlazeWM's layer drop
/// preview and drop handler so holding Alt/Shift/Ctrl/Ctrl+Shift immediately
/// snaps the window into a layer zone (or free-moves it).
#[cfg(target_os = "windows")]
fn handle_maximized_drag_event(
  ev: wm_platform::MaximizedDragEvent,
  wm: &mut WindowManager,
  config: &UserConfig,
) -> anyhow::Result<()> {
  use crate::traits::WindowGetters;
  use wm_common::{ActiveDrag, ActiveDragOperation, FloatingStateConfig, WindowState};

  let hwnd = match ev {
    wm_platform::MaximizedDragEvent::Started { hwnd }
    | wm_platform::MaximizedDragEvent::Moved { hwnd }
    | wm_platform::MaximizedDragEvent::Ended { hwnd } => hwnd,
  };

  let Some(window) = wm
    .state
    .windows()
    .into_iter()
    .find(|w| w.native().id().0 == hwnd)
  else {
    wm.state.hide_drop_preview();
    return Ok(());
  };

  if wm.state.is_paused {
    wm.state.hide_drop_preview();
    return Ok(());
  }

  match ev {
    wm_platform::MaximizedDragEvent::Started { .. } => {
      let frame_opt = { window.native().frame().ok() };
      let frame = frame_opt.unwrap_or_else(|| window.native_properties().frame);
      window.set_active_drag(Some(ActiveDrag {
        operation: Some(ActiveDragOperation::Move),
        is_from_floating: false,
        initial_position: frame.clone(),
      }));
      let window = if !matches!(window.state(), WindowState::Floating(_)) {
        let w = crate::commands::window::update_window_state(
          window,
          WindowState::Floating(FloatingStateConfig {
            centered: false,
            ..config.value.window_behavior.state_defaults.floating.clone()
          }),
          &mut wm.state,
          config,
        )?;
        wm.state
          .pending_sync
          .dequeue_container_from_redraw(w.clone());
        w
      } else {
        window
      };
      window.update_native_properties(|p| {
        p.frame = frame;
        p.is_maximized = false;
      });
      custom::layers::update_preview(&window, &mut wm.state, config);
      Ok(())
    }
    wm_platform::MaximizedDragEvent::Moved { .. } => {
      // Drop the `Ref` from `window.native()` before calling `borrow_mut()`
      // inside `update_native_properties()` (otherwise RefCell panics).
      let frame_opt = { window.native().frame().ok() };
      if let Some(frame) = frame_opt {
        window.update_native_properties(|p| p.frame = frame);
      }
      custom::layers::update_preview(&window, &mut wm.state, config);
      Ok(())
    }
    wm_platform::MaximizedDragEvent::Ended { .. } => {
      let frame_opt = { window.native().frame().ok() };
      if let Some(frame) = frame_opt {
        window.update_native_properties(|p| {
          p.frame = frame;
          p.is_maximized = false;
        });
      }
      crate::events::handle_window_moved_or_resized_end(
        &window,
        &mut wm.state,
        config,
      )?;
      crate::commands::general::platform_sync(&mut wm.state, config)?;
      Ok(())
    }
  }
}

/// Keeps the maximized-titlebar drag-restore hook aware of managed HWNDs.
#[cfg(target_os = "windows")]
fn sync_maximized_drag_handles(
  wm: &WindowManager,
  hook: &wm_platform::MaximizedDragHook,
) {
  use crate::traits::WindowGetters;
  let handles: Vec<isize> = wm
    .state
    .windows()
    .into_iter()
    .map(|w| w.native().id().0)
    .collect();
  hook.update_managed_windows(&handles);
}

/// Refreshes monitor/app metadata exposed to the local Settings UI.
fn sync_settings_ui_snapshot(
  wm: &WindowManager,
  live: &std::sync::Arc<
    std::sync::RwLock<custom::settings_ui::UiLiveSnapshot>,
  >,
) {
  use crate::traits::WindowGetters;

  let mut monitors: Vec<_> = wm
    .state
    .monitors()
    .into_iter()
    .map(|m| {
      let p = m.native_properties();
      #[cfg(target_os = "windows")]
      let is_primary = m.native().is_primary().unwrap_or(false);
      #[cfg(not(target_os = "windows"))]
      let is_primary = false;
      #[cfg(target_os = "windows")]
      let (hardware_id, device_path) = (p.hardware_id, p.device_path);
      #[cfg(not(target_os = "windows"))]
      let (hardware_id, device_path): (Option<String>, Option<String>) =
        (None, None);
      (
        p.bounds.left,
        p.device_name,
        hardware_id,
        device_path,
        p.bounds.width(),
        p.bounds.height(),
        p.working_area.width(),
        p.working_area.height(),
        is_primary,
      )
    })
    .collect();
  monitors.sort_by_key(|(left, _, _, _, _, _, _, _, _)| *left);
  let monitors = monitors
    .into_iter()
    .enumerate()
    .map(|(i, (_, name, hardware_id, device_path, width, height, work_width, work_height, is_primary))| {
      custom::settings_ui::UiMonitorInfo {
        index: i + 1,
        name,
        hardware_id,
        device_path,
        width,
        height,
        work_width,
        work_height,
        is_primary,
      }
    })
    .collect();

  let mut open_apps: Vec<String> = wm
    .state
    .windows()
    .into_iter()
    .map(|w| w.native_properties().process_name)
    .filter(|n| !n.is_empty())
    .collect();
  open_apps.sort_by_key(|a| a.to_ascii_lowercase());
  open_apps.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

  if let Ok(mut guard) = live.write() {
    guard.monitors = monitors;
    guard.open_apps = open_apps;
  }
}

/// Initialize logging with the specified verbosity level.
///
/// Error logs are saved to `~/.glzr/glazewm/errors.log`.
fn setup_logging(verbosity: &Verbosity) -> anyhow::Result<()> {
  let error_log_dir = home::home_dir()
    .context("Unable to get home directory.")?
    .join(".glzr/glazewm/");

  let error_writer =
    tracing_appender::rolling::never(error_log_dir, "errors.log");

  let subscriber = tracing_subscriber::registry()
    .with(
      // Output to stdout with specified verbosity level.
      fmt::Layer::new()
        .with_writer(std::io::stdout.with_max_level(verbosity.level())),
    )
    .with(
      // Output to error log file.
      fmt::Layer::new()
        .with_writer(error_writer.with_max_level(Level::ERROR)),
    );

  tracing::subscriber::set_global_default(subscriber)?;

  tracing::info!(
    "Starting WM with log level {:?}.",
    verbosity.level().to_string()
  );

  Ok(())
}

/// Launches watcher binary (Windows-only). This is a separate process that
/// is responsible for restoring hidden windows in case the main WM process
/// crashes.
///
/// This assumes the watcher binary exists in the same directory as the
/// WM binary.
#[allow(unused)]
fn start_watcher_process() -> anyhow::Result<(), Error> {
  let watcher_path = env::current_exe()?
    .parent()
    .context("Failed to resolve path to the watcher process.")?
    .join("powerwm-watcher.exe");

  #[cfg(target_os = "windows")]
  {
    let pid_str = std::process::id().to_string();
    wm_platform::spawn_no_inherit(&watcher_path, &[pid_str.as_str()])
      .map_err(|e| anyhow::anyhow!("Failed to start watcher process: {e}"))
  }
  #[cfg(not(target_os = "windows"))]
  {
    Command::new(&watcher_path)
      .spawn()
      .context("Failed to start watcher process.")?;
    Ok(())
  }
}

/// Updates the current process' PATH by querying the login shell.
///
/// Apps launched outside a terminal (Spotlight, Finder, login items)
/// inherit a PATH that only contains `/usr/bin:/bin:/usr/sbin:/sbin`. This
/// causes `shell-exec` to fail for binaries that aren't in the system
/// PATH.
#[cfg(target_os = "macos")]
fn update_path_env() {
  let shell =
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());

  // Use `-l` and `-i` (login + interactive) so that both profile and rc
  // files are sourced.
  let path_var = match std::process::Command::new(&shell)
    .args(["-lic", "printf '%s' \"$PATH\""])
    .output()
  {
    Ok(output) if output.status.success() => {
      String::from_utf8(output.stdout)
        .ok()
        .filter(|path| !path.is_empty())
    }
    _ => None,
  };

  if let Some(path) = path_var {
    std::env::set_var("PATH", path);
  } else {
    tracing::warn!(
      "Failed to query login shell for PATH. Keeping existing PATH."
    );
  }
}
