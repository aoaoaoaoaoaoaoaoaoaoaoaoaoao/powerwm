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
pub use native_taskbar::{all_taskbars, set_taskbar_visible};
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
