use std::sync::OnceLock;

use windows::{
  core::w,
  Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
    Graphics::Gdi::{
      CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
      SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
      BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HGDIOBJ,
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
      SetWindowPos, ShowWindow, UpdateLayeredWindow, HWND_TOPMOST,
      SWP_NOACTIVATE, SW_HIDE, ULW_ALPHA, WNDCLASSW, WS_EX_LAYERED,
      WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
      WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use crate::Rect;

static PREVIEW_CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

unsafe extern "system" fn preview_wnd_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  // SAFETY: Forward all messages to the default window procedure.
  unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ensure_class_registered() {
  PREVIEW_CLASS_REGISTERED.get_or_init(|| {
    let wnd_class = WNDCLASSW {
      lpszClassName: w!("GlazeWM_DropPreview"),
      lpfnWndProc: Some(preview_wnd_proc),
      ..Default::default()
    };
    // SAFETY: `wnd_class` holds a static class name and valid wndproc.
    unsafe { RegisterClassW(&raw const wnd_class) };
  });
}

/// Visual style for [`NativeDropPreview`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DropPreviewStyle {
  /// RGB fill/border tint color.
  pub rgb: (u8, u8, u8),
  /// Fill opacity (0..=255).
  pub fill_alpha: u8,
  /// Border opacity (0..=255).
  pub border_alpha: u8,
  /// Border thickness in physical pixels.
  pub border_px: i32,
  /// Corner radius in physical pixels.
  pub corner_radius: i32,
}

impl Default for DropPreviewStyle {
  fn default() -> Self {
    Self {
      rgb: (141, 188, 255), // matches default focused border `#8dbcff`
      fill_alpha: 58,
      border_alpha: 215,
      border_px: 3,
      corner_radius: 10,
    }
  }
}

/// Lightweight, click-through, topmost layered overlay used to preview
/// drop-target rectangles during window drags and divider resizes.
///
/// Rendered via a 32-bit premultiplied-alpha DIB handed to
/// `UpdateLayeredWindow` so both the translucent fill and crisp rounded
/// border composite smoothly over any application with zero flicker.
pub struct NativeDropPreview {
  hwnd: isize,
  visible: bool,
  last_rect: Option<Rect>,
  last_style: Option<DropPreviewStyle>,
}

impl std::fmt::Debug for NativeDropPreview {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("NativeDropPreview")
      .field("hwnd", &self.hwnd)
      .field("visible", &self.visible)
      .field("last_rect", &self.last_rect)
      .finish()
  }
}

impl NativeDropPreview {
  /// Creates a new hidden drop-preview overlay window.
  pub fn new() -> crate::Result<Self> {
    ensure_class_registered();

    // SAFETY: Creates a zero-sized hidden layered click-through popup.
    let hwnd = unsafe {
      CreateWindowExW(
        WS_EX_LAYERED
          | WS_EX_TRANSPARENT
          | WS_EX_TOPMOST
          | WS_EX_TOOLWINDOW
          | WS_EX_NOACTIVATE,
        w!("GlazeWM_DropPreview"),
        w!(""),
        WS_POPUP,
        0,
        0,
        1,
        1,
        HWND(0),
        None,
        None,
        None,
      )
    };

    if hwnd.0 == 0 {
      return Err(crate::Error::Platform(
        "Failed to create drop-preview overlay window.".to_string(),
      ));
    }

    Ok(Self {
      hwnd: hwnd.0,
      visible: false,
      last_rect: None,
      last_style: None,
    })
  }

  /// Shows or updates the overlay at `rect` with `style`.
  ///
  /// Skips redrawing when neither the rect nor style has changed.
  pub fn show(&mut self, rect: &Rect, style: DropPreviewStyle) {
    let w = rect.width();
    let h = rect.height();
    if w <= 0 || h <= 0 || self.hwnd == 0 {
      self.hide();
      return;
    }

    if self.visible
      && self.last_rect.as_ref() == Some(rect)
      && self.last_style == Some(style)
    {
      return;
    }

    let hwnd = HWND(self.hwnd);
    let size_changed = self
      .last_rect
      .as_ref()
      .is_none_or(|r| r.width() != w || r.height() != h)
      || self.last_style != Some(style);

    if size_changed {
      Self::render_layered(hwnd, rect, style);
    } else {
      // Pure position update: skip DIB reallocation/rasterization.
      unsafe {
        let _ = SetWindowPos(
          hwnd,
          HWND_TOPMOST,
          rect.x(),
          rect.y(),
          w,
          h,
          SWP_NOACTIVATE,
        );
      }
    }

    if !self.visible {
      unsafe {
        let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_SHOWNA);
      }
      self.visible = true;
    }

