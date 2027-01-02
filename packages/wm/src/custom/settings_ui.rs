use std::{
  fs,
  io::{Read, Write},
  net::{TcpListener, TcpStream},
  path::PathBuf,
  sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, RwLock,
  },
  thread,
  time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::warn;

use wm_common::{InvokeCommand, MonitorLayersConfig};

/// Live metadata snapshot shared with the Settings UI HTTP thread.
#[derive(Clone, Debug, Default, Serialize)]
pub struct UiLiveSnapshot {
  pub monitors: Vec<UiMonitorInfo>,
  pub open_apps: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UiMonitorInfo {
  pub index: usize,
  pub name: String,
  #[serde(default)]
  pub hardware_id: Option<String>,
  #[serde(default)]
  pub device_path: Option<String>,
  pub width: i32,
  pub height: i32,
  #[serde(default)]
  pub work_width: i32,
  #[serde(default)]
  pub work_height: i32,
  pub is_primary: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SettingsPayload {
  layers: Vec<MonitorLayersConfig>,
  #[serde(default)]
  hidden_taskbar_monitors: Vec<serde_json::Value>,
  #[serde(default)]
  window_homes_enabled: Option<bool>,
  #[serde(default)]
  layer0_tiling_enabled: Option<bool>,
  #[serde(default)]
  disable_sticky_corners: Option<bool>,
  #[serde(default)]
  excluded_apps: Option<Vec<String>>,
  #[serde(default)]
  manual_only_apps: Option<Vec<String>>,
  hotkeys: Vec<HotkeyEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct HotkeyEntry {
  label: String,
  command: String,
  binding: String,
  #[serde(default)]
  original_binding: Option<String>,
  enabled: bool,
}

/// Preferred fixed port for the local Settings UI (right next to GlazeWM's
/// IPC port `6123`) so refreshing an open browser tab works across restarts.
pub const SETTINGS_PORT: u16 = 6124;

/// Starts the lightweight local Settings UI server on `127.0.0.1:6124`
/// (falling back to an ephemeral port only if `6124` is already in use) and
/// returns `(port, live_snapshot_handle)`.
pub fn start_server(
  config_path: PathBuf,
  cmd_tx: mpsc::UnboundedSender<InvokeCommand>,
) -> Option<(u16, Arc<RwLock<UiLiveSnapshot>>)> {
  let listener = match TcpListener::bind(("127.0.0.1", SETTINGS_PORT))
    .or_else(|err| {
      warn!("Settings UI port {SETTINGS_PORT} busy ({err}); falling back to ephemeral port.");
      TcpListener::bind("127.0.0.1:0")
    }) {
    Ok(l) => l,
    Err(err) => {
      warn!("Failed to start Settings UI server: {err}");
      return None;
    }
  };
  let port = listener.local_addr().ok()?.port();
  let csrf_token = Arc::new(uuid::Uuid::new_v4().to_string());
  let live = Arc::new(RwLock::new(UiLiveSnapshot::default()));
  let live_clone = Arc::clone(&live);
  let active_conns = Arc::new(AtomicUsize::new(0));

  thread::spawn(move || {
    for stream in listener.incoming().flatten() {
      if active_conns.load(Ordering::Acquire) >= MAX_CONCURRENT_CONNS {
        drop(stream);
        continue;
      }
      let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
      let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
      active_conns.fetch_add(1, Ordering::AcqRel);
      let conns = Arc::clone(&active_conns);
      let cfg = config_path.clone();
      let live_ref = Arc::clone(&live_clone);
      let tx = cmd_tx.clone();
      let token = Arc::clone(&csrf_token);
      thread::spawn(move || {
        struct ConnGuard(Arc<AtomicUsize>);
        impl Drop for ConnGuard {
          fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
          }
        }
        let _guard = ConnGuard(conns);
        handle_client(stream, &cfg, &live_ref, &tx, port, &token);
      });
    }
  });

  Some((port, live))
}

/// Opens the Settings UI in an app-style Edge/Chrome window (falling back to
/// the default browser).
pub fn open_in_browser(port: u16) {
  let url = format!("http://127.0.0.1:{port}");
  #[cfg(target_os = "windows")]
  {
    let candidates = [
      r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
      r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
      r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    ];
    for bin in candidates {
      if std::path::Path::new(bin).exists() {
        let _ = std::process::Command::new(bin)
          .arg(format!("--app={url}"))
          .arg("--window-size=1060,840")
          .spawn();
        return;
      }
    }
    let _ = std::process::Command::new("cmd")
      .args(["/C", "start", "", &url])
      .spawn();
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = std::process::Command::new("open").arg(&url).spawn();
  }
}

const MAX_CONCURRENT_CONNS: usize = 16;
const MAX_HEADER_BYTES: usize = 65_536;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
  headers.lines().skip(1).find_map(|line| {
    let (k, v) = line.split_once(':')?;
    if k.trim().eq_ignore_ascii_case(name) {
      Some(v.trim())
    } else {
      None
    }
  })
}

fn is_allowed_host(host: &str, port: u16) -> bool {
  host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
    || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

fn is_allowed_origin(origin: &str, port: u16) -> bool {
  let o = origin.trim_end_matches('/');
  o.eq_ignore_ascii_case(&format!("http://127.0.0.1:{port}"))
    || o.eq_ignore_ascii_case(&format!("http://localhost:{port}"))
}

fn is_allowed_referer(referer: &str, port: u16) -> bool {
  for prefix in [
    format!("http://127.0.0.1:{port}/"),
    format!("http://localhost:{port}/"),
    format!("http://127.0.0.1:{port}"),
    format!("http://localhost:{port}"),
  ] {
    if referer.len() >= prefix.len()
      && referer[..prefix.len()].eq_ignore_ascii_case(&prefix)
    {
      if prefix.ends_with('/') || referer.len() == prefix.len() {
        return true;
      }
    }
  }
  false
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
  if a.len() != b.len() {
    return false;
  }
  let mut diff = 0u8;
  for (&x, &y) in a.iter().zip(b.iter()) {
    diff |= x ^ y;
  }
  diff == 0
}

fn handle_client(
  mut stream: TcpStream,
  config_path: &PathBuf,
  live: &Arc<RwLock<UiLiveSnapshot>>,
  cmd_tx: &mpsc::UnboundedSender<InvokeCommand>,
  port: u16,
  csrf_token: &str,
) {
  let mut buf = vec![0u8; MAX_HEADER_BYTES];
  let n = match stream.read(&mut buf) {
    Ok(n) if n > 0 => n,
    _ => return,
  };

  let raw = String::from_utf8_lossy(&buf[..n]);
  let header_end_pos = match raw.find("\r\n\r\n") {
    Some(pos) => pos,
    None => {
      respond(
        &mut stream,
        "431 Request Header Fields Too Large",
        "text/plain",
        "Headers too large or incomplete",
      );
      return;
    }
  };
  let headers_str = &raw[..header_end_pos];
  let header_end = header_end_pos + 4;

  let req_line = headers_str.lines().next().unwrap_or("");
  let mut parts = req_line.split_whitespace();
  let method = parts.next().unwrap_or("");
  let path = parts.next().unwrap_or("/");

  // Enforce strict Host header to prevent DNS rebinding.
  let host_ok = header_value(headers_str, "host")
    .is_some_and(|h| is_allowed_host(h, port));
  if !host_ok {
    respond(&mut stream, "403 Forbidden", "text/plain", "Forbidden host");
    return;
  }

  // Validate Origin/Referer on any request that includes Origin.
  if let Some(origin) = header_value(headers_str, "origin") {
    if !is_allowed_origin(origin, port) {
      respond(&mut stream, "403 Forbidden", "text/plain", "Forbidden origin");
      return;
    }
  }

  // Parse and cap Content-Length to prevent unbounded memory allocation.
  let content_length = match header_value(headers_str, "content-length") {
    Some(v) => match v.parse::<usize>() {
      Ok(len) if len <= MAX_BODY_BYTES => len,
      Ok(_) => {
        respond(
          &mut stream,
          "413 Payload Too Large",
          "application/json",
          r#"{"ok":false,"error":"Payload too large"}"#,
        );
        return;
      }
      Err(_) => {
        respond(
          &mut stream,
          "400 Bad Request",
          "application/json",
          r#"{"ok":false,"error":"Invalid Content-Length"}"#,
        );
        return;
      }
    },
    None => 0,
  };

  // Require CSRF token, same-origin Origin/Referer, and JSON Content-Type on
  // all state-changing POST requests.
  if method == "POST" {
    let origin_or_ref_ok = match header_value(headers_str, "origin") {
      Some(origin) => is_allowed_origin(origin, port),
      None => header_value(headers_str, "referer")
        .is_some_and(|r| is_allowed_referer(r, port)),
    };
    if !origin_or_ref_ok {
      respond(&mut stream, "403 Forbidden", "application/json", r#"{"ok":false,"error":"Missing or invalid origin"}"#);
      return;
    }

    let ctype_ok = header_value(headers_str, "content-type")
      .and_then(|v| v.split(';').next())
      .is_some_and(|mt| mt.trim().eq_ignore_ascii_case("application/json"));
    if !ctype_ok {
      respond(
        &mut stream,
        "415 Unsupported Media Type",
        "application/json",
        r#"{"ok":false,"error":"Expected application/json"}"#,
      );
      return;
    }

    let token_ok = header_value(headers_str, "x-powerwm-token")
      .is_some_and(|t| constant_time_eq(t.as_bytes(), csrf_token.as_bytes()));
    if !token_ok {
      respond(&mut stream, "403 Forbidden", "application/json", r#"{"ok":false,"error":"Invalid CSRF token"}"#);
      return;
    }
  }

  let mut body = buf[header_end.min(n)..n].to_vec();
  if body.len() > content_length {
    body.truncate(content_length);
  }
  while body.len() < content_length {
    let remaining = content_length - body.len();
    let mut chunk = vec![0u8; remaining.min(8192)];
    match stream.read(&mut chunk) {
      Ok(0) | Err(_) => break,
      Ok(m) => body.extend_from_slice(&chunk[..m]),
    }
  }

  match (method, path) {
    ("GET", "/") => {
      let html = SETTINGS_HTML.replace("__POWERWM_CSRF_TOKEN__", csrf_token);
      respond(&mut stream, "200 OK", "text/html; charset=utf-8", &html);
    }
    ("GET", "/api/state") => {
      let state_json = build_state_json(config_path, live);
      respond(&mut stream, "200 OK", "application/json", &state_json);
    }
    ("POST", "/api/save") => {
      let body_str = String::from_utf8_lossy(&body);
      match serde_json::from_str::<SettingsPayload>(&body_str)
        .map_err(|e| e.to_string())
        .and_then(|p| save_to_config(config_path, &p))
      {
        Ok(()) => {
          let _ = cmd_tx.send(InvokeCommand::WmReloadConfig);
          respond(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
        }
        Err(err) => {
          let msg = serde_json::json!({ "ok": false, "error": err }).to_string();
          respond(&mut stream, "400 Bad Request", "application/json", &msg);
        }
      }
    }
    ("POST", "/api/preset/save") => {
      let body_str = String::from_utf8_lossy(&body);
      let name = serde_json::from_str::<serde_json::Value>(&body_str)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .unwrap_or_default();
      let name = name.trim().to_string();
      if name.is_empty() {
        respond(&mut stream, "400 Bad Request", "application/json", r#"{"ok":false,"error":"Empty preset name"}"#);
      } else {
        let _ = cmd_tx.send(InvokeCommand::SavePreset { name });
        respond(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
      }
    }
    ("POST", "/api/preset/apply") => {
      let body_str = String::from_utf8_lossy(&body);
      let name = serde_json::from_str::<serde_json::Value>(&body_str)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .unwrap_or_default();
      let name = name.trim().to_string();
      if name.is_empty() {
        respond(&mut stream, "400 Bad Request", "application/json", r#"{"ok":false,"error":"Empty preset name"}"#);
      } else {
        let _ = cmd_tx.send(InvokeCommand::ApplyPreset { name });
        respond(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
      }
    }
    ("POST", "/api/preset/delete") => {
      let body_str = String::from_utf8_lossy(&body);
      let name = serde_json::from_str::<serde_json::Value>(&body_str)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .unwrap_or_default();
      crate::custom::homes::delete_preset(&name);
      respond(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
    }
    ("POST", "/api/home/delete") => {
      let body_str = String::from_utf8_lossy(&body);
      let key = serde_json::from_str::<serde_json::Value>(&body_str)
        .ok()
        .and_then(|v| v.get("key").and_then(|n| n.as_str()).map(str::to_string))
        .unwrap_or_default();
      if key.is_empty() {
        respond(&mut stream, "400 Bad Request", "application/json", r#"{"ok":false,"error":"Empty key"}"#);
      } else {
        let _ = cmd_tx.send(InvokeCommand::ForgetHome { key });
        respond(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
      }
    }
    ("POST", "/api/home/clear") => {
      let _ = cmd_tx.send(InvokeCommand::ClearHomes);
      respond(&mut stream, "200 OK", "application/json", r#"{"ok":true}"#);
    }
    _ => {
      respond(&mut stream, "404 Not Found", "text/plain", "Not found");
    }
  }
}

fn respond(stream: &mut TcpStream, status: &str, ctype: &str, body: &str) {
  let resp = format!(
    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
  let _ = stream.write_all(resp.as_bytes());
  let _ = stream.flush();
}

const KNOWN_HOTKEYS: &[(&str, &str, &str)] = &[
  ("Layer 0 (Default) — Move Left", "move-in-layer --layer tiling --direction left", "lwin+left"),
  ("Layer 0 (Default) — Move Right", "move-in-layer --layer tiling --direction right", "lwin+right"),
  ("Layer 0 (Default) — Move Up", "move-in-layer --layer tiling --direction up", "lwin+up"),
  ("Layer 0 (Default) — Move Down", "move-in-layer --layer tiling --direction down", "lwin+down"),
  ("Layer 1 (Alt Zones) — Move Left", "move-in-layer --layer alt --direction left", "lwin+alt+left"),
  ("Layer 1 (Alt Zones) — Move Right", "move-in-layer --layer alt --direction right", "lwin+alt+right"),
  ("Layer 1 (Alt Zones) — Move Up", "move-in-layer --layer alt --direction up", "lwin+alt+up"),
  ("Layer 1 (Alt Zones) — Move Down", "move-in-layer --layer alt --direction down", "lwin+alt+down"),
  ("Layer 2 (Shift Zones) — Move Left", "move-in-layer --layer shift --direction left", "lwin+shift+left"),
  ("Layer 2 (Shift Zones) — Move Right", "move-in-layer --layer shift --direction right", "lwin+shift+right"),
  ("Layer 2 (Shift Zones) — Move Up", "move-in-layer --layer shift --direction up", "lwin+shift+up"),
  ("Layer 2 (Shift Zones) — Move Down", "move-in-layer --layer shift --direction down", "lwin+shift+down"),
  ("Layer 3 (Ctrl Zones) — Move Left", "move-in-layer --layer ctrl --direction left", "lwin+ctrl+left"),
  ("Layer 3 (Ctrl Zones) — Move Right", "move-in-layer --layer ctrl --direction right", "lwin+ctrl+right"),
  ("Layer 3 (Ctrl Zones) — Move Up", "move-in-layer --layer ctrl --direction up", "lwin+ctrl+up"),
  ("Layer 3 (Ctrl Zones) — Move Down", "move-in-layer --layer ctrl --direction down", "lwin+ctrl+down"),
  ("Toggle Floating (Free Move)", "toggle-floating", "alt+shift+t"),
  ("Restore Original Size", "restore-original-size", "ctrl+shift+space"),
  ("Maximize / Fullscreen", "toggle-fullscreen", "alt+shift+f"),
  ("Minimize window", "toggle-minimized", "alt+shift+m"),
  ("Close window", "close", "alt+shift+q"),
  ("Pause / Resume GlazeWM", "wm-toggle-pause", "alt+shift+p"),
  ("Reload config", "wm-reload-config", "alt+shift+r"),
  ("Exit GlazeWM", "wm-exit", "alt+shift+e"),
];

fn build_state_json(
  config_path: &PathBuf,
  live: &Arc<RwLock<UiLiveSnapshot>>,
) -> String {
  let live_snap = live.read().map(|s| s.clone()).unwrap_or_default();
  let yaml_str = fs::read_to_string(config_path).unwrap_or_default();
  let doc: serde_yaml::Value =
    serde_yaml::from_str(&yaml_str).unwrap_or(serde_yaml::Value::Null);

  let layers: serde_json::Value = doc
    .get("general")
    .and_then(|g| g.get("layers"))
    .and_then(|v| serde_json::to_value(v).ok())
    .unwrap_or_else(|| serde_json::json!([]));

  let hidden_taskbar_monitors: serde_json::Value = doc
    .get("general")
    .and_then(|g| g.get("hidden_taskbar_monitors"))
    .and_then(|v| serde_json::to_value(v).ok())
    .unwrap_or_else(|| serde_json::json!([]));

  // Extract hotkeys mapped to our known layer/quick actions without touching
  // any stock GlazeWM bindings or binding_modes.
  let mut active_kbs = Vec::new();
  if let Some(kbs) = doc.get("keybindings").and_then(|v| v.as_sequence()) {
    for kb in kbs {
      let cmds = kb.get("commands").and_then(|c| c.as_sequence());
      if cmds.is_none_or(|s| s.len() != 1) {
        continue;
      }
      let cmd = cmds
        .and_then(|s| s.first())
        .and_then(|v| v.as_str())
        .unwrap_or("");
      let binding = kb
        .get("bindings")
        .and_then(|b| b.as_sequence())
        .and_then(|s| s.first())
        .and_then(|v| v.as_str())
        .unwrap_or("");
      if !cmd.is_empty() && !binding.is_empty() {
        active_kbs.push((cmd.to_string(), binding.to_string()));
      }
    }
  }

  let hotkeys: Vec<HotkeyEntry> = KNOWN_HOTKEYS
    .iter()
    .map(|(label, cmd, default_bind)| {
      if let Some((_, bind)) = active_kbs.iter().find(|(c, _)| c == cmd) {
        HotkeyEntry {
          label: (*label).to_string(),
          command: (*cmd).to_string(),
          binding: bind.clone(),
          original_binding: Some(bind.clone()),
          enabled: true,
        }
      } else {
        HotkeyEntry {
          label: (*label).to_string(),
          command: (*cmd).to_string(),
          binding: (*default_bind).to_string(),
          original_binding: None,
          enabled: false,
        }
      }
    })
    .collect();

  let mut stock_hotkeys: Vec<serde_json::Value> = Vec::new();
  if let Some(kbs) = doc.get("keybindings").and_then(|v| v.as_sequence()) {
    for kb in kbs {
      let cmds: Vec<String> = kb
        .get("commands")
        .and_then(|c| c.as_sequence())
        .map(|s| {
          s.iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect()
        })
        .unwrap_or_default();
      let binds: Vec<String> = kb
        .get("bindings")
        .and_then(|b| b.as_sequence())
        .map(|s| {
          s.iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect()
        })
        .unwrap_or_default();
      if cmds.is_empty() || binds.is_empty() {
        continue;
      }
      let joined_cmd = cmds.join(", ");
      let is_managed_exact = cmds.len() == 1
        && hotkeys.iter().any(|hk| {
          hk.command == cmds[0]
            && hk
              .original_binding
              .as_deref()
              .is_some_and(|orig| binds.first().is_some_and(|b| b.eq_ignore_ascii_case(orig)))
        });
      if !is_managed_exact {
        stock_hotkeys.push(serde_json::json!({
          "command": joined_cmd,
          "bindings": binds,
        }));
      }
    }
  }

  let presets_file = crate::custom::homes::load_presets_file();
  let mut preset_summaries: Vec<serde_json::Value> = presets_file
    .presets
    .iter()
    .map(|(name, items)| {
      serde_json::json!({
        "name": name,
        "count": items.len(),
        "apps": items.iter().map(|e| e.process_name.clone()).collect::<Vec<_>>(),
      })
    })
    .collect();
  preset_summaries.sort_by(|a, b| {
    a.get("name")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .cmp(b.get("name").and_then(|v| v.as_str()).unwrap_or(""))
  });

  let window_homes_enabled = doc
    .get("general")
    .and_then(|g| g.get("window_homes_enabled"))
    .and_then(|v| v.as_bool())
    .unwrap_or(true);

  let layer0_tiling_enabled = doc
    .get("general")
    .and_then(|g| g.get("layer0_tiling_enabled"))
    .and_then(|v| v.as_bool())
    .unwrap_or(false);

  let disable_sticky_corners = doc
    .get("general")
    .and_then(|g| g.get("disable_sticky_corners"))
    .and_then(|v| v.as_bool())
    .unwrap_or(false);

  let homes_map = crate::custom::homes::load_homes_file();
  let mut window_homes: Vec<serde_json::Value> = homes_map
    .iter()
    .map(|(key, h)| {
      let mut parts = key.splitn(3, '|');
      let process = parts.next().unwrap_or("");
      let _class = parts.next().unwrap_or("");
      let title = parts.next().unwrap_or("*");
      serde_json::json!({
        "key": key,
        "process": process,
        "title": if title == "*" { "" } else { title },
        "monitor_id": h.monitor_id,
        "workspace_name": h.workspace_name,
        "is_zone": h.is_zone,
        "layer_id": h.layer_id,
        "x": h.x,
        "y": h.y,
        "w": h.w,
        "h": h.h,
      })
    })
    .collect();
  window_homes.sort_by(|a, b| {
    a.get("key")
      .and_then(|v| v.as_str())
      .unwrap_or("")
      .cmp(b.get("key").and_then(|v| v.as_str()).unwrap_or(""))
  });

  let excluded_apps = extract_excluded_apps(&doc);
  let manual_only_apps: Vec<String> = doc
    .get("general")
    .and_then(|g| g.get("manual_only_apps"))
    .and_then(|v| v.as_sequence())
    .map(|seq| {
      seq
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
    })
    .unwrap_or_default();

  serde_json::json!({
    "monitors": live_snap.monitors,
    "open_apps": live_snap.open_apps,
    "layers": layers,
    "hidden_taskbar_monitors": hidden_taskbar_monitors,
    "window_homes_enabled": window_homes_enabled,
    "layer0_tiling_enabled": layer0_tiling_enabled,
    "disable_sticky_corners": disable_sticky_corners,
    "excluded_apps": excluded_apps,
    "manual_only_apps": manual_only_apps,
    "window_homes": window_homes,
    "hotkeys": hotkeys,
    "stock_hotkeys": stock_hotkeys,
    "presets": preset_summaries,
  })
  .to_string()
}

fn is_ignore_rule(rule: &serde_yaml::Value) -> bool {
  rule
    .get("commands")
    .and_then(|v| v.as_sequence())
    .is_some_and(|cmds| {
      cmds.len() == 1 && cmds[0].as_str().is_some_and(|s| s.trim() == "ignore")
    })
}

fn simple_excluded_process(entry: &serde_yaml::Value) -> Option<String> {
  let map = entry.as_mapping()?;
  if map.len() != 1 {
    return None;
  }
  let wp = map.get(&serde_yaml::Value::String("window_process".to_string()))?;
  let wp_map = wp.as_mapping()?;
  if wp_map.len() != 1 {
    return None;
  }
  wp_map
    .get(&serde_yaml::Value::String("equals".to_string()))
    .and_then(|v| v.as_str())
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

fn extract_excluded_apps(doc: &serde_yaml::Value) -> Vec<String> {
  let mut apps: Vec<String> = Vec::new();
  if let Some(rules) = doc.get("window_rules").and_then(|v| v.as_sequence()) {
    for rule in rules {
      if !is_ignore_rule(rule) {
        continue;
      }
      if let Some(matches) = rule.get("match").and_then(|v| v.as_sequence()) {
        for m in matches {
          if let Some(proc_name) = simple_excluded_process(m) {
            if !apps.iter().any(|a| a.eq_ignore_ascii_case(&proc_name)) {
              apps.push(proc_name);
            }
          }
        }
      }
    }
  }
  apps
}

fn save_to_config(
  config_path: &PathBuf,
  payload: &SettingsPayload,
) -> Result<(), String> {
  let yaml_str = fs::read_to_string(config_path).map_err(|e| e.to_string())?;
  let mut doc: serde_yaml::Value =
    serde_yaml::from_str(&yaml_str).map_err(|e| e.to_string())?;

  let root = doc
    .as_mapping_mut()
    .ok_or_else(|| "Config root must be a YAML mapping.".to_string())?;

  // 1. Update `general.layers` and `general.hidden_taskbar_monitors` only.
  let gen_key = serde_yaml::Value::String("general".to_string());
  if !root.contains_key(&gen_key) {
    root.insert(gen_key.clone(), serde_yaml::Value::Mapping(Default::default()));
  }
  if let Some(general) = root.get_mut(&gen_key).and_then(|v| v.as_mapping_mut())
  {
    let layers_val =
      serde_yaml::to_value(&payload.layers).map_err(|e| e.to_string())?;
    general.insert(
      serde_yaml::Value::String("layers".to_string()),
      layers_val,
    );
    let tb_val = serde_yaml::to_value(&payload.hidden_taskbar_monitors)
      .map_err(|e| e.to_string())?;
    general.insert(
      serde_yaml::Value::String("hidden_taskbar_monitors".to_string()),
      tb_val,
    );
    if let Some(enabled) = payload.window_homes_enabled {
      general.insert(
        serde_yaml::Value::String("window_homes_enabled".to_string()),
        serde_yaml::Value::Bool(enabled),
      );
    }
    if let Some(enabled) = payload.layer0_tiling_enabled {
      general.insert(
        serde_yaml::Value::String("layer0_tiling_enabled".to_string()),
        serde_yaml::Value::Bool(enabled),
      );
    }
    if let Some(disabled) = payload.disable_sticky_corners {
      general.insert(
        serde_yaml::Value::String("disable_sticky_corners".to_string()),
        serde_yaml::Value::Bool(disabled),
      );
      #[cfg(target_os = "windows")]
      if let Err(err) =
        wm_platform::set_mouse_corner_clip(if disabled { 0 } else { 6 })
      {
        warn!("Failed to update MouseCornerClipLength: {err}");
      }
    }
    if let Some(apps) = &payload.manual_only_apps {
      let mut clean: Vec<serde_yaml::Value> = Vec::new();
      let mut seen: Vec<String> = Vec::new();
      for app in apps {
        let t = app.trim().strip_suffix(".exe").unwrap_or(app.trim());
        if !t.is_empty() && !seen.iter().any(|a| a.eq_ignore_ascii_case(t)) {
          seen.push(t.to_string());
          clean.push(serde_yaml::Value::String(t.to_string()));
        }
      }
      general.insert(
        serde_yaml::Value::String("manual_only_apps".to_string()),
        serde_yaml::Value::Sequence(clean),
      );
    }
  }

  // 2. Update managed hotkeys in place while preserving ALL stock GlazeWM
  //    bindings, duplicate aliases (e.g. `alt+f` alongside `alt+shift+f`),
  //    custom commands, and `binding_modes`.
  let mut new_kbs = Vec::new();
  if let Some(existing) = root
    .get(&serde_yaml::Value::String("keybindings".to_string()))
    .and_then(|v| v.as_sequence())
  {
    for kb in existing {
      let cmds = kb.get("commands").and_then(|c| c.as_sequence());
      let is_single_cmd = cmds.is_some_and(|s| s.len() == 1);
      let cmd = if is_single_cmd {
        cmds.and_then(|s| s.first()).and_then(|v| v.as_str()).unwrap_or("")
      } else {
        ""
      };
      let first_bind = kb
        .get("bindings")
        .and_then(|b| b.as_sequence())
        .and_then(|s| s.first())
        .and_then(|v| v.as_str())
        .unwrap_or("");

      let replaced_by_ui = is_single_cmd
        && payload.hotkeys.iter().any(|hk| {
          hk.command == cmd
            && hk
              .original_binding
              .as_deref()
              .is_some_and(|orig| orig.eq_ignore_ascii_case(first_bind))
        });

      if !replaced_by_ui {
        new_kbs.push(kb.clone());
      }
    }
  }

  for hk in &payload.hotkeys {
    let binding = hk.binding.trim().to_ascii_lowercase();
    if hk.enabled && !binding.is_empty() {
      let mut m = serde_yaml::Mapping::new();
      m.insert(
        serde_yaml::Value::String("commands".to_string()),
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(
          hk.command.clone(),
        )]),
      );
      m.insert(
        serde_yaml::Value::String("bindings".to_string()),
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(binding)]),
      );
      new_kbs.push(serde_yaml::Value::Mapping(m));
    }
  }

  root.insert(
    serde_yaml::Value::String("keybindings".to_string()),
    serde_yaml::Value::Sequence(new_kbs),
  );

  // 3. Update simple `window_process.equals` ignore rules while preserving all
  //    complex/regex window rules untouched.
  if let Some(apps) = &payload.excluded_apps {
    let rules_key = serde_yaml::Value::String("window_rules".to_string());
    let mut new_rules = Vec::new();

    let mut clean_apps: Vec<String> = Vec::new();
    for app in apps {
      let trimmed = app.trim().strip_suffix(".exe").unwrap_or(app.trim());
      if !trimmed.is_empty()
        && !clean_apps.iter().any(|a| a.eq_ignore_ascii_case(trimmed))
      {
        clean_apps.push(trimmed.to_string());
      }
    }

    if !clean_apps.is_empty() {
      let match_seq: Vec<serde_yaml::Value> = clean_apps
        .into_iter()
        .map(|app| {
          let mut eq = serde_yaml::Mapping::new();
          eq.insert(
            serde_yaml::Value::String("equals".to_string()),
            serde_yaml::Value::String(app),
          );
          let mut wp = serde_yaml::Mapping::new();
          wp.insert(
            serde_yaml::Value::String("window_process".to_string()),
            serde_yaml::Value::Mapping(eq),
          );
          serde_yaml::Value::Mapping(wp)
        })
        .collect();
      let mut ignore_rule = serde_yaml::Mapping::new();
      ignore_rule.insert(
        serde_yaml::Value::String("commands".to_string()),
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(
          "ignore".to_string(),
        )]),
      );
      ignore_rule.insert(
        serde_yaml::Value::String("match".to_string()),
        serde_yaml::Value::Sequence(match_seq),
      );
      new_rules.push(serde_yaml::Value::Mapping(ignore_rule));
    }

    if let Some(existing_rules) = root.get(&rules_key).and_then(|v| v.as_sequence()) {
      for rule in existing_rules {
        if !is_ignore_rule(rule) {
          new_rules.push(rule.clone());
          continue;
        }
        let Some(matches) = rule.get("match").and_then(|v| v.as_sequence()) else {
          new_rules.push(rule.clone());
          continue;
        };
        let remaining: Vec<serde_yaml::Value> = matches
          .iter()
          .filter(|m| simple_excluded_process(m).is_none())
          .cloned()
          .collect();
        if !remaining.is_empty() {
          let mut cloned = rule.clone();
          if let Some(map) = cloned.as_mapping_mut() {
            map.insert(
              serde_yaml::Value::String("match".to_string()),
              serde_yaml::Value::Sequence(remaining),
            );
          }
          new_rules.push(cloned);
        }
      }
    }

    root.insert(rules_key, serde_yaml::Value::Sequence(new_rules));
  }

  let out = serde_yaml::to_string(&doc).map_err(|e| e.to_string())?;
  let tmp = config_path.with_extension("yaml.tmp");
  fs::write(&tmp, &out).map_err(|e| e.to_string())?;
  fs::rename(&tmp, config_path).map_err(|e| e.to_string())?;
  Ok(())
}

const SETTINGS_HTML: &str = include_str!("settings_ui.html");

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn validates_allowed_hosts() {
    assert!(is_allowed_host("127.0.0.1:6124", 6124));
    assert!(is_allowed_host("localhost:6124", 6124));
    assert!(is_allowed_host("LOCALHOST:6124", 6124));
    assert!(!is_allowed_host("evil.com", 6124));
    assert!(!is_allowed_host("127.0.0.1:9999", 6124));
    assert!(!is_allowed_host("127.0.0.1.evil.com:6124", 6124));
  }

  #[test]
  fn validates_allowed_origins_and_referers() {
    assert!(is_allowed_origin("http://127.0.0.1:6124", 6124));
    assert!(is_allowed_origin("http://localhost:6124/", 6124));
    assert!(!is_allowed_origin("https://evil.com", 6124));
    assert!(!is_allowed_origin("http://127.0.0.1:6124.evil.com", 6124));

    assert!(is_allowed_referer("http://127.0.0.1:6124/", 6124));
    assert!(is_allowed_referer("http://localhost:6124/settings", 6124));
    assert!(!is_allowed_referer("http://127.0.0.1:6124.evil.com/", 6124));
    assert!(!is_allowed_referer("https://evil.com/", 6124));
  }

  #[test]
  fn header_lookup_is_case_insensitive() {
    let raw = "POST /api/save HTTP/1.1\r\nHost: 127.0.0.1:6124\r\nx-powerwm-token: abc-123";
    assert_eq!(header_value(raw, "host"), Some("127.0.0.1:6124"));
    assert_eq!(header_value(raw, "X-PowerWM-Token"), Some("abc-123"));
    assert_eq!(header_value(raw, "origin"), None);
  }

  #[test]
  fn constant_time_eq_checks_exact_match() {
    assert!(constant_time_eq(b"secret", b"secret"));
    assert!(!constant_time_eq(b"secret", b"secreT"));
    assert!(!constant_time_eq(b"secret", b"short"));
  }
}
