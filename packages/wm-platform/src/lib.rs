#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::missing_errors_doc)]
#![feature(iterator_try_collect)]

mod dispatcher;
mod display;
mod display_listener;
mod error;
mod event_loop;
mod keybinding_listener;
#[cfg(target_os = "windows")]
mod maximized_drag_hook;
mod models;
mod mouse_listener;
#[cfg(target_os = "windows")]
mod native_drop_preview;
#[cfg(target_os = "windows")]
mod native_taskbar;
mod native_window;
mod platform_event;
mod platform_impl;
mod single_instance;
mod thread_bound;
mod window_listener;

#[cfg(feature = "test_utils")]
pub mod test_utils;

pub use dispatcher::*;
pub use display::*;
pub use display_listener::*;
pub use error::*;
pub use event_loop::*;
pub use keybinding_listener::*;
#[cfg(target_os = "windows")]
pub use maximized_drag_hook::{MaximizedDragEvent, MaximizedDragHook};
pub use models::*;
pub use mouse_listener::*;
#[cfg(target_os = "windows")]
pub use native_drop_preview::{DropPreviewStyle, NativeDropPreview};
#[cfg(target_os = "windows")]
pub use native_taskbar::{all_taskbars, is_taskbar_visible, set_taskbar_visible};
pub use native_window::*;
pub use platform_event::*;
pub use single_instance::*;
pub use thread_bound::*;
pub use window_listener::*;
// TODO: Avoid exposing `windows` crate types in the public API.
#[cfg(target_os = "windows")]
pub use windows::Win32::UI::WindowsAndMessaging::{
  SET_WINDOW_POS_FLAGS, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
  SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WINDOW_EX_STYLE,
  WINDOW_STYLE, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
  WS_MAXIMIZEBOX,
};

/// Returns whether either Shift key is currently held down.
#[must_use]
pub fn is_shift_down() -> bool {
  #[cfg(target_os = "windows")]
  unsafe {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
      GetAsyncKeyState, VK_SHIFT,
    };
    (GetAsyncKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0
  }
  #[cfg(not(target_os = "windows"))]
  {
    false
  }
}

/// Returns whether either Alt key is currently held down.
#[must_use]
pub fn is_alt_down() -> bool {
  #[cfg(target_os = "windows")]
  unsafe {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
      GetAsyncKeyState, VK_MENU,
    };
    (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0
  }
  #[cfg(not(target_os = "windows"))]
  {
    false
  }
}

/// Returns whether either Ctrl key is currently held down.
#[must_use]
pub fn is_ctrl_down() -> bool {
  #[cfg(target_os = "windows")]
  unsafe {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
      GetAsyncKeyState, VK_CONTROL,
    };
    (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0
  }
  #[cfg(not(target_os = "windows"))]
  {
    false
  }
}

/// Spawns `exe_path` on Windows with `bInheritHandles = FALSE` and
/// `CREATE_NO_WINDOW` so the child process cannot inherit any parent socket
/// or file handles (e.g. IPC port `6123` or Settings UI port `6124`).
#[cfg(target_os = "windows")]
pub fn spawn_no_inherit(
  exe_path: &std::path::Path,
  args: &[&str],
) -> crate::Result<()> {
  use std::os::windows::ffi::OsStrExt;
  use windows::core::{PCWSTR, PWSTR};
  use windows::Win32::Foundation::CloseHandle;
  use windows::Win32::System::Threading::{
    CreateProcessW, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
  };

  let mut wide_path: Vec<u16> = exe_path
    .as_os_str()
    .encode_wide()
    .chain(std::iter::once(0))
    .collect();
  let mut cmd_str = format!("\"{}\"", exe_path.display());
  for arg in args {
    cmd_str.push(' ');
    cmd_str.push_str(arg);
  }
  let mut cmd_line: Vec<u16> =
    cmd_str.encode_utf16().chain(std::iter::once(0)).collect();

  let startup = STARTUPINFOW {
    cb: std::mem::size_of::<STARTUPINFOW>() as u32,
    ..Default::default()
  };
  let mut proc_info = PROCESS_INFORMATION::default();

  unsafe {
    CreateProcessW(
      PCWSTR(wide_path.as_ptr()),
      PWSTR(cmd_line.as_mut_ptr()),
      None,
      None,
      false, // bInheritHandles = FALSE: never inherit sockets/pipes/files
      CREATE_NO_WINDOW,
      None,
      None,
      &startup,
      &mut proc_info,
    )
    .map_err(|e| crate::Error::Platform(e.to_string()))?;

    let _ = CloseHandle(proc_info.hThread);
    let _ = CloseHandle(proc_info.hProcess);
  }

  Ok(())
}

/// Sets `HKCU\Control Panel\Desktop\MouseCornerClipLength` on Windows (`"0"`
/// disables the 6px sticky corner trap between monitors; `"6"` restores the
/// Windows default). Windows applies the change after sign-out/sign-in.
#[cfg(target_os = "windows")]
pub fn set_mouse_corner_clip(length: u32) -> crate::Result<()> {
  use windows::core::w;
  use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_SZ,
  };

  let mut hkey = Default::default();
  let val_str = length.to_string();
  let val_wide: Vec<u16> =
    val_str.encode_utf16().chain(std::iter::once(0)).collect();
  let byte_len = val_wide.len() * std::mem::size_of::<u16>();

  unsafe {
    let status = RegOpenKeyExW(
      HKEY_CURRENT_USER,
      w!("Control Panel\\Desktop"),
      0,
      KEY_SET_VALUE,
      &mut hkey,
    );
    if status.is_err() {
      return Err(crate::Error::Platform(format!(
        "RegOpenKeyExW failed: {:?}",
        status
      )));
    }
    let bytes =
      std::slice::from_raw_parts(val_wide.as_ptr().cast::<u8>(), byte_len);
    let set_status = RegSetValueExW(
      hkey,
      w!("MouseCornerClipLength"),
      0,
      REG_SZ,
      Some(bytes),
    );
    let _ = RegCloseKey(hkey);
    if set_status.is_err() {
      return Err(crate::Error::Platform(format!(
        "RegSetValueExW failed: {:?}",
        set_status
      )));
    }
  }
  Ok(())
}

/// Blocks until the process with `pid` terminates (zero polling CPU).
/// Returns `true` if the wait succeeded, `false` if the process could not be
/// opened (e.g. already exited).
#[cfg(target_os = "windows")]
#[must_use]
pub fn wait_for_process_exit(pid: u32) -> bool {
  use windows::Win32::Foundation::CloseHandle;
  use windows::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
  };

  unsafe {
    let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
      return false;
    };
    let _ = WaitForSingleObject(handle, INFINITE);
    let _ = CloseHandle(handle);
    true
  }
}