    self.last_rect = Some(rect.clone());
    self.last_style = Some(style);
  }

  /// Hides the overlay if currently visible.
  pub fn hide(&mut self) {
    if !self.visible || self.hwnd == 0 {
      return;
    }
    unsafe {
      let _ = ShowWindow(HWND(self.hwnd), SW_HIDE);
    }
    self.visible = false;
    self.last_rect = None;
  }

  /// Rasterizes a rounded translucent fill + crisp border into a top-down
  /// 32-bit premultiplied BGRA DIB and commits it with `UpdateLayeredWindow`.
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
  fn render_layered(hwnd: HWND, rect: &Rect, style: DropPreviewStyle) {
    let w = rect.width().max(1);
    let h = rect.height().max(1);

    let bmi = BITMAPINFO {
      bmiHeader: BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down DIB
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
      },
      ..Default::default()
    };

    unsafe {
      let mem_dc = CreateCompatibleDC(None);
      if mem_dc.0 == 0 {
        return;
      }

      let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
      let Ok(dib) = CreateDIBSection(
        mem_dc,
        &raw const bmi,
        DIB_RGB_COLORS,
        &raw mut bits,
        None,
        0,
      ) else {
        let _ = DeleteDC(mem_dc);
        return;
      };

      if dib.0 == 0 || bits.is_null() {
        let _ = DeleteDC(mem_dc);
        return;
      }

      let pixels =
        std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);

      let (r, g, b) = style.rgb;
      let radius = style.corner_radius.min(w / 2).min(h / 2).max(0) as f32;
      let border = style.border_px.max(0) as f32;
      let fill_a = f32::from(style.fill_alpha) / 255.0;
      let border_a = f32::from(style.border_alpha) / 255.0;
      let half_w = w as f32 * 0.5;
      let half_h = h as f32 * 0.5;
      let box_hw = (half_w - radius).max(0.0);
      let box_hh = (half_h - radius).max(0.0);

      let premul = |alpha: f32| -> u32 {
        let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
        let pr = (f32::from(r) * alpha.clamp(0.0, 1.0)).round() as u32;
        let pg = (f32::from(g) * alpha.clamp(0.0, 1.0)).round() as u32;
        let pb = (f32::from(b) * alpha.clamp(0.0, 1.0)).round() as u32;
        (a << 24) | (pr << 16) | (pg << 8) | pb
      };

      let fill_px = premul(fill_a);
      let border_px_val = premul(border_a);

      // Signed-distance rounded rectangle with 1px anti-aliased edge.
      for y in 0..h {
        let py = (y as f32 + 0.5 - half_h).abs() - box_hh;
        let dy = py.max(0.0);
        let row = (y * w) as usize;

        for x in 0..w {
          let px = (x as f32 + 0.5 - half_w).abs() - box_hw;
          let dx = px.max(0.0);
          let dist = dx.hypot(dy) + px.max(py).min(0.0) - radius;

          if dist > 0.5 {
            pixels[row + x as usize] = 0;
          } else if dist > -0.5 {
            // Outer anti-aliased border pixel.
            let cov = 0.5 - dist;
            pixels[row + x as usize] = premul(border_a * cov);
          } else if dist > -border {
            pixels[row + x as usize] = border_px_val;
          } else if dist > -border - 1.0 && border > 0.0 {
            // Inner transition between border and translucent fill.
            let t = (-dist - border).clamp(0.0, 1.0);
            pixels[row + x as usize] = premul(border_a * (1.0 - t) + fill_a * t);
          } else {
            pixels[row + x as usize] = fill_px;
          }
        }
      }

      let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
      let dst_pos = POINT { x: rect.x(), y: rect.y() };
      let dst_size = SIZE { cx: w, cy: h };
      let src_pos = POINT { x: 0, y: 0 };
      let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
      };

      let _ = UpdateLayeredWindow(
        hwnd,
        None,
        Some(&raw const dst_pos),
        Some(&raw const dst_size),
        mem_dc,
        Some(&raw const src_pos),
        COLORREF(0),
        Some(&raw const blend),
        ULW_ALPHA,
      );

      let _ = SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        rect.x(),
        rect.y(),
        w,
        h,
        SWP_NOACTIVATE,
      );

      SelectObject(mem_dc, old_obj);
      let _ = DeleteObject(HGDIOBJ(dib.0));
      let _ = DeleteDC(mem_dc);
    }
  }
}

impl Drop for NativeDropPreview {
  fn drop(&mut self) {
    if self.hwnd != 0 {
      // SAFETY: Destroy the owned overlay window once.
      unsafe {
        let _ = DestroyWindow(HWND(self.hwnd));
      }
      self.hwnd = 0;
    }
  }
}
