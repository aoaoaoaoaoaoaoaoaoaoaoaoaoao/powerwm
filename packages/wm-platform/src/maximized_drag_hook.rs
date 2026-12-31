use std::{
  cell::Cell,
  collections::HashSet,
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, RwLock,
  },
  time::{Duration, Instant},
};

use tokio::sync::mpsc;

use windows::Win32::{
  Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
  UI::WindowsAndMessaging::{
    CallNextHookEx, GetAncestor, GetWindowPlacement, GetWindowRect,
    IsZoomed, SendMessageTimeoutW, SetWindowPlacement, SetWindowPos,
    SetWindowsHookExW, UnhookWindowsHookEx, WindowFromPoint, GA_ROOT,
    HHOOK, HTCAPTION, HTTRANSPARENT, MSLLHOOKSTRUCT, SMTO_ABORTIFHUNG,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE, WH_MOUSE_LL,
    WINDOWPLACEMENT, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCHITTEST, WPF_ASYNCWINDOWPLACEMENT,
  },
};

use crate::Dispatcher;

const MOVE_EVENT_INTERVAL: Duration = Duration::from_millis(8);

/// Lifecycle events emitted when dragging a maximized window's titlebar.
#[derive(Clone, Copy, Debug)]
pub enum MaximizedDragEvent {
  Started { hwnd: isize },
  Moved { hwnd: isize },
  Ended { hwnd: isize },
}

thread_local! {
  static MAX_HOOK: Cell<Option<Arc<SharedState>>> = Cell::default();
}

#[derive(Debug)]
struct TitlebarSession {
  hwnd: isize,
  start_x: i32,
  start_y: i32,
  restore_pending: bool,
  grab_ratio_x: f32,
  offset_x: i32,
  offset_y: i32,
  restored_w: i32,
  restored_h: i32,
  started_sent: bool,
  last_notify: Instant,
}

#[derive(Clone, Copy, Debug)]
struct MoveTarget {
  hwnd: isize,
  x: i32,
  y: i32,
  restore_size: Option<(i32, i32)>,
}

#[derive(Debug, Default)]
struct MoverState {
  target: Mutex<(Option<MoveTarget>, bool)>,
  signal: Condvar,
}

#[derive(Debug)]
struct SharedState {
  pending: AtomicBool,
  dragging: AtomicBool,
  session: Mutex<Option<TitlebarSession>>,
  managed_handles: RwLock<HashSet<isize>>,
  event_tx: mpsc::UnboundedSender<MaximizedDragEvent>,
  mover: MoverState,
}

/// Lightweight Windows low-level mouse hook that restores and drags a
/// maximized window when dragging its titlebar (`HTCAPTION`) even while
/// Windows Snap (`WindowArrangementActive`) is disabled (`0`).
///
/// Purely for plain titlebar drags: never intercepts `Alt`, `Shift`, or
/// `Ctrl`, and passes single/double clicks through untouched.
#[derive(Debug)]
pub struct MaximizedDragHook {
  handle: HHOOK,
  shared: Arc<SharedState>,
  dispatcher: Dispatcher,
}

impl MaximizedDragHook {
  pub fn new(
    dispatcher: &Dispatcher,
    event_tx: mpsc::UnboundedSender<MaximizedDragEvent>,
  ) -> crate::Result<Self> {
    let shared = Arc::new(SharedState {
      pending: AtomicBool::new(false),
      dragging: AtomicBool::new(false),
      session: Mutex::new(None),
      managed_handles: RwLock::new(HashSet::new()),
      event_tx,
      mover: MoverState::default(),
    });

    let mover_shared = Arc::clone(&shared);
    std::thread::spawn(move || Self::mover_thread(&mover_shared));

    let shared_clone = Arc::clone(&shared);
    let handle = dispatcher.dispatch_sync(move || {
      MAX_HOOK.with(|state| {
        state.set(Some(shared_clone));
      });
      unsafe {
        SetWindowsHookExW(
          WH_MOUSE_LL,
          Some(Self::hook_proc),
          HINSTANCE::default(),
          0,
        )
      }
    })??;

    Ok(Self {
      handle,
      shared,
      dispatcher: dispatcher.clone(),
    })
  }

  pub fn update_managed_windows(&self, handles: &[isize]) {
    {
      let current = self
        .shared
        .managed_handles
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      if current.len() == handles.len()
        && handles.iter().all(|h| current.contains(h))
      {
        return;
      }
    }
    let mut current = self
      .shared
      .managed_handles
      .write()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    current.clear();
    current.extend(handles.iter().copied());
  }

