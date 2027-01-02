use windows::{
  core::w,
  Win32::{
    Foundation::HWND,
    Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST},
    UI::WindowsAndMessaging::{
      FindWindowExW, IsWindowVisible, ShowWindow, SW_HIDE, SW_SHOW,
    },
  },
};

/// Returns `(taskbar_hwnd, hmonitor)` for every native Windows taskbar
/// (`Shell_TrayWnd` on the primary monitor and each `Shell_SecondaryTrayWnd`
/// on secondary monitors).
#[must_use]
pub fn all_taskbars() -> Vec<(isize, isize)> {
  let mut results = Vec::new();

  for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
    let mut prev = HWND(0);
    loop {
      // SAFETY: Enumerates top-level taskbar windows by static class name.
      let hwnd = unsafe { FindWindowExW(HWND(0), prev, class, None) };
      if hwnd.0 == 0 {
        break;
      }
      // SAFETY: `hwnd` is a valid top-level window returned above.
      let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
      results.push((hwnd.0, hmonitor.0));
      prev = hwnd;
    }
  }

  results
}

/// Returns whether the taskbar window is currently visible.
#[must_use]
pub fn is_taskbar_visible(hwnd: isize) -> bool {
  if hwnd == 0 {
    return false;
  }
  // SAFETY: `hwnd` was enumerated from `all_taskbars`.
  unsafe { IsWindowVisible(HWND(hwnd)).as_bool() }
}

/// Shows or hides a native Windows taskbar window by HWND.
pub fn set_taskbar_visible(hwnd: isize, visible: bool) {
  if hwnd == 0 {
    return;
  }
  let cmd = if visible { SW_SHOW } else { SW_HIDE };
  // SAFETY: `hwnd` was enumerated from `all_taskbars`.
  unsafe {
    let _ = ShowWindow(HWND(hwnd), cmd);
  }
}
