use std::{
  fs,
  io::{Read, Write},
  net::{TcpListener, TcpStream},
  path::PathBuf,
  sync::{Arc, RwLock},
  thread,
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

  thread::spawn(move || {
    for stream in listener.incoming().flatten() {
      let cfg = config_path.clone();
      let live_ref = Arc::clone(&live_clone);
      let tx = cmd_tx.clone();
      let token = Arc::clone(&csrf_token);
      thread::spawn(move || {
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

  serde_json::json!({
    "monitors": live_snap.monitors,
    "layers": layers,
    "hidden_taskbar_monitors": hidden_taskbar_monitors,
    "window_homes_enabled": window_homes_enabled,
    "layer0_tiling_enabled": layer0_tiling_enabled,
    "window_homes": window_homes,
    "hotkeys": hotkeys,
    "stock_hotkeys": stock_hotkeys,
    "presets": preset_summaries,
  })
  .to_string()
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

  let out = serde_yaml::to_string(&doc).map_err(|e| e.to_string())?;
  let tmp = config_path.with_extension("yaml.tmp");
  fs::write(&tmp, &out).map_err(|e| e.to_string())?;
  fs::rename(&tmp, config_path).map_err(|e| e.to_string())?;
  Ok(())
}

const SETTINGS_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>PowerWM Settings</title>
<link rel="icon" type="image/svg+xml" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 100'%3E%3Cpath d='M16 7 H44 A3 3 0 0 1 47 10 V36 A3 3 0 0 1 44 39 H10 A3 3 0 0 1 7 36 V16 A9 9 0 0 1 16 7 Z' fill='%238dbcff'/%3E%3Cpath d='M56 7 H84 A9 9 0 0 1 93 16 V55 A3 3 0 0 1 90 58 H56 A3 3 0 0 1 53 55 V10 A3 3 0 0 1 56 7 Z' fill='%23ffc864'/%3E%3Cpath d='M10 45 H44 A3 3 0 0 1 47 48 V90 A3 3 0 0 1 44 93 H16 A9 9 0 0 1 7 84 V48 A3 3 0 0 1 10 45 Z' fill='%234ee0a8'/%3E%3Cpath d='M56 64 H90 A3 3 0 0 1 93 67 V84 A9 9 0 0 1 84 93 H56 A3 3 0 0 1 53 90 V67 A3 3 0 0 1 56 64 Z' fill='%23be78ff'/%3E%3C/svg%3E" />
<style>
  :root {
    --bg: #0b0e14;
    --surface: #121722;
    --surface-2: #181f2d;
    --surface-3: #20293b;
    --border: #253046;
    --border-hi: #3a4c6e;
    --text: #edf2f9;
    --muted: #8a97ad;
    --accent: #6aa9ff;
    --ok: #4ee0a8;
    --danger: #ff6b7a;
    --warn: #ffc864;
  }
  * { box-sizing: border-box; font-family: 'Segoe UI', system-ui, -apple-system, sans-serif; }
  body { margin: 0; background: var(--bg); color: var(--text); min-height: 100vh; display: flex; flex-direction: column; }

  header {
    padding: 14px 24px; border-bottom: 1px solid var(--border);
    display: flex; align-items: center; justify-content: space-between; gap: 16px;
    background: rgba(18, 23, 34, 0.92); backdrop-filter: blur(14px);
    position: sticky; top: 0; z-index: 50;
  }
  .brand { display: flex; align-items: center; gap: 12px; }
  .brand-mark {
    width: 30px; height: 30px; position: relative; flex-shrink: 0;
  }
  .brand-mark i { position: absolute; display: block; }
  .brand-mark .bm0 { left: 0; top: 0; width: 13px; height: 10px; background: #8dbcff; border-radius: 5px 2px 2px 2px; }
  .brand-mark .bm1 { left: 16px; top: 0; width: 13px; height: 17px; background: #ffc864; border-radius: 2px 5px 2px 2px; }
  .brand-mark .bm2 { left: 0; top: 13px; width: 13px; height: 17px; background: #4ee0a8; border-radius: 2px 2px 2px 5px; }
  .brand-mark .bm3 { left: 16px; top: 20px; width: 13px; height: 10px; background: #be78ff; border-radius: 2px 2px 5px 2px; }
  header h1 { font-size: 15px; margin: 0; font-weight: 650; }
  header .sub { font-size: 11.5px; color: var(--muted); }
  .header-right { display: flex; align-items: center; gap: 10px; }
  .port-pill {
    font-family: Consolas, monospace; font-size: 11px; color: var(--muted);
    background: var(--surface-2); border: 1px solid var(--border);
    padding: 5px 10px; border-radius: 999px;
  }
  .save-btn {
    background: var(--accent); color: #07101c; border: none; border-radius: 8px;
    padding: 8px 18px; font-weight: 650; font-size: 13px; cursor: pointer;
    transition: transform .08s, filter .12s;
  }
  .save-btn:hover { filter: brightness(1.08); }
  .save-btn:active { transform: scale(0.97); }
  .save-btn.dirty { box-shadow: 0 0 0 3px rgba(106,169,255,0.28); }

  nav {
    display: flex; gap: 6px; padding: 10px 24px; border-bottom: 1px solid var(--border);
    background: var(--surface);
  }
  nav button {
    background: transparent; color: var(--muted); border: 1px solid transparent;
    padding: 7px 14px; border-radius: 8px; cursor: pointer; font-size: 13px; font-weight: 500;
  }
  nav button:hover { color: var(--text); background: var(--surface-2); }
  nav button.active { background: var(--surface-3); color: var(--text); border-color: var(--border-hi); }

  main { padding: 20px 24px 48px; max-width: 1180px; width: 100%; margin: 0 auto; flex: 1; }
  .section-title { font-size: 13px; font-weight: 650; text-transform: uppercase; letter-spacing: 0.6px; color: var(--muted); margin: 0 0 10px; }
  .card { background: var(--surface); border: 1px solid var(--border); border-radius: 14px; padding: 18px; margin-bottom: 16px; }
  .row { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
  .hidden { display: none !important; }

  /* FancyZones-style Monitor Cards (true aspect ratio) */
  .mon-grid { display: flex; gap: 14px; justify-content: center; align-items: center; flex-wrap: wrap; margin-bottom: 18px; padding: 6px 0; }
  .mon-card {
    background: var(--surface); border: 2px solid var(--border); border-radius: 12px;
    padding: 10px 12px; text-align: center; cursor: pointer;
    display: flex; flex-direction: column; align-items: center; justify-content: center;
    transition: border-color .15s, background .15s, transform .1s;
    overflow: hidden;
  }
  .mon-card:hover { border-color: var(--border-hi); background: var(--surface-2); transform: translateY(-1px); }
  .mon-card.active { border-color: var(--accent); background: rgba(106,169,255,0.10); }
  .mon-card .m-num { font-size: 24px; font-weight: 700; line-height: 1.05; color: var(--text); }
  .mon-card.active .m-num { color: var(--accent); }
  .mon-card .m-kind { font-size: 11px; font-weight: 600; margin-top: 3px; color: var(--text); white-space: nowrap; }
  .mon-card .m-res { font-size: 10.5px; color: var(--muted); margin-top: 1px; white-space: nowrap; }
  .mon-card .m-id { font-size: 9.5px; color: var(--muted); font-family: Consolas, monospace; opacity: 0.8; margin-top: 2px; }

  /* Layer Pills */
  .layer-bar { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .layer-pill {
    display: flex; align-items: center; gap: 8px; padding: 8px 14px; border-radius: 9px;
    border: 1px solid var(--border); background: var(--surface-2); color: var(--muted);
    cursor: pointer; font-size: 12.5px; font-weight: 600; transition: all .12s;
  }
  .layer-pill:hover { border-color: var(--border-hi); color: var(--text); }
  .layer-pill.active { color: var(--text); background: var(--surface-3); border-color: var(--pill-c, var(--accent)); box-shadow: inset 0 0 0 1px var(--pill-c, var(--accent)); }
  .dot { width: 9px; height: 9px; border-radius: 50%; background: var(--pill-c, var(--accent)); }
  .layer-opts { display: flex; gap: 16px; align-items: center; flex-wrap: wrap; margin-left: auto; font-size: 12.5px; }
  .layer-opts label { display: flex; align-items: center; gap: 7px; cursor: pointer; }

  /* Template Thumbnail Gallery */
  .tpl-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(126px, 1fr)); gap: 10px; margin-bottom: 16px; }
  .tpl-card {
    background: var(--surface-2); border: 1.5px solid var(--border); border-radius: 10px;
    padding: 9px; cursor: pointer; transition: border-color .12s, transform .08s, background .12s;
  }
  .tpl-card:hover { border-color: var(--accent); background: var(--surface-3); transform: translateY(-1px); }
  .tpl-card .tpl-name { font-size: 11.5px; font-weight: 600; color: var(--text); margin-bottom: 7px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .tpl-thumb { position: relative; width: 100%; height: 54px; background: #0c1018; border-radius: 5px; overflow: hidden; border: 1px solid #222d40; }
  .tpl-thumb i { position: absolute; border-radius: 3px; background: rgba(106,169,255,0.28); border: 1px solid rgba(106,169,255,0.75); }

  /* Toolbar */
  .toolbar { display: flex; gap: 7px; flex-wrap: wrap; align-items: center; margin-bottom: 12px; }
  .tool-btn {
    background: var(--surface-2); color: var(--text); border: 1px solid var(--border);
    border-radius: 8px; padding: 6px 11px; cursor: pointer; font-size: 12px; font-weight: 500;
    transition: border-color .12s, background .12s;
  }
  .tool-btn:hover { border-color: var(--accent); background: var(--surface-3); }
  .tool-btn:disabled { opacity: 0.38; cursor: not-allowed; }
  .tool-btn.primary { background: rgba(106,169,255,0.16); border-color: rgba(106,169,255,0.55); color: #9fc7ff; font-weight: 600; }
  .tool-btn.danger { border-color: rgba(255,107,122,0.45); color: var(--danger); }
  .grid-seg { display: inline-flex; background: var(--surface-2); border: 1px solid var(--border); border-radius: 8px; overflow: hidden; }
  .grid-seg button {
    background: transparent; border: none; color: var(--muted); padding: 6px 9px;
    font-size: 11.5px; font-family: Consolas, monospace; cursor: pointer;
  }
  .grid-seg button:hover { color: var(--text); }
  .grid-seg button.active { background: var(--accent); color: #07101c; font-weight: 700; }

  /* FancyZones Fraction Canvas */
  .canvas-stage {
    position: relative; display: flex; justify-content: center; align-items: center;
    padding: 20px; background: #080b10; border: 1px solid var(--border);
    border-radius: 14px; min-height: 290px;
  }
  .fz-canvas {
    position: relative; background: #0f141e; border: 2px solid #2c3b55;
    border-radius: 10px; user-select: none; touch-action: none; overflow: visible;
    box-shadow: 0 18px 42px rgba(0,0,0,0.45);
  }
  .fz-canvas.disabled { opacity: 0.4; }
  .fz-grid-layer { position: absolute; inset: 0; pointer-events: none; overflow: hidden; border-radius: 8px; }
  .fz-guide-v { position: absolute; top: 0; bottom: 0; width: 1px; background: repeating-linear-gradient(to bottom, rgba(255,255,255,0.14) 0 4px, transparent 4px 8px); }
  .fz-guide-h { position: absolute; left: 0; right: 0; height: 1px; background: repeating-linear-gradient(to right, rgba(255,255,255,0.14) 0 4px, transparent 4px 8px); }
  .fz-snap-line-v { position: absolute; top: -6px; bottom: -6px; width: 2px; background: #fff; opacity: 0.8; pointer-events: none; z-index: 40; box-shadow: 0 0 8px rgba(255,255,255,0.8); }
  .fz-snap-line-h { position: absolute; left: -6px; right: -6px; height: 2px; background: #fff; opacity: 0.8; pointer-events: none; z-index: 40; box-shadow: 0 0 8px rgba(255,255,255,0.8); }

  /* Free-floating FancyZones Box */
  .fz-zone {
    position: absolute; border-radius: 8px; border: 2px solid;
    display: flex; flex-direction: column; align-items: center; justify-content: center;
    cursor: move; backdrop-filter: blur(2px);
    transition: box-shadow .1s;
  }
  .fz-zone.selected {
    z-index: 20;
    box-shadow: 0 0 0 2px rgba(255,255,255,0.85), 0 10px 26px rgba(0,0,0,0.45);
  }
  .fz-zone .z-num { font-size: 28px; font-weight: 700; line-height: 1; color: #fff; text-shadow: 0 2px 8px rgba(0,0,0,0.65); pointer-events: none; }
  .fz-zone .z-frac {
    font-family: Consolas, monospace; font-size: 11.5px; font-weight: 600;
    color: rgba(255,255,255,0.92); background: rgba(0,0,0,0.38);
    padding: 2px 7px; border-radius: 999px; margin-top: 6px; pointer-events: none;
  }
  .fz-close {
    position: absolute; top: 6px; right: 6px; width: 22px; height: 22px;
    border-radius: 6px; border: 1px solid rgba(255,255,255,0.22);
    background: rgba(10,13,20,0.65); color: rgba(255,255,255,0.9);
    font-size: 14px; line-height: 1; display: flex; align-items: center; justify-content: center;
    cursor: pointer; z-index: 25;
  }
  .fz-close:hover { background: var(--danger); border-color: var(--danger); color: #fff; }

  /* 8-direction resize handles on every zone */
  .rz { position: absolute; z-index: 22; }
  .rz-n { top: -5px; left: 10px; right: 10px; height: 10px; cursor: ns-resize; }
  .rz-s { bottom: -5px; left: 10px; right: 10px; height: 10px; cursor: ns-resize; }
  .rz-w { left: -5px; top: 10px; bottom: 10px; width: 10px; cursor: ew-resize; }
  .rz-e { right: -5px; top: 10px; bottom: 10px; width: 10px; cursor: ew-resize; }
  .rz-nw { top: -6px; left: -6px; width: 13px; height: 13px; cursor: nwse-resize; }
  .rz-ne { top: -6px; right: -6px; width: 13px; height: 13px; cursor: nesw-resize; }
  .rz-sw { bottom: -6px; left: -6px; width: 13px; height: 13px; cursor: nesw-resize; }
  .rz-se { bottom: -6px; right: -6px; width: 13px; height: 13px; cursor: nwse-resize; }
  .fz-zone.selected .rz-nw::after,
  .fz-zone.selected .rz-ne::after,
  .fz-zone.selected .rz-sw::after,
  .fz-zone.selected .rz-se::after {
    content: ''; position: absolute; inset: 3px; border-radius: 50%;
    background: #fff; box-shadow: 0 0 4px rgba(0,0,0,0.6);
  }

  /* Selected Zone Fraction Inspector */
  .inspector {
    margin-top: 14px; background: var(--surface-2); border: 1px solid var(--border);
    border-radius: 12px; padding: 14px;
    display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 12px; align-items: end;
  }
  .field label { display: block; font-size: 11px; color: var(--muted); font-weight: 650; text-transform: uppercase; letter-spacing: 0.4px; margin-bottom: 5px; }
  .field select, .field input {
    width: 100%; background: var(--surface); color: var(--text);
    border: 1px solid var(--border); border-radius: 7px; padding: 6px 8px;
    font-family: Consolas, monospace; font-size: 12.5px;
  }
  .split-bar { display: flex; gap: 6px; flex-wrap: wrap; align-items: center; margin-top: 10px; }
  .split-bar span { font-size: 11.5px; color: var(--muted); font-weight: 600; margin-right: 4px; }
  .hint { font-size: 11.5px; color: var(--muted); margin-top: 10px; }

  /* Context menu */
  .ctx-menu {
    position: fixed; z-index: 200; background: #161c28; border: 1px solid var(--border-hi);
    border-radius: 10px; padding: 6px; box-shadow: 0 12px 30px rgba(0,0,0,0.55); min-width: 195px; display: none;
  }
  .ctx-menu.show { display: block; }
  .ctx-menu button {
    width: 100%; text-align: left; background: transparent; color: var(--text);
    border: none; padding: 7px 10px; border-radius: 6px; font-size: 12.5px; cursor: pointer;
  }
  .ctx-menu button:hover { background: var(--surface-3); }
  .ctx-menu button.danger { color: var(--danger); }
  .ctx-menu .sep { height: 1px; background: var(--border); margin: 4px 6px; }

  /* Other tabs */
  .list-row { display: flex; align-items: center; justify-content: space-between; padding: 11px 14px; border: 1px solid var(--border); background: var(--surface-2); border-radius: 10px; margin-bottom: 8px; gap: 12px; }
  .list-row label { display: flex; align-items: center; gap: 10px; cursor: pointer; font-size: 13px; }
  .hk-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(360px, 1fr)); gap: 8px; }
  .hk-card { display: flex; align-items: center; justify-content: space-between; padding: 9px 12px; border: 1px solid var(--border); background: var(--surface-2); border-radius: 9px; gap: 10px; }
  .hk-card .hk-lbl { font-size: 12.5px; display: flex; align-items: center; gap: 8px; cursor: pointer; }
  .hk-card .hk-cmd { font-size: 11px; color: var(--muted); font-family: Consolas, monospace; margin-top: 2px; }
  .hk-badges { display: flex; gap: 4px; flex-wrap: wrap; justify-content: flex-end; }
  .kbd-tag { background: #0d121b; color: var(--accent); border: 1px solid var(--border); border-radius: 6px; padding: 3px 8px; font-family: Consolas, monospace; font-size: 11.5px; }
  .hk-group-title { font-size: 11.5px; text-transform: uppercase; letter-spacing: 0.6px; color: var(--muted); margin: 18px 0 8px; font-weight: 700; }
  .hk-group-title:first-child { margin-top: 0; }
  .kbd-btn { background: #0d121b; color: var(--accent); border: 1px solid var(--border); border-radius: 7px; padding: 5px 10px; font-family: Consolas, monospace; font-size: 12px; cursor: pointer; min-width: 140px; text-align: center; }
  .kbd-btn.rec { border-color: var(--ok); color: var(--ok); }
  .rm-btn { background: transparent; color: var(--danger); border: 1px solid rgba(255,107,122,0.35); border-radius: 7px; padding: 5px 10px; cursor: pointer; font-size: 12px; }
  input[type="text"], input[type="number"] { background: var(--surface); color: var(--text); border: 1px solid var(--border); border-radius: 8px; padding: 7px 10px; font-size: 12.5px; }

  .toast { position: fixed; bottom: 20px; right: 24px; background: var(--ok); color: #051612; font-weight: 650; padding: 10px 18px; border-radius: 9px; font-size: 13px; opacity: 0; transform: translateY(8px); transition: all .18s; pointer-events: none; z-index: 300; }
  .toast.show { opacity: 1; transform: translateY(0); }
</style>
</head>
<body>
<header>
  <div class="brand">
    <div class="brand-mark"><i class="bm0"></i><i class="bm1"></i><i class="bm2"></i><i class="bm3"></i></div>
    <div>
      <h1>PowerWM Settings</h1>
      <div class="sub">Fraction-based FancyZones editor &bull; saves live to config.yaml</div>
    </div>
  </div>
  <div class="header-right">
    <span class="port-pill" id="portPill">127.0.0.1:6124</span>
    <button class="save-btn" id="saveBtn">Save &amp; Apply</button>
  </div>
</header>

<nav>
  <button data-tab="layers" class="active">Zones &amp; Layers</button>
  <button data-tab="taskbar">Taskbar</button>
  <button data-tab="hotkeys">Hotkeys</button>
  <button data-tab="presets">Presets &amp; Homes</button>
</nav>

<main>
  <section id="tab-layers">
    <div class="mon-grid" id="monPicker"></div>

    <div class="card">
      <div class="layer-bar">
        <div class="row" id="layerPicker">
          <button class="layer-pill" data-layer="default" style="--pill-c:#8dbcff"><span class="dot"></span>Layer 0 · Default</button>
          <button class="layer-pill active" data-layer="alt" style="--pill-c:#4ee0a8"><span class="dot"></span>Layer 1 · Alt</button>
          <button class="layer-pill" data-layer="shift" style="--pill-c:#ffc864"><span class="dot"></span>Layer 2 · Shift</button>
          <button class="layer-pill" data-layer="ctrl" style="--pill-c:#be78ff"><span class="dot"></span>Layer 3 · Ctrl</button>
        </div>
        <div class="layer-opts">
          <label id="l0TilingWrap" class="hidden" title="When off (default), plain drags behave like normal Windows (free-floating) and windows only snap when holding Alt/Shift/Ctrl"><input type="checkbox" id="l0TilingChk" />Enable Layer 0 tiling</label>
          <label><input type="checkbox" id="layerEnabled" /><span id="layerEnabledLbl">Enabled</span></label>
          <label title="When dropping/moving into an occupied zone, swap with the window you left (unchecked = allow overlap)"><input type="checkbox" id="layerSwapOccupied" />Auto-swap occupied</label>
          <label>Color <input type="color" id="layerColor" /></label>
        </div>
      </div>
    </div>

    <div class="card">
      <div class="section-title">Templates (Fraction Layouts)</div>
      <div class="tpl-grid" id="tplGrid"></div>

      <div class="toolbar">
        <button class="tool-btn primary" id="addZoneBtn">+ Add Zone</button>
        <button class="tool-btn" id="dupZoneBtn">Duplicate</button>
        <button class="tool-btn" id="rotateBtn">↻ Rotate</button>
        <button class="tool-btn" id="snapAllBtn">Snap All to Grid</button>
        <button class="tool-btn danger" id="clearAllBtn">Clear All</button>
        <button class="tool-btn" id="undoBtn" disabled>Undo</button>
        <span style="flex:1;"></span>
        <span style="font-size:11.5px;color:var(--muted);font-weight:600;">Fraction Grid:</span>
        <div class="grid-seg" id="gridSeg">
          <button data-g="2">1/2</button>
          <button data-g="3">1/3</button>
          <button data-g="4" class="active">1/4</button>
          <button data-g="6">1/6</button>
          <button data-g="8">1/8</button>
          <button data-g="12">1/12</button>
        </div>
      </div>

      <div class="canvas-stage">
        <div class="fz-canvas" id="fzCanvas"></div>
      </div>

      <div class="inspector" id="zoneInspector"></div>
      <div class="split-bar" id="splitBar"></div>
      <div class="hint">Drag any zone to move it &bull; drag any edge or corner to resize (can overlap freely!) &bull; click <b>&times;</b> to remove &bull; hold <b>Shift</b> while dragging for freehand. Right-click a zone to split it.</div>
    </div>
  </section>

  <section id="tab-taskbar" class="hidden">
    <div class="card">
      <div class="section-title">Per-Monitor Taskbar Visibility</div>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;">Hiding a monitor's taskbar automatically reclaims its height for windows and restores it when PowerWM exits. Saved by stable monitor hardware ID.</p>
      <div id="taskbarList"></div>
    </div>
  </section>

  <section id="tab-hotkeys" class="hidden">
    <div class="card">
      <div class="section-title">Hotkeys</div>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;">Editable PowerWM hotkeys are shown at the top. Any extra/custom bindings in <code>config.yaml</code> are preserved untouched when you save.</p>
      <div id="hotkeyList"></div>
    </div>
  </section>

  <section id="tab-presets" class="hidden">
    <div class="card">
      <div class="section-title">Window Homes</div>
      <div class="row" style="justify-content:space-between;margin-bottom:12px;">
        <label style="display:flex;align-items:center;gap:9px;cursor:pointer;font-size:13px;">
          <input type="checkbox" id="homesEnabledChk" />
          <span>Enable Window Homes <span style="color:var(--muted);font-size:12px;">(auto-restore saved zone/spot when an app opens)</span></span>
        </label>
        <button class="tool-btn danger" id="clearHomesBtn">Reset All Homes</button>
      </div>
      <div id="homesList"></div>
    </div>

    <div class="card">
      <div class="section-title">Layout Presets</div>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;">Save your current multi-monitor arrangement and recall it anytime (<b>Ctrl + Alt + 1..3</b>).</p>
      <div class="row" style="margin-bottom:14px;">
        <input type="text" id="presetNameInput" placeholder="Preset name (e.g. 1, 2, work)" style="min-width:240px;" />
        <button class="save-btn" id="savePresetBtn">Save Current Layout</button>
      </div>
      <div id="presetList"></div>
    </div>
  </section>
</main>

<div class="ctx-menu" id="ctxMenu"></div>
<div class="toast" id="toast">Saved &amp; applied!</div>

<script>
const CSRF_TOKEN = '__POWERWM_CSRF_TOKEN__';
function apiPost(url, bodyObj) {
  return fetch(url, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'X-PowerWM-Token': CSRF_TOKEN,
    },
    body: JSON.stringify(bodyObj || {}),
  });
}

let appState = null;
let selectedMon = null;
let selectedLayer = 'alt';
let selectedZoneIdx = 0;
let gridDiv = 4;
let undoStack = [];
let dirty = false;

const LAYER_COLORS = { default: '#8dbcff', alt: '#4ee0a8', shift: '#ffc864', ctrl: '#be78ff' };

// Common fractions for labels and dropdown pickers
const FRAC_OPTS = [
  ['0', 0], ['1/12', 1/12], ['1/8', 1/8], ['1/6', 1/6], ['1/4', 1/4],
  ['1/3', 1/3], ['3/8', 3/8], ['5/12', 5/12], ['1/2', 1/2], ['7/12', 7/12],
  ['5/8', 5/8], ['2/3', 2/3], ['3/4', 3/4], ['5/6', 5/6], ['7/8', 7/8],
  ['11/12', 11/12], ['1', 1],
];

function shortName(n) { return (n || '').replace(/^\\\\\.\\/, ''); }
function monStableId(m) { return (m && (m.hardware_id || shortName(m.name))) || ''; }
function monMatchesKey(key, m) {
  if (!m) return false;
  const k = String(key || '').toLowerCase();
  if (!k) return false;
  if (m.device_path && k === m.device_path.toLowerCase()) return true;
  if (m.hardware_id && k === m.hardware_id.toLowerCase()) return true;
  if (k === shortName(m.name).toLowerCase() || k === (m.name || '').toLowerCase()) return true;
  return k === String(m.index);
}
function currentMonObj() {
  return appState.monitors.find(m => monStableId(m) === selectedMon || m.name === selectedMon)
    || appState.monitors[0] || { width: 1920, height: 1080, work_width: 1920, work_height: 1080 };
}
function monKind(m) {
  const ratio = m.width / Math.max(1, m.height);
  if (m.height > m.width) return 'Vertical';
  if (ratio > 2.0) return 'Ultrawide';
  if (m.width >= 3840) return '4K Display';
  return 'Display';
}
function r4(v) { return Math.round(Math.max(0, Math.min(1, v)) * 10000) / 10000; }
function cloneZones(zs) { return zs.map(z => ({ x: r4(z.x), y: r4(z.y), w: r4(z.w), h: r4(z.h) })); }

function markDirty() {
  dirty = true;
  document.getElementById('saveBtn').classList.add('dirty');
}
function clearDirty() {
  dirty = false;
  document.getElementById('saveBtn').classList.remove('dirty');
}

function gcd(a, b) { while (b) { [a, b] = [b, a % b]; } return a; }
function fmtFrac(v) {
  const val = Math.max(0, Math.min(1, v));
  if (val < 0.008) return '0';
  if (val > 0.992) return '1';
  for (const d of [2, 3, 4, 5, 6, 8, 12]) {
    const n = Math.round(val * d);
    if (Math.abs(val - n / d) < 0.012) {
      const g = gcd(n, d);
      const sn = n / g, sd = d / g;
      return sd === 1 ? String(sn) : `${sn}/${sd}`;
    }
  }
  return `${Math.round(val * 100)}%`;
}
function zoneDimLabel(z, mon) {
  const mw = Math.max(1, mon.work_width || mon.width);
  const mh = Math.max(1, mon.work_height || mon.height);
  const aspect = (z.w * mw) / Math.max(1, z.h * mh);
  if (z.w < 0.98 && Math.abs(z.x + z.w / 2 - 0.5) < 0.02 && Math.abs(aspect - 16 / 9) < 0.04) {
    return '16:9';
  }
  return `${fmtFrac(z.w)} × ${fmtFrac(z.h)}`;
}

function getTemplates(mon) {
  const mw = Math.max(1, mon.work_width || mon.width);
  const mh = Math.max(1, mon.work_height || mon.height);
  const w169 = Math.min(1, ((mh * 16) / 9) / mw);
  return [
    { name: 'Full (1/1)', zones: [{ x: 0, y: 0, w: 1, h: 1 }] },
    { name: '2 Columns', zones: [{ x: 0, y: 0, w: 0.5, h: 1 }, { x: 0.5, y: 0, w: 0.5, h: 1 }] },
    { name: '3 Columns', zones: [0,1,2].map(i => ({ x: i/3, y: 0, w: 1/3, h: 1 })) },
    { name: '2 Rows', zones: [{ x: 0, y: 0, w: 1, h: 0.5 }, { x: 0, y: 0.5, w: 1, h: 0.5 }] },
    { name: '3 Rows', zones: [0,1,2].map(i => ({ x: 0, y: i/3, w: 1, h: 1/3 })) },
    { name: '2/3 | 1/3', zones: [{ x: 0, y: 0, w: 2/3, h: 1 }, { x: 2/3, y: 0, w: 1/3, h: 1 }] },
    { name: '3/4 | 1/4', zones: [{ x: 0, y: 0, w: 0.75, h: 1 }, { x: 0.75, y: 0, w: 0.25, h: 1 }] },
    { name: '1 + 2 Right', zones: [{ x: 0, y: 0, w: 0.5, h: 1 }, { x: 0.5, y: 0, w: 0.5, h: 0.5 }, { x: 0.5, y: 0.5, w: 0.5, h: 0.5 }] },
    { name: '2×2 Grid', zones: [{ x: 0, y: 0, w: 0.5, h: 0.5 }, { x: 0.5, y: 0, w: 0.5, h: 0.5 }, { x: 0, y: 0.5, w: 0.5, h: 0.5 }, { x: 0.5, y: 0.5, w: 0.5, h: 0.5 }] },
    { name: 'Priority', zones: [{ x: 0, y: 0, w: 0.25, h: 1 }, { x: 0.25, y: 0, w: 0.5, h: 1 }, { x: 0.75, y: 0, w: 0.25, h: 1 }] },
    { name: 'Center 16:9', zones: [{ x: (1 - w169) / 2, y: 0, w: w169, h: 1 }] },
    { name: 'Overlap Stack', zones: [{ x: 0.08, y: 0.08, w: 0.58, h: 0.67 }, { x: 0.34, y: 0.25, w: 0.58, h: 0.67 }] },
  ];
}

function ensureMonCfg(monKey) {
  const monObj = appState.monitors.find(m => monStableId(m) === monKey || m.name === monKey);
  const stableId = monObj ? monStableId(monObj) : shortName(monKey);
  let cfg = appState.layers.find(l => monObj ? monMatchesKey(l.monitor, monObj) : (String(l.monitor).toLowerCase() === stableId.toLowerCase()));
  if (!cfg) {
    cfg = {
      monitor: stableId,
      default: { enabled: false, color: '#8dbcff', top: 'off', middle: 'off', bottom: 'off', zones: [{ x: 0, y: 0, w: 1, h: 1 }], swap_occupied: false },
      alt: { enabled: false, color: '#4ee0a8', top: 'off', middle: 'off', bottom: 'off', zones: [{ x: 0, y: 0, w: 0.5, h: 1 }, { x: 0.5, y: 0, w: 0.5, h: 1 }], swap_occupied: false },
      shift: { enabled: false, color: '#ffc864', top: 'off', middle: 'off', bottom: 'off', zones: [{ x: 0, y: 0, w: 1, h: 1 }], swap_occupied: false },
      ctrl: { enabled: false, color: '#be78ff', top: 'off', middle: 'off', bottom: 'off', zones: [{ x: 0, y: 0, w: 1, h: 1 }], swap_occupied: false },
    };
    appState.layers.push(cfg);
  }
  if (!cfg.default) {
    cfg.default = { enabled: false, color: '#8dbcff', top: 'off', middle: 'off', bottom: 'off', zones: [{ x: 0, y: 0, w: 1, h: 1 }], swap_occupied: false };
  }
  return cfg;
}
function curLayerCfg() {
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  if (!Array.isArray(lc.zones)) lc.zones = [];
  if (lc.zones.length === 0) selectedZoneIdx = -1;
  else if (selectedZoneIdx < 0 || selectedZoneIdx >= lc.zones.length) selectedZoneIdx = 0;
  return lc;
}
function pushUndo(lc) {
  undoStack.push(cloneZones(lc.zones));
  if (undoStack.length > 50) undoStack.shift();
  document.getElementById('undoBtn').disabled = undoStack.length === 0;
}

function renderMonitors() {
  const el = document.getElementById('monPicker');
  el.innerHTML = '';
  for (const m of appState.monitors) {
    const id = monStableId(m);
    const aspect = m.width / Math.max(1, m.height);
    // Size each card to the monitor's true aspect ratio, clamped so both
    // tall portrait and ultra-wide monitors stay legible and balanced.
    let w, h;
    if (aspect >= 1) {
      h = 108;
      w = Math.round(h * aspect);
      if (w > 270) { w = 270; h = Math.round(w / aspect); }
    } else {
      h = 166;
      w = Math.round(h * aspect);
      if (w < 96) w = 96;
    }
    const card = document.createElement('div');
    card.className = 'mon-card' + (selectedMon === id ? ' active' : '');
    card.style.width = w + 'px';
    card.style.height = h + 'px';
    card.innerHTML = `
      <div class="m-num">${m.index}</div>
      <div class="m-kind">${monKind(m)}${m.is_primary ? ' ★' : ''}</div>
      <div class="m-res">${m.width} × ${m.height}</div>
      <div class="m-id">${m.hardware_id || shortName(m.name)}</div>
    `;
    card.onclick = () => {
      selectedMon = id; undoStack = []; selectedZoneIdx = 0;
      document.getElementById('undoBtn').disabled = true;
      renderMonitors(); renderTemplates(); renderEditor();
    };
    el.appendChild(card);
  }
}

function renderTemplates() {
  const grid = document.getElementById('tplGrid');
  grid.innerHTML = '';
  const mon = currentMonObj();
  const lc = curLayerCfg();
  const color = lc.color || LAYER_COLORS[selectedLayer];
  getTemplates(mon).forEach(tpl => {
    const card = document.createElement('div');
    card.className = 'tpl-card';
    const thumb = document.createElement('div');
    thumb.className = 'tpl-thumb';
    tpl.zones.forEach(z => {
      const i = document.createElement('i');
      i.style.left = (z.x * 100 + 1.5) + '%';
      i.style.top = (z.y * 100 + 2.5) + '%';
      i.style.width = Math.max(4, z.w * 100 - 3) + '%';
      i.style.height = Math.max(6, z.h * 100 - 5) + '%';
      i.style.background = color + '40';
      i.style.borderColor = color;
      thumb.appendChild(i);
    });
    const name = document.createElement('div');
    name.className = 'tpl-name';
    name.textContent = tpl.name;
    card.appendChild(name);
    card.appendChild(thumb);
    card.onclick = () => {
      pushUndo(lc);
      lc.zones = cloneZones(tpl.zones);
      selectedZoneIdx = 0;
      markDirty();
      renderCanvas(); renderInspector();
    };
    grid.appendChild(card);
  });
}

function snapValue(v, freehand, extraPoints) {
  if (freehand) return Math.round(v * 200) / 200;
  let best = v, bestDist = 0.024;
  // Always snap strongly to edges (0, 1) and current fraction grid lines
  const targets = [0, 1];
  for (let i = 1; i < gridDiv; i++) targets.push(i / gridDiv);
  if (extraPoints) targets.push(...extraPoints);
  for (const t of targets) {
    const d = Math.abs(v - t);
    if (d < bestDist) { best = t; bestDist = d; }
  }
  return best;
}

function renderCanvas() {
  const canvas = document.getElementById('fzCanvas');
  const mon = currentMonObj();
  const lc = curLayerCfg();
  const color = lc.color || LAYER_COLORS[selectedLayer];

  document.getElementById('layerEnabled').checked = !!lc.enabled;
  document.getElementById('layerSwapOccupied').checked = !!lc.swap_occupied;
  document.getElementById('layerColor').value = color;
  const l0Wrap = document.getElementById('l0TilingWrap');
  const l0Chk = document.getElementById('l0TilingChk');
  l0Wrap.classList.toggle('hidden', selectedLayer !== 'default');
  l0Chk.checked = !!appState.layer0_tiling_enabled;
  l0Chk.onchange = () => { appState.layer0_tiling_enabled = l0Chk.checked; markDirty(); };
  document.getElementById('layerEnabledLbl').textContent =
    selectedLayer === 'default' ? 'Custom zones' : 'Enabled';

  canvas.innerHTML = '';
  canvas.className = 'fz-canvas' + (lc.enabled ? '' : ' disabled');

  const maxW = 860, maxH = 420;
  const mw = Math.max(1, mon.work_width || mon.width);
  const mh = Math.max(1, mon.work_height || mon.height);
  const aspect = mw / mh;
  let cw = maxW, ch = Math.round(cw / aspect);
  if (ch > maxH) { ch = maxH; cw = Math.round(ch * aspect); }
  cw = Math.max(200, cw); ch = Math.max(170, ch);
  canvas.style.width = cw + 'px';
  canvas.style.height = ch + 'px';

  // Fraction guide lines
  const gridLayer = document.createElement('div');
  gridLayer.className = 'fz-grid-layer';
  for (let i = 1; i < gridDiv; i++) {
    const pct = (i / gridDiv) * 100;
    const gv = document.createElement('div');
    gv.className = 'fz-guide-v'; gv.style.left = pct + '%';
    const gh = document.createElement('div');
    gh.className = 'fz-guide-h'; gh.style.top = pct + '%';
    gridLayer.appendChild(gv);
    gridLayer.appendChild(gh);
  }
  canvas.appendChild(gridLayer);

  if (lc.zones.length === 0) {
    const empty = document.createElement('div');
    empty.style.cssText = 'position:absolute;inset:0;display:flex;flex-direction:column;align-items:center;justify-content:center;color:var(--muted);font-size:13px;gap:8px;pointer-events:none;padding:16px;text-align:center;';
    empty.innerHTML = '<div style="font-size:22px;opacity:.5;">&#9634;</div><div>Empty canvas — click <b>+ Add Zone</b> or pick a template above.</div>';
    canvas.appendChild(empty);
  }

  lc.zones.forEach((z, idx) => {
    const el = document.createElement('div');
    el.className = 'fz-zone' + (idx === selectedZoneIdx ? ' selected' : '');
    el.dataset.idx = idx;
    el.style.left = (z.x * cw) + 'px';
    el.style.top = (z.y * ch) + 'px';
    el.style.width = Math.max(24, z.w * cw) + 'px';
    el.style.height = Math.max(24, z.h * ch) + 'px';
    el.style.background = color + (idx === selectedZoneIdx ? '46' : '2a');
    el.style.borderColor = color;
    el.innerHTML = `
      <div class="z-num">${idx + 1}</div>
      <div class="z-frac">${zoneDimLabel(z, mon)}</div>
      <button class="fz-close" title="Delete Zone ${idx + 1}">&times;</button>
      <div class="rz rz-n" data-dir="n"></div>
      <div class="rz rz-s" data-dir="s"></div>
      <div class="rz rz-w" data-dir="w"></div>
      <div class="rz rz-e" data-dir="e"></div>
      <div class="rz rz-nw" data-dir="nw"></div>
      <div class="rz rz-ne" data-dir="ne"></div>
      <div class="rz rz-sw" data-dir="sw"></div>
      <div class="rz rz-se" data-dir="se"></div>
    `;

    el.querySelector('.fz-close').onpointerdown = (e) => e.stopPropagation();
    el.querySelector('.fz-close').onclick = (e) => {
      e.stopPropagation();
      pushUndo(lc);
      lc.zones.splice(idx, 1);
      selectedZoneIdx = lc.zones.length === 0 ? -1 : Math.max(0, Math.min(selectedZoneIdx, lc.zones.length - 1));
      markDirty();
      renderCanvas(); renderInspector();
    };

    el.oncontextmenu = (e) => {
      e.preventDefault(); e.stopPropagation();
      selectedZoneIdx = idx;
      renderCanvas(); renderInspector();
      showCtxMenu(e.clientX, e.clientY);
    };

    // Move entire zone by dragging its body
    el.onpointerdown = (e) => {
      if (e.button !== 0) return;
      hideCtxMenu();
      const dir = e.target.dataset ? e.target.dataset.dir : null;
      e.preventDefault(); e.stopPropagation();
      selectedZoneIdx = idx;
      canvas.querySelectorAll('.fz-zone').forEach((n, i) => n.classList.toggle('selected', i === idx));
      renderInspector();
      startZoneDrag(e, idx, dir, cw, ch, el, mon);
    };

    canvas.appendChild(el);
  });
}

function clearSnapLines() {
  document.querySelectorAll('.fz-snap-line-v, .fz-snap-line-h').forEach(el => el.remove());
}
function showSnapLine(axis, normPos) {
  const canvas = document.getElementById('fzCanvas');
  const line = document.createElement('div');
  if (axis === 'x') { line.className = 'fz-snap-line-v'; line.style.left = (normPos * 100) + '%'; }
  else { line.className = 'fz-snap-line-h'; line.style.top = (normPos * 100) + '%'; }
  canvas.appendChild(line);
}

function startZoneDrag(e, idx, dir, cw, ch, el, mon) {
  const lc = curLayerCfg();
  const z = lc.zones[idx];
  const orig = { x: z.x, y: z.y, w: z.w, h: z.h };
  const startX = e.clientX, startY = e.clientY;
  const minS = 0.05;
  let moved = false;

  // Other zones' edges act as extra snap magnets
  const otherX = [], otherY = [];
  lc.zones.forEach((oz, i) => {
    if (i === idx) return;
    otherX.push(oz.x, oz.x + oz.w);
    otherY.push(oz.y, oz.y + oz.h);
  });

  if (el.setPointerCapture) { try { el.setPointerCapture(e.pointerId); } catch (_) {} }

  const onMove = (ev) => {
    const dx = (ev.clientX - startX) / cw;
    const dy = (ev.clientY - startY) / ch;
    if (!moved && Math.abs(ev.clientX - startX) + Math.abs(ev.clientY - startY) > 2) {
      moved = true;
      pushUndo(lc);
    }
    if (!moved) return;

    clearSnapLines();
    const free = ev.shiftKey;

    if (!dir) {
      // Move whole zone
      let nx = orig.x + dx;
      let ny = orig.y + dy;
      const sx = snapValue(nx, free, otherX);
      const sxe = snapValue(nx + orig.w, free, otherX) - orig.w;
      if (Math.abs(sx - nx) <= Math.abs(sxe - nx) && sx !== nx) { nx = sx; showSnapLine('x', sx); }
      else if (sxe !== nx) { nx = sxe; showSnapLine('x', sxe + orig.w); }

      const sy = snapValue(ny, free, otherY);
      const sye = snapValue(ny + orig.h, free, otherY) - orig.h;
      if (Math.abs(sy - ny) <= Math.abs(sye - ny) && sy !== ny) { ny = sy; showSnapLine('y', sy); }
      else if (sye !== ny) { ny = sye; showSnapLine('y', sye + orig.h); }

      z.x = r4(Math.max(0, Math.min(1 - orig.w, nx)));
      z.y = r4(Math.max(0, Math.min(1 - orig.h, ny)));
    } else {
      // Resize from any edge or corner (0..1 full freedom, supports overlapping!)
      let l = orig.x, r = orig.x + orig.w, t = orig.y, b = orig.y + orig.h;
      if (dir.includes('w')) {
        let nl = snapValue(orig.x + dx, free, otherX);
        nl = Math.max(0, Math.min(r - minS, nl));
        if (nl !== orig.x + dx) showSnapLine('x', nl);
        l = nl;
      }
      if (dir.includes('e')) {
        let nr = snapValue(orig.x + orig.w + dx, free, otherX);
        nr = Math.max(l + minS, Math.min(1, nr));
        if (nr !== orig.x + orig.w + dx) showSnapLine('x', nr);
        r = nr;
      }
      if (dir.includes('n')) {
        let nt = snapValue(orig.y + dy, free, otherY);
        nt = Math.max(0, Math.min(b - minS, nt));
        if (nt !== orig.y + dy) showSnapLine('y', nt);
        t = nt;
      }
      if (dir.includes('s')) {
        let nb = snapValue(orig.y + orig.h + dy, free, otherY);
        nb = Math.max(t + minS, Math.min(1, nb));
        if (nb !== orig.y + orig.h + dy) showSnapLine('y', nb);
        b = nb;
      }
      z.x = r4(l); z.y = r4(t); z.w = r4(r - l); z.h = r4(b - t);
    }

    el.style.left = (z.x * cw) + 'px';
    el.style.top = (z.y * ch) + 'px';
    el.style.width = Math.max(24, z.w * cw) + 'px';
    el.style.height = Math.max(24, z.h * ch) + 'px';
    el.querySelector('.z-frac').textContent = zoneDimLabel(z, mon);
    renderInspector();
    markDirty();
  };

  const onUp = () => {
    clearSnapLines();
    window.removeEventListener('pointermove', onMove);
    window.removeEventListener('pointerup', onUp);
  };
  window.addEventListener('pointermove', onMove);
  window.addEventListener('pointerup', onUp);
}

function makeFracSelect(id, curVal, onChange) {
  const sel = document.createElement('select');
  sel.id = id;
  let matched = false;
  FRAC_OPTS.forEach(([lbl, val]) => {
    const opt = document.createElement('option');
    opt.value = val;
    opt.textContent = lbl;
    if (Math.abs(curVal - val) < 0.008) { opt.selected = true; matched = true; }
    sel.appendChild(opt);
  });
  if (!matched) {
    const opt = document.createElement('option');
    opt.value = curVal;
    opt.textContent = `${Math.round(curVal * 100)}% (custom)`;
    opt.selected = true;
    sel.appendChild(opt);
  }
  sel.onchange = () => onChange(Number(sel.value));
  return sel;
}

function renderInspector() {
  const el = document.getElementById('zoneInspector');
  const sb = document.getElementById('splitBar');
  const lc = curLayerCfg();
  const z = lc.zones[selectedZoneIdx];
  el.innerHTML = '';
  const hasZone = !!z;
  ['dupZoneBtn','rotateBtn','snapAllBtn','clearAllBtn'].forEach(id => {
    const b = document.getElementById(id);
    if (b) b.disabled = id === 'dupZoneBtn' ? !hasZone : lc.zones.length === 0;
  });
  if (!z) {
    el.innerHTML = '<div style="grid-column:1/-1;font-size:12.5px;color:var(--muted);text-align:center;padding:4px 0;">No zones yet. Click <b>+ Add Zone</b> to start from scratch or choose a template above.</div>';
    sb.innerHTML = '';
    return;
  }

  const mkField = (label, key) => {
    const f = document.createElement('div');
    f.className = 'field';
    const lbl = document.createElement('label');
    lbl.textContent = `Zone ${selectedZoneIdx + 1} · ${label}`;
    f.appendChild(lbl);
    f.appendChild(makeFracSelect('fz_' + key, z[key], (val) => {
      pushUndo(lc);
      z[key] = r4(val);
      if (z.x + z.w > 1) { if (key === 'x') z.w = r4(Math.max(0.05, 1 - z.x)); else z.x = r4(Math.max(0, 1 - z.w)); }
      if (z.y + z.h > 1) { if (key === 'y') z.h = r4(Math.max(0.05, 1 - z.y)); else z.y = r4(Math.max(0, 1 - z.h)); }
      markDirty(); renderCanvas(); renderInspector();
    }));
    return f;
  };
  el.appendChild(mkField('Left (X)', 'x'));
  el.appendChild(mkField('Top (Y)', 'y'));
  el.appendChild(mkField('Width', 'w'));
  el.appendChild(mkField('Height', 'h'));

  sb.innerHTML = `
    <span>Quick Split Zone ${selectedZoneIdx + 1}:</span>
    <button class="tool-btn" data-sp="x:1,1">↔ 1/2 | 1/2</button>
    <button class="tool-btn" data-sp="x:2,1">↔ 2/3 | 1/3</button>
    <button class="tool-btn" data-sp="x:1,2">↔ 1/3 | 2/3</button>
    <button class="tool-btn" data-sp="x:3,1">↔ 3/4 | 1/4</button>
    <button class="tool-btn" data-sp="x:1,1,1">↔ Thirds</button>
    <button class="tool-btn" data-sp="y:1,1">↕ 1/2 | 1/2</button>
    <button class="tool-btn" data-sp="y:2,1">↕ 2/3 | 1/3</button>
    <button class="tool-btn" data-sp="y:1,2">↕ 1/3 | 2/3</button>
    <button class="tool-btn" data-sp="y:1,1,1">↕ Thirds</button>
  `;
  sb.querySelectorAll('[data-sp]').forEach(btn => {
    btn.onclick = () => {
      const [axis, rs] = btn.dataset.sp.split(':');
      splitZone(axis, rs.split(',').map(Number));
    };
  });
}

function splitZone(axis, ratios) {
  const lc = curLayerCfg();
  const z = lc.zones[selectedZoneIdx];
  if (!z) return;
  pushUndo(lc);
  const sum = ratios.reduce((a, b) => a + b, 0);
  let cursor = axis === 'x' ? z.x : z.y;
  const total = axis === 'x' ? z.w : z.h;
  const created = ratios.map((r, i) => {
    const len = i === ratios.length - 1 ? (axis === 'x' ? z.x + z.w : z.y + z.h) - cursor : (total * r) / sum;
    const nz = axis === 'x'
      ? { x: r4(cursor), y: r4(z.y), w: r4(len), h: r4(z.h) }
      : { x: r4(z.x), y: r4(cursor), w: r4(z.w), h: r4(len) };
    cursor += len;
    return nz;
  });
  lc.zones.splice(selectedZoneIdx, 1, ...created);
  markDirty(); renderCanvas(); renderInspector();
}

function showCtxMenu(px, py) {
  const m = document.getElementById('ctxMenu');
  m.innerHTML = `
    <button data-a="x:1,1">Split Left / Right (1/2)</button>
    <button data-a="x:2,1">Split Left / Right (2/3 | 1/3)</button>
    <button data-a="x:1,1,1">Split into 3 Columns</button>
    <div class="sep"></div>
    <button data-a="y:1,1">Split Top / Bottom (1/2)</button>
    <button data-a="y:2,1">Split Top / Bottom (2/3 | 1/3)</button>
    <button data-a="y:1,1,1">Split into 3 Rows</button>
    <div class="sep"></div>
    <button data-a="del" class="danger">Delete Zone</button>
  `;
  m.style.left = Math.min(px, window.innerWidth - 210) + 'px';
  m.style.top = Math.min(py, window.innerHeight - 250) + 'px';
  m.classList.add('show');
  m.querySelectorAll('button').forEach(b => {
    b.onclick = () => {
      hideCtxMenu();
      const a = b.dataset.a;
      if (a === 'del') {
        const lc = curLayerCfg();
        if (lc.zones.length === 0) return;
        pushUndo(lc);
        lc.zones.splice(selectedZoneIdx, 1);
        selectedZoneIdx = lc.zones.length === 0 ? -1 : Math.max(0, Math.min(selectedZoneIdx, lc.zones.length - 1));
        markDirty(); renderCanvas(); renderInspector();
      } else {
        const [axis, rs] = a.split(':');
        splitZone(axis, rs.split(',').map(Number));
      }
    };
  });
}
function hideCtxMenu() { document.getElementById('ctxMenu').classList.remove('show'); }
window.addEventListener('click', hideCtxMenu);

function renderEditor() {
  renderCanvas();
  renderInspector();
}

function renderTaskbar() {
  const list = document.getElementById('taskbarList');
  list.innerHTML = '';
  for (const m of appState.monitors) {
    const id = monStableId(m);
    const hidden = (appState.hidden_taskbar_monitors || []).some(x => monMatchesKey(x, m));
    const row = document.createElement('div');
    row.className = 'list-row';
    const lbl = document.createElement('label');
    const cb = document.createElement('input');
    cb.type = 'checkbox'; cb.checked = !hidden;
    cb.onchange = () => {
      appState.hidden_taskbar_monitors = (appState.hidden_taskbar_monitors || []).filter(x => !monMatchesKey(x, m));
      if (!cb.checked) appState.hidden_taskbar_monitors.push(id);
      markDirty();
    };
    lbl.appendChild(cb);
    lbl.appendChild(document.createTextNode(`Show taskbar on Screen ${m.index} — ${monKind(m)} (${m.width}×${m.height}) [${m.hardware_id || shortName(m.name)}]`));
    row.appendChild(lbl);
    list.appendChild(row);
  }
}

function groupManagedLabel(hk) {
  if (hk.command.includes('--layer tiling')) return 'Layer 0 — Default / Tiling (Win + Arrows)';
  if (hk.command.includes('--layer alt')) return 'Layer 1 — Alt Zones (Win + Alt + Arrows)';
  if (hk.command.includes('--layer shift')) return 'Layer 2 — Shift Zones (Win + Shift + Arrows)';
  if (hk.command.includes('--layer ctrl')) return 'Layer 3 — Ctrl Zones (Win + Ctrl + Arrows)';
  return 'PowerWM Quick Actions';
}

function renderHotkeys() {
  const list = document.getElementById('hotkeyList');
  list.innerHTML = '';
  const groups = new Map();
  for (const hk of appState.hotkeys) {
    const g = groupManagedLabel(hk);
    if (!groups.has(g)) groups.set(g, []);
    groups.get(g).push(hk);
  }
  for (const [title, items] of groups) {
    const h = document.createElement('div'); h.className = 'hk-group-title'; h.textContent = title;
    list.appendChild(h);
    const grid = document.createElement('div'); grid.className = 'hk-grid';
    for (const hk of items) {
      const row = document.createElement('div'); row.className = 'hk-card';
      const lbl = document.createElement('label'); lbl.className = 'hk-lbl';
      const cb = document.createElement('input'); cb.type = 'checkbox'; cb.checked = hk.enabled;
      cb.onchange = () => { hk.enabled = cb.checked; markDirty(); };
      lbl.appendChild(cb);
      lbl.appendChild(document.createTextNode(hk.label.replace(/^Layer \d \([^)]+\) — /, '')));
      const btn = document.createElement('button'); btn.className = 'kbd-btn'; btn.textContent = hk.binding;
      btn.onclick = () => {
        btn.textContent = 'Press keys...'; btn.classList.add('rec');
        const handler = (e) => {
          e.preventDefault();
          if (['Control','Shift','Alt','Meta'].includes(e.key)) return;
          const parts = [];
          if (e.metaKey) parts.push('lwin');
          if (e.ctrlKey) parts.push('ctrl');
          if (e.altKey) parts.push('alt');
          if (e.shiftKey) parts.push('shift');
          let k = e.key.toLowerCase();
          if (k.startsWith('arrow')) k = k.replace('arrow','');
          parts.push(k);
          hk.binding = parts.join('+');
          btn.textContent = hk.binding; btn.classList.remove('rec');
          markDirty();
          window.removeEventListener('keydown', handler, true);
        };
        window.addEventListener('keydown', handler, true);
      };
      row.appendChild(lbl); row.appendChild(btn);
      grid.appendChild(row);
    }
    list.appendChild(grid);
  }

  const extras = appState.stock_hotkeys || [];
  if (extras.length > 0) {
    const h = document.createElement('div'); h.className = 'hk-group-title'; h.textContent = 'Other / Custom Bindings (Read-Only, Preserved)';
    list.appendChild(h);
    const grid = document.createElement('div'); grid.className = 'hk-grid';
    for (const sk of extras) {
      const card = document.createElement('div'); card.className = 'hk-card';
      const cmdDiv = document.createElement('div'); cmdDiv.className = 'hk-cmd'; cmdDiv.textContent = sk.command;
      const badges = document.createElement('div'); badges.className = 'hk-badges';
      for (const b of sk.bindings) {
        const tag = document.createElement('span'); tag.className = 'kbd-tag'; tag.textContent = b;
        badges.appendChild(tag);
      }
      card.appendChild(cmdDiv); card.appendChild(badges);
      grid.appendChild(card);
    }
    list.appendChild(grid);
  }
}

function layerBadgeText(isZone, layerId) {
  if (!isZone) return 'Floating';
  if (layerId === 0) return 'Layer 0 · Default';
  if (layerId === 1) return 'Layer 1 · Alt';
  if (layerId === 2) return 'Layer 2 · Shift';
  if (layerId === 3) return 'Layer 3 · Ctrl';
  return 'Zone';
}

function renderHomes() {
  const chk = document.getElementById('homesEnabledChk');
  chk.checked = appState.window_homes_enabled !== false;
  chk.onchange = () => {
    appState.window_homes_enabled = chk.checked;
    markDirty();
  };

  const list = document.getElementById('homesList');
  list.innerHTML = '';
  const items = appState.window_homes || [];
  document.getElementById('clearHomesBtn').disabled = items.length === 0;

  if (items.length === 0) {
    list.innerHTML = '<div style="font-size:12.5px;color:var(--muted);padding:6px 0;">No saved window homes yet. Drag any window into a layer zone to remember it.</div>';
    return;
  }

  for (const h of items) {
    const row = document.createElement('div');
    row.className = 'list-row';
    const info = document.createElement('div');
    const titlePart = h.title ? ` <span style="color:var(--muted);font-size:12px;">— ${h.title.slice(0, 60)}${h.title.length > 60 ? '…' : ''}</span>` : '';
    const badge = layerBadgeText(h.is_zone, h.layer_id);
    const monTag = h.monitor_id || '?';
    info.innerHTML = `<strong>${h.process}</strong>${titlePart}<div class="hk-cmd">${badge} &bull; ${monTag} &bull; ${h.w}×${h.h} at (${h.x}, ${h.y})</div>`;
    const rm = document.createElement('button');
    rm.className = 'rm-btn';
    rm.textContent = 'Remove';
    rm.onclick = async () => {
      await apiPost('/api/home/delete', { key: h.key });
      showToast(`Removed home for ${h.process}`, true);
      setTimeout(async () => { await refreshState(); renderHomes(); }, 250);
    };
    row.appendChild(info);
    row.appendChild(rm);
    list.appendChild(row);
  }
}

function renderPresets() {
  const list = document.getElementById('presetList');
  list.innerHTML = '';
  const items = appState.presets || [];
  if (items.length === 0) {
    list.innerHTML = '<div style="font-size:12.5px;color:var(--muted);padding:6px 0;">No presets saved yet. Arrange your windows and click Save Current Layout above.</div>';
    return;
  }
  for (const p of items) {
    const row = document.createElement('div'); row.className = 'list-row';
    const info = document.createElement('div');
    info.innerHTML = `<strong>${p.name}</strong> <span style="color:var(--muted);font-size:12px;">(${p.count} windows: ${(p.apps || []).slice(0, 6).join(', ')})</span><div class="hk-cmd">apply-preset --name ${p.name}</div>`;
    const btns = document.createElement('div'); btns.className = 'row';
    const applyBtn = document.createElement('button'); applyBtn.className = 'tool-btn primary'; applyBtn.textContent = 'Apply';
    applyBtn.onclick = async () => {
      await apiPost('/api/preset/apply', { name: p.name });
      showToast(`Applied preset "${p.name}"`, true);
    };
    const delBtn = document.createElement('button'); delBtn.className = 'rm-btn'; delBtn.textContent = 'Delete';
    delBtn.onclick = async () => {
      await apiPost('/api/preset/delete', { name: p.name });
      await refreshState(); renderPresets();
    };
    btns.appendChild(applyBtn); btns.appendChild(delBtn);
    row.appendChild(info); row.appendChild(btns);
    list.appendChild(row);
  }
}

function showToast(text, ok) {
  const t = document.getElementById('toast');
  t.textContent = text;
  t.style.background = ok ? 'var(--ok)' : 'var(--danger)';
  t.style.color = ok ? '#051612' : '#fff';
  t.classList.add('show');
  setTimeout(() => t.classList.remove('show'), 2200);
}

async function refreshState() {
  const res = await fetch('/api/state');
  appState = await res.json();
}

// Wire controls
document.querySelectorAll('nav button').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('nav button').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    const t = btn.dataset.tab;
    ['layers','taskbar','hotkeys','presets'].forEach(id => {
      document.getElementById('tab-' + id).classList.toggle('hidden', id !== t);
    });
  };
});

document.querySelectorAll('#layerPicker button').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('#layerPicker button').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    selectedLayer = btn.dataset.layer;
    undoStack = []; selectedZoneIdx = 0;
    document.getElementById('undoBtn').disabled = true;
    renderTemplates(); renderEditor();
  };
});

document.querySelectorAll('#gridSeg button').forEach(btn => {
  btn.onclick = () => {
    document.querySelectorAll('#gridSeg button').forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    gridDiv = Number(btn.dataset.g);
    renderCanvas();
  };
});

document.getElementById('addZoneBtn').onclick = () => {
  const lc = curLayerCfg();
  pushUndo(lc);
  const off = (lc.zones.length % 5) * 0.04;
  lc.zones.push({ x: r4(0.2 + off), y: r4(0.2 + off), w: 0.5, h: 0.5 });
  selectedZoneIdx = lc.zones.length - 1;
  markDirty(); renderCanvas(); renderInspector();
};

document.getElementById('dupZoneBtn').onclick = () => {
  const lc = curLayerCfg();
  const z = lc.zones[selectedZoneIdx];
  if (!z) return;
  pushUndo(lc);
  lc.zones.push({ x: r4(Math.min(1 - z.w, z.x + 0.05)), y: r4(Math.min(1 - z.h, z.y + 0.05)), w: z.w, h: z.h });
  selectedZoneIdx = lc.zones.length - 1;
  markDirty(); renderCanvas(); renderInspector();
};

document.getElementById('rotateBtn').onclick = () => {
  const lc = curLayerCfg();
  pushUndo(lc);
  lc.zones = lc.zones.map(z => ({ x: r4(z.y), y: r4(z.x), w: r4(z.h), h: r4(z.w) }));
  markDirty(); renderCanvas(); renderInspector();
};

document.getElementById('snapAllBtn').onclick = () => {
  const lc = curLayerCfg();
  pushUndo(lc);
  lc.zones = lc.zones.map(z => {
    const l = Math.round(z.x * gridDiv) / gridDiv;
    const t = Math.round(z.y * gridDiv) / gridDiv;
    const r = Math.min(1, Math.max(l + 1/gridDiv, Math.round((z.x + z.w) * gridDiv) / gridDiv));
    const b = Math.min(1, Math.max(t + 1/gridDiv, Math.round((z.y + z.h) * gridDiv) / gridDiv));
    return { x: r4(l), y: r4(t), w: r4(r - l), h: r4(b - t) };
  });
  markDirty(); renderCanvas(); renderInspector();
};

document.getElementById('clearAllBtn').onclick = () => {
  const lc = curLayerCfg();
  if (lc.zones.length === 0) return;
  pushUndo(lc);
  lc.zones = [];
  selectedZoneIdx = -1;
  markDirty(); renderCanvas(); renderInspector();
};

document.getElementById('undoBtn').onclick = () => {
  if (undoStack.length === 0) return;
  const lc = curLayerCfg();
  lc.zones = undoStack.pop();
  document.getElementById('undoBtn').disabled = undoStack.length === 0;
  selectedZoneIdx = Math.min(selectedZoneIdx, Math.max(0, lc.zones.length - 1));
  markDirty(); renderCanvas(); renderInspector();
};

['layerEnabled','layerSwapOccupied','layerColor'].forEach(id => {
  document.getElementById(id).oninput = () => {
    const lc = curLayerCfg();
    lc.enabled = document.getElementById('layerEnabled').checked;
    lc.swap_occupied = document.getElementById('layerSwapOccupied').checked;
    lc.color = document.getElementById('layerColor').value;
    markDirty(); renderTemplates(); renderCanvas();
  };
});

document.getElementById('clearHomesBtn').onclick = async () => {
  await apiPost('/api/home/clear', {});
  showToast('Cleared all window homes', true);
  setTimeout(async () => { await refreshState(); renderHomes(); }, 250);
};

document.getElementById('savePresetBtn').onclick = async () => {
  const inp = document.getElementById('presetNameInput');
  const name = inp.value.trim();
  if (!name) { showToast('Enter a preset name first', false); return; }
  const res = await apiPost('/api/preset/save', { name });
  const data = await res.json();
  if (data.ok) {
    inp.value = ''; showToast(`Saved preset "${name}"`, true);
    setTimeout(async () => { await refreshState(); renderPresets(); }, 350);
  } else { showToast('Error: ' + data.error, false); }
};

document.getElementById('saveBtn').onclick = async () => {
  const res = await apiPost('/api/save', {
      layers: appState.layers,
      hidden_taskbar_monitors: appState.hidden_taskbar_monitors || [],
      window_homes_enabled: appState.window_homes_enabled !== false,
      layer0_tiling_enabled: !!appState.layer0_tiling_enabled,
      hotkeys: appState.hotkeys,
    });
  const data = await res.json();
  if (data.ok) clearDirty();
  showToast(data.ok ? 'Saved & applied!' : ('Error: ' + data.error), data.ok);
};

async function init() {
  document.getElementById('portPill').textContent = location.host;
  await refreshState();
  if (appState.monitors.length > 0) selectedMon = monStableId(appState.monitors[0]);
  renderMonitors();
  renderTemplates();
  renderEditor();
  renderTaskbar();
  renderHotkeys();
  renderHomes();
  renderPresets();
}
init();
</script>
</body>
</html>
"##;