  fn mover_thread(shared: &SharedState) {
    loop {
      let target = {
        let mut guard = shared
          .mover
          .target
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner);
        while guard.0.is_none() && !guard.1 {
          guard = shared
            .mover
            .signal
            .wait(guard)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if guard.1 {
          return;
        }
        guard.0.take()
      };

      if let Some(target) = target {
        let hwnd = HWND(target.hwnd);
        if let Some((w, h)) = target.restore_size {
          let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
          };
          unsafe {
            let _ = GetWindowPlacement(hwnd, &raw mut wp);
            wp.flags |= WPF_ASYNCWINDOWPLACEMENT;
            wp.showCmd = SW_RESTORE.0 as u32;
            wp.rcNormalPosition = RECT {
              left: target.x,
              top: target.y,
              right: target.x + w,
              bottom: target.y + h,
            };
            let _ = SetWindowPlacement(hwnd, &raw const wp);
          }
        } else {
          unsafe {
            let _ = SetWindowPos(
              hwnd,
              None,
              target.x,
              target.y,
              0,
              0,
              SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            );
          }
        }
      }
    }
  }

  fn is_titlebar_hit(hwnd: HWND, root: HWND, x: i32, y: i32) -> bool {
    let packed_x = (x as i16) as u16 as usize;
    let packed_y = (y as i16) as u16 as usize;
    let hit_lparam = LPARAM((packed_x | (packed_y << 16)) as isize);

    let mut result: usize = 0;
    let ok = unsafe {
      SendMessageTimeoutW(
        hwnd,
        WM_NCHITTEST,
        WPARAM(0),
        hit_lparam,
        SMTO_ABORTIFHUNG,
        25,
        Some(&raw mut result),
      )
    };
    if ok.0 != 0 {
      let code = result as isize;
      if code == HTCAPTION as isize {
        return true;
      }
      if code != HTTRANSPARENT as isize || hwnd == root {
        return false;
      }
    }

    let mut root_result: usize = 0;
    let ok = unsafe {
      SendMessageTimeoutW(
        root,
        WM_NCHITTEST,
        WPARAM(0),
        hit_lparam,
        SMTO_ABORTIFHUNG,
        25,
        Some(&raw mut root_result),
      )
    };
    ok.0 != 0 && (root_result as isize) == HTCAPTION as isize
  }

  fn build_session(
    root: HWND,
    rect: &RECT,
    cursor_x: i32,
    cursor_y: i32,
  ) -> TitlebarSession {
    let cur_w = (rect.right - rect.left).max(1) as f32;
    let grab_ratio_x = ((cursor_x - rect.left) as f32 / cur_w).clamp(0.05, 0.95);
    let mut wp = WINDOWPLACEMENT {
      length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
      ..Default::default()
    };
    let (restored_w, restored_h) =
      if unsafe { GetWindowPlacement(root, &raw mut wp) }.is_ok() {
        let w = (wp.rcNormalPosition.right - wp.rcNormalPosition.left).max(400);
        let h = (wp.rcNormalPosition.bottom - wp.rcNormalPosition.top).max(300);
        (w, h)
      } else {
        (((rect.right - rect.left) * 7) / 10, ((rect.bottom - rect.top) * 7) / 10)
      };

    TitlebarSession {
      hwnd: root.0,
      start_x: cursor_x,
      start_y: cursor_y,
      restore_pending: true,
      grab_ratio_x,
      offset_x: 0,
      offset_y: (cursor_y - rect.top).clamp(8, 36),
      restored_w,
      restored_h,
      started_sent: false,
      last_notify: Instant::now(),
    }
  }

  fn end_session(shared: &SharedState) {
    shared.pending.store(false, Ordering::Relaxed);
    shared.dragging.store(false, Ordering::Relaxed);
    let session = shared
      .session
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .take();
    shared
      .mover
      .target
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
      .0 = None;
    if let Some(session) = session {
      if session.started_sent {
        let _ = shared
          .event_tx
          .send(MaximizedDragEvent::Ended { hwnd: session.hwnd });
      }
    }
  }

  unsafe extern "system" fn hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    if code >= 0 {
      let msg = wparam.0 as u32;
      let shared_opt = MAX_HOOK.with(|s| {
        let r = s.take();
        let cloned = r.clone();
        s.set(r);
        cloned
      });

      if let Some(shared) = shared_opt {
        match msg {
          WM_LBUTTONDOWN => {
            let input = *(lparam.0 as *const MSLLHOOKSTRUCT);
            let hwnd = WindowFromPoint(input.pt);
            if hwnd.0 != 0 {
              let root = GetAncestor(hwnd, GA_ROOT);
              if root.0 != 0 && IsZoomed(root).as_bool() {
                let is_managed = shared
                  .managed_handles
                  .read()
                  .unwrap_or_else(std::sync::PoisonError::into_inner)
                  .contains(&root.0);
                if is_managed {
                  let mut rect = RECT::default();
                  if GetWindowRect(root, &raw mut rect).is_ok()
                    && input.pt.y >= rect.top
                    && input.pt.y - rect.top <= 96
                    && Self::is_titlebar_hit(hwnd, root, input.pt.x, input.pt.y)
                  {
                    *shared
                      .session
                      .lock()
                      .unwrap_or_else(std::sync::PoisonError::into_inner) =
                      Some(Self::build_session(root, &rect, input.pt.x, input.pt.y));
                    shared.pending.store(true, Ordering::Relaxed);
                  }
                }
              }
            }
          }
          WM_MOUSEMOVE => {
            if shared.pending.load(Ordering::Relaxed)
              || shared.dragging.load(Ordering::Relaxed)
            {
              let input = *(lparam.0 as *const MSLLHOOKSTRUCT);
              let (update, notify) = {
                let mut guard = shared
                  .session
                  .lock()
                  .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(session) = guard.as_mut() {
                  if session.restore_pending {
                    let moved = (input.pt.x - session.start_x).abs() >= 6
                      || (input.pt.y - session.start_y).abs() >= 6;
                    if !moved {
                      (None, None)
                    } else {
                      session.restore_pending = false;
                      session.started_sent = true;
                      session.last_notify = Instant::now();
                      session.offset_x =
                        (session.restored_w as f32 * session.grab_ratio_x).round()
                          as i32;
                      shared.pending.store(false, Ordering::Relaxed);
                      shared.dragging.store(true, Ordering::Relaxed);
                      (
                        Some(MoveTarget {
                          hwnd: session.hwnd,
                          x: input.pt.x - session.offset_x,
                          y: input.pt.y - session.offset_y,
                          restore_size: Some((session.restored_w, session.restored_h)),
                        }),
                        Some(MaximizedDragEvent::Started { hwnd: session.hwnd }),
                      )
                    }
                  } else {
                    let now = Instant::now();
                    let ev = if now.duration_since(session.last_notify)
                      >= MOVE_EVENT_INTERVAL
                    {
                      session.last_notify = now;
                      Some(MaximizedDragEvent::Moved { hwnd: session.hwnd })
                    } else {
                      None
                    };
                    (
                      Some(MoveTarget {
                        hwnd: session.hwnd,
                        x: input.pt.x - session.offset_x,
                        y: input.pt.y - session.offset_y,
                        restore_size: None,
                      }),
                      ev,
                    )
                  }
                } else {
                  (None, None)
                }
              };

              if let Some(target) = update {
                let mut mg = shared
                  .mover
                  .target
                  .lock()
                  .unwrap_or_else(std::sync::PoisonError::into_inner);
                mg.0 = Some(target);
                shared.mover.signal.notify_one();
              }
              if let Some(ev) = notify {
                let _ = shared.event_tx.send(ev);
              }
            }
          }
          WM_LBUTTONUP => {
            if shared.pending.load(Ordering::Relaxed)
              || shared.dragging.load(Ordering::Relaxed)
            {
              Self::end_session(&shared);
            }
          }
          _ => {}
        }
      }
    }

    CallNextHookEx(None, code, wparam, lparam)
  }
}

impl Drop for MaximizedDragHook {
  fn drop(&mut self) {
    Self::end_session(&self.shared);
    {
      let mut mg = self
        .shared
        .mover
        .target
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      mg.1 = true;
      self.shared.mover.signal.notify_one();
    }
    let handle = self.handle;
    let _ = self.dispatcher.dispatch_sync(move || {
      MAX_HOOK.with(|s| {
        s.take();
      });
      unsafe {
        let _ = UnhookWindowsHookEx(handle);
      }
    });
  }
}
