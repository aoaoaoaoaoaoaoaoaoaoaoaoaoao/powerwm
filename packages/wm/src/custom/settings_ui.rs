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

/// Starts the lightweight local Settings UI server on `127.0.0.1:0` and
/// returns `(port, live_snapshot_handle)`.
pub fn start_server(
  config_path: PathBuf,
  cmd_tx: mpsc::UnboundedSender<InvokeCommand>,
) -> Option<(u16, Arc<RwLock<UiLiveSnapshot>>)> {
  let listener = match TcpListener::bind("127.0.0.1:0") {
    Ok(l) => l,
    Err(err) => {
      warn!("Failed to start Settings UI server: {err}");
      return None;
    }
  };
  let port = listener.local_addr().ok()?.port();
  let live = Arc::new(RwLock::new(UiLiveSnapshot::default()));
  let live_clone = Arc::clone(&live);

  thread::spawn(move || {
    for stream in listener.incoming().flatten() {
      let cfg = config_path.clone();
      let live_ref = Arc::clone(&live_clone);
      let tx = cmd_tx.clone();
      thread::spawn(move || {
        handle_client(stream, &cfg, &live_ref, &tx);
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

fn handle_client(
  mut stream: TcpStream,
  config_path: &PathBuf,
  live: &Arc<RwLock<UiLiveSnapshot>>,
  cmd_tx: &mpsc::UnboundedSender<InvokeCommand>,
) {
  let mut buf = vec![0u8; 65536];
  let n = match stream.read(&mut buf) {
    Ok(n) if n > 0 => n,
    _ => return,
  };

  let raw = String::from_utf8_lossy(&buf[..n]);
  let mut lines = raw.lines();
  let req_line = lines.next().unwrap_or("");
  let mut parts = req_line.split_whitespace();
  let method = parts.next().unwrap_or("");
  let path = parts.next().unwrap_or("/");

  // Read full Content-Length body if needed.
  let content_length = raw
    .lines()
    .find_map(|l| {
      let lower = l.to_ascii_lowercase();
      lower
        .strip_prefix("content-length:")
        .and_then(|v| v.trim().parse::<usize>().ok())
    })
    .unwrap_or(0);

  let header_end = raw.find("\r\n\r\n").map(|i| i + 4).unwrap_or(n);
  let mut body = buf[header_end.min(n)..n].to_vec();
  while body.len() < content_length {
    let mut chunk = vec![0u8; 4096];
    match stream.read(&mut chunk) {
      Ok(0) | Err(_) => break,
      Ok(m) => body.extend_from_slice(&chunk[..m]),
    }
  }

  match (method, path) {
    ("GET", "/") => {
      respond(&mut stream, "200 OK", "text/html; charset=utf-8", SETTINGS_HTML);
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

  serde_json::json!({
    "monitors": live_snap.monitors,
    "layers": layers,
    "hidden_taskbar_monitors": hidden_taskbar_monitors,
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
<style>
  :root {
    --bg: #0c0f15;
    --panel: #141923;
    --panel-2: #1b2230;
    --border: #263044;
    --text: #e6ecf5;
    --muted: #8b98ae;
    --accent: #8dbcff;
    --ok: #64dcbe;
    --danger: #ff6b7a;
  }
  * { box-sizing: border-box; font-family: 'Segoe UI', system-ui, -apple-system, sans-serif; }
  body { margin: 0; background: var(--bg); color: var(--text); min-height: 100vh; display: flex; flex-direction: column; }
  header { padding: 16px 24px; border-bottom: 1px solid var(--border); display: flex; align-items: center; justify-content: space-between; background: rgba(20,25,35,0.85); backdrop-filter: blur(12px); position: sticky; top: 0; z-index: 10; }
  header h1 { font-size: 16px; margin: 0; font-weight: 600; letter-spacing: 0.2px; }
  header .sub { font-size: 12px; color: var(--muted); }
  .save-btn { background: var(--accent); color: #08101c; border: none; border-radius: 8px; padding: 8px 18px; font-weight: 600; font-size: 13px; cursor: pointer; transition: transform .08s, opacity .15s; }
  .save-btn:hover { opacity: 0.9; }
  .save-btn:active { transform: scale(0.97); }
  nav { display: flex; gap: 6px; padding: 10px 24px; border-bottom: 1px solid var(--border); background: var(--panel); }
  nav button { background: transparent; color: var(--muted); border: 1px solid transparent; padding: 8px 14px; border-radius: 8px; cursor: pointer; font-size: 13px; font-weight: 500; }
  nav button.active { background: var(--panel-2); color: var(--text); border-color: var(--border); }
  main { padding: 20px 24px 40px; max-width: 960px; width: 100%; margin: 0 auto; flex: 1; }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 18px; margin-bottom: 16px; }
  .card h2 { margin: 0 0 12px; font-size: 14px; font-weight: 600; color: var(--text); }
  .row { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; }
  .pill-btn { background: var(--panel-2); color: var(--muted); border: 1px solid var(--border); border-radius: 8px; padding: 7px 14px; cursor: pointer; font-size: 12.5px; }
  .pill-btn.active { color: #09111f; background: var(--accent); border-color: var(--accent); font-weight: 600; }
  .band-grid { display: grid; grid-template-columns: 110px 1fr; gap: 12px; align-items: center; margin-top: 12px; }
  select, input[type="text"], input[type="number"] { background: var(--panel-2); color: var(--text); border: 1px solid var(--border); border-radius: 8px; padding: 6px 9px; font-size: 12.5px; }
  .toolbar { display: flex; gap: 6px; flex-wrap: wrap; align-items: center; margin-top: 14px; padding-bottom: 10px; border-bottom: 1px solid var(--border); }
  .tool-btn { background: var(--panel-2); color: var(--text); border: 1px solid var(--border); border-radius: 7px; padding: 5px 10px; cursor: pointer; font-size: 12px; transition: border-color .12s, background .12s; }
  .tool-btn:hover { border-color: var(--accent); background: #202a3c; }
  .tool-btn:disabled { opacity: 0.4; cursor: not-allowed; }
  .tool-btn.primary { border-color: rgba(141,188,255,0.45); color: var(--accent); }
  .tool-btn.danger { border-color: rgba(255,107,122,0.4); color: var(--danger); }
  .canvas-wrap { margin-top: 14px; display: flex; justify-content: center; align-items: center; padding: 14px; background: #0a0d12; border: 1px solid var(--border); border-radius: 12px; min-height: 220px; }
  .zone-canvas { position: relative; background: #10151e; border: 2px solid #2b3850; border-radius: 10px; overflow: hidden; user-select: none; touch-action: none; }
  .zone-canvas.disabled { opacity: 0.35; }
  .zone-rect { position: absolute; border-radius: 7px; border: 2px solid; display: flex; flex-direction: column; align-items: center; justify-content: center; cursor: pointer; transition: box-shadow .1s; overflow: hidden; }
  .zone-rect.selected { box-shadow: inset 0 0 0 1px rgba(255,255,255,0.55), 0 0 0 2px rgba(255,255,255,0.35); z-index: 3; }
  .zone-rect .z-num { font-size: 11px; font-weight: 700; opacity: 0.7; line-height: 1; }
  .zone-rect .z-lbl { font-size: 12px; font-weight: 600; margin-top: 3px; text-shadow: 0 1px 3px rgba(0,0,0,0.8); text-align: center; padding: 0 4px; }
  .zone-edge { position: absolute; z-index: 6; }
  .zone-edge.ew { width: 10px; top: 0; bottom: 0; cursor: col-resize; transform: translateX(-5px); }
  .zone-edge.ns { height: 10px; left: 0; right: 0; cursor: row-resize; transform: translateY(-5px); }
  .zone-edge:hover::after, .zone-edge.active::after { content: ''; position: absolute; background: rgba(255,255,255,0.85); border-radius: 2px; }
  .zone-edge.ew:hover::after, .zone-edge.ew.active::after { width: 3px; top: 8px; bottom: 8px; left: 3.5px; }
  .zone-edge.ns:hover::after, .zone-edge.ns.active::after { height: 3px; left: 8px; right: 8px; top: 3.5px; }
  .inspector { margin-top: 14px; background: var(--panel-2); border: 1px solid var(--border); border-radius: 10px; padding: 12px 14px; }
  .inspector-row { display: flex; gap: 6px; align-items: center; flex-wrap: wrap; margin-bottom: 8px; }
  .inspector-row:last-child { margin-bottom: 0; }
  .inspector-lbl { font-size: 11.5px; color: var(--muted); min-width: 112px; font-weight: 600; }
  .num-inp { width: 64px; text-align: center; }
  .hint { font-size: 11.5px; color: var(--muted); margin-top: 8px; }
  .ctx-menu { position: fixed; z-index: 100; background: #171d29; border: 1px solid #33415a; border-radius: 10px; padding: 6px; box-shadow: 0 10px 28px rgba(0,0,0,0.55); min-width: 185px; display: none; }
  .ctx-menu.show { display: block; }
  .ctx-menu button { width: 100%; text-align: left; background: transparent; color: var(--text); border: none; padding: 7px 10px; border-radius: 6px; font-size: 12.5px; cursor: pointer; }
  .ctx-menu button:hover { background: #263248; }
  .ctx-menu .sep { height: 1px; background: var(--border); margin: 4px 6px; }
  .ctx-menu button.danger { color: var(--danger); }
  .list-row { display: flex; align-items: center; justify-content: space-between; padding: 10px 12px; border: 1px solid var(--border); background: var(--panel-2); border-radius: 10px; margin-bottom: 8px; gap: 12px; }
  .list-row label { display: flex; align-items: center; gap: 10px; cursor: pointer; font-size: 13px; }
  .hk-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(380px, 1fr)); gap: 8px; }
  .hk-card { display: flex; align-items: center; justify-content: space-between; padding: 9px 12px; border: 1px solid var(--border); background: var(--panel-2); border-radius: 9px; gap: 10px; }
  .hk-card .hk-lbl { font-size: 12.5px; display: flex; align-items: center; gap: 8px; cursor: pointer; }
  .hk-card .hk-cmd { font-size: 11px; color: var(--muted); font-family: Consolas, monospace; margin-top: 2px; }
  .hk-badges { display: flex; gap: 4px; flex-wrap: wrap; justify-content: flex-end; }
  .kbd-tag { background: #0f141e; color: var(--accent); border: 1px solid var(--border); border-radius: 6px; padding: 3px 8px; font-family: Consolas, monospace; font-size: 11.5px; white-space: nowrap; }
  .hk-group-title { font-size: 12px; text-transform: uppercase; letter-spacing: 0.6px; color: var(--muted); margin: 18px 0 8px; font-weight: 700; }
  .hk-group-title:first-child { margin-top: 0; }
  .kbd-btn { background: #0f141e; color: var(--accent); border: 1px solid var(--border); border-radius: 7px; padding: 5px 10px; font-family: Consolas, monospace; font-size: 12px; cursor: pointer; min-width: 140px; text-align: center; }
  .kbd-btn.rec { border-color: var(--ok); color: var(--ok); }
  .rm-btn { background: transparent; color: var(--danger); border: 1px solid rgba(255,107,122,0.3); border-radius: 7px; padding: 5px 10px; cursor: pointer; font-size: 12px; }
  .toast { position: fixed; bottom: 18px; right: 22px; background: var(--ok); color: #051612; font-weight: 600; padding: 9px 16px; border-radius: 8px; font-size: 13px; opacity: 0; transition: opacity .2s; pointer-events: none; }
  .toast.show { opacity: 1; }
  input[type="range"] { accent-color: var(--accent); width: 180px; }
  .hidden { display: none; }
  .mon-tag { font-size: 11px; color: var(--muted); }
</style>
</head>
<body>
<header>
  <div>
    <h1>PowerWM Settings</h1>
    <div class="sub">Changes save to config.yaml and reload live — no restart needed</div>
  </div>
  <button class="save-btn" id="saveBtn">Save &amp; Apply</button>
</header>
<nav>
  <button data-tab="layers" class="active">Layers &amp; Zones</button>
  <button data-tab="taskbar">Taskbar</button>
  <button data-tab="hotkeys">Hotkeys</button>
  <button data-tab="presets">Presets &amp; Homes</button>
</nav>
<main>
  <section id="tab-layers">
    <div class="card">
      <h2>1. Select Monitor</h2>
      <div class="row" id="monPicker"></div>
    </div>
    <div class="card">
      <h2>2. Select Modifier Layer &amp; Cut Zones</h2>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;"><b>Layer 0 (Default)</b> uses regular GlazeWM tiling unless you explicitly enable custom zones for it below. Hold <b>Ctrl + Shift</b> while dragging any window to <b>free-move</b> without snapping to layers, zones, or tiling. Click any zone to split it, drag any divider to resize freely (hold <b>Shift</b> to disable snapping), or right-click a zone for quick cuts.</p>
      <div class="row" id="layerPicker">
        <button class="pill-btn" data-layer="default">Default — Layer 0</button>
        <button class="pill-btn active" data-layer="alt">Alt — Layer 1</button>
        <button class="pill-btn" data-layer="shift">Shift — Layer 2</button>
        <button class="pill-btn" data-layer="ctrl">Ctrl — Layer 3</button>
      </div>
      <div class="row" style="margin-top:14px;">
        <label style="display:flex;align-items:center;gap:8px;cursor:pointer;font-size:13px;">
          <input type="checkbox" id="layerEnabled" /> <span id="layerEnabledLbl">Enable this layer on selected monitor</span>
        </label>
        <label style="display:flex;align-items:center;gap:8px;cursor:pointer;font-size:13px;margin-left:14px;" title="When dropping or moving a window into an occupied zone, move the existing window into the spot you left">
          <input type="checkbox" id="layerSwapOccupied" /> Auto-swap occupied zones
        </label>
        <label style="display:flex;align-items:center;gap:8px;font-size:13px;margin-left:auto;">
          Color <input type="color" id="layerColor" />
        </label>
      </div>
      <div class="toolbar" id="presetBar">
        <button class="tool-btn" data-preset="full">1/1 Full</button>
        <button class="tool-btn" data-preset="stack2">2 Stacked</button>
        <button class="tool-btn" data-preset="stack3">3 Stacked</button>
        <button class="tool-btn" data-preset="cols2">2 Side-by-Side</button>
        <button class="tool-btn" data-preset="cols3">3 Columns</button>
        <button class="tool-btn" data-preset="two_third">2/3 | 1/3</button>
        <button class="tool-btn" data-preset="three_quarter">3/4 | 1/4</button>
        <button class="tool-btn" data-preset="one_plus_two">1 + 2 Right</button>
        <button class="tool-btn" data-preset="grid2x2">2×2 Grid</button>
        <button class="tool-btn" data-preset="center169">Center 16:9</button>
        <span style="flex:1;"></span>
        <button class="tool-btn primary" id="rotateBtn" title="Flip horizontal ↔ vertical orientation">↻ Rotate</button>
        <button class="tool-btn" id="addZoneBtn">+ Add Zone</button>
        <button class="tool-btn" id="undoBtn" disabled>Undo</button>
      </div>
      <div class="canvas-wrap">
        <div class="zone-canvas" id="zoneCanvas"></div>
      </div>
      <div class="inspector" id="zoneInspector"></div>
      <div class="hint" id="zoneHint"></div>
    </div>
  </section>
  <div class="ctx-menu" id="ctxMenu"></div>

  <section id="tab-taskbar" class="hidden">
    <div class="card">
      <h2>Per-Monitor Taskbar Visibility</h2>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;">Hiding a monitor's taskbar automatically reclaims its height for windows and restores it when PowerWM exits. Saved by stable monitor hardware ID.</p>
      <div id="taskbarList"></div>
    </div>
  </section>

  <section id="tab-hotkeys" class="hidden">
    <div class="card">
      <h2>All Hotkeys (Grouped)</h2>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;">Editable layer &amp; quick hotkeys are at the top. Stock GlazeWM bindings are shown below by group and preserved untouched when you click <b>Save &amp; Apply</b>.</p>
      <div id="hotkeyList"></div>
    </div>
  </section>

  <section id="tab-presets" class="hidden">
    <div class="card">
      <h2>Layout Presets</h2>
      <p style="font-size:12.5px;color:var(--muted);margin-top:0;">Save your current multi-monitor window arrangement and recall it anytime with one click or a hotkey (<code>apply-preset --name &lt;name&gt;</code>). Recommended hotkeys: <b>Ctrl + Alt + 1..9</b> (avoids Windows taskbar <b>Win + 1..9</b>). Windows also automatically remember their last zone/floating spot ("home") in <code>window_homes.json</code> using stable monitor hardware IDs.</p>
      <div class="row" style="margin-bottom:14px;">
        <input type="text" id="presetNameInput" placeholder="Preset name (e.g. work, gaming, 1)" style="min-width:240px;" />
        <button class="save-btn" id="savePresetBtn">Save Current Layout</button>
      </div>
      <div id="presetList"></div>
    </div>
  </section>
</main>
<div class="toast" id="toast">Saved &amp; reloaded!</div>
<script>
let appState = null;
let selectedMon = null;
let selectedLayer = 'alt';
let selectedZoneIdx = 0;
let undoStack = [];
let dragInfo = null;
let convertedNotice = '';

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
  return appState.monitors.find(m => monStableId(m) === selectedMon || m.name === selectedMon) || appState.monitors[0] || { width: 1920, height: 1080 };
}
function friendlyMon(m) {
  const ratio = m.width / Math.max(1, m.height);
  const kind = m.height > m.width ? 'Vertical' : (ratio > 2.0 ? 'Ultrawide' : (m.width >= 3840 ? '4K' : 'Display'));
  const idTag = m.hardware_id ? ` [${m.hardware_id}]` : '';
  return `Screen ${m.index} — ${kind} (${m.width}×${m.height})${idTag}${m.is_primary ? ' ★ Primary' : ''}`;
}
function r4(v) { return Math.round(Math.max(0, Math.min(1, v)) * 10000) / 10000; }
function cloneZones(zs) { return zs.map(z => ({ x: r4(z.x), y: r4(z.y), w: r4(z.w), h: r4(z.h) })); }

function presetRowZones(preset, y0, h, mon) {
  const m = mon || currentMonObj();
  if (preset === 'full') return [{ x: 0, y: y0, w: 1, h }];
  if (preset === 'halves') return [{ x: 0, y: y0, w: 0.5, h }, { x: 0.5, y: y0, w: 0.5, h }];
  if (preset === 'thirds') return [0, 1, 2].map(i => ({ x: i / 3, y: y0, w: 1 / 3, h }));
  if (preset === 'two_thirds_one_third') return [{ x: 0, y: y0, w: 2 / 3, h }, { x: 2 / 3, y: y0, w: 1 / 3, h }];
  if (preset === 'one_third_two_thirds') return [{ x: 0, y: y0, w: 1 / 3, h }, { x: 1 / 3, y: y0, w: 2 / 3, h }];
  if (preset === 'quarters') return [0, 1, 2, 3].map(i => ({ x: i * 0.25, y: y0, w: 0.25, h }));
  if (preset === 'three_quarters_one_quarter') return [{ x: 0, y: y0, w: 0.75, h }, { x: 0.75, y: y0, w: 0.25, h }];
  if (preset === 'one_quarter_three_quarters') return [{ x: 0, y: y0, w: 0.25, h }, { x: 0.25, y: y0, w: 0.75, h }];
  if (preset === 'center_16_9') {
    const monW = Math.max(1, m.work_width || m.width);
    const monH = Math.max(1, m.work_height || m.height);
    const targetW = (monH * h * 16) / 9;
    const w = Math.min(1, targetW / monW);
    return [{ x: (1 - w) / 2, y: y0, w, h }];
  }
  return [];
}

function legacyBandsToZones(lc, mon) {
  const active = ['top', 'middle', 'bottom'].filter(k => lc[k] && lc[k] !== 'off');
  if (active.length === 0) return [{ x: 0, y: 0, w: 1, h: 1 }];
  const out = [];
  const step = 1 / active.length;
  active.forEach((k, i) => {
    out.push(...presetRowZones(lc[k], i * step, step, mon));
  });
  return cloneZones(out);
}

function ensureMonCfg(monKey) {
  const monObj = appState.monitors.find(m => monStableId(m) === monKey || m.name === monKey);
  const stableId = monObj ? monStableId(monObj) : shortName(monKey);
  let cfg = appState.layers.find(l => monObj ? monMatchesKey(l.monitor, monObj) : (String(l.monitor).toLowerCase() === stableId.toLowerCase()));
  if (!cfg) {
    cfg = {
      monitor: stableId,
      default: { enabled: false, color: '#8dbcff', top: 'off', middle: 'off', bottom: 'off', zones: [], swap_occupied: false },
      alt: { enabled: false, color: '#4ee0a8', top: 'off', middle: 'off', bottom: 'off', zones: [], swap_occupied: false },
      shift: { enabled: false, color: '#ffc864', top: 'off', middle: 'off', bottom: 'off', zones: [], swap_occupied: false },
      ctrl: { enabled: false, color: '#be78ff', top: 'off', middle: 'off', bottom: 'off', zones: [], swap_occupied: false },
    };
    appState.layers.push(cfg);
  } else if (monObj && monObj.hardware_id && !monObj.device_path?.toLowerCase().includes(String(cfg.monitor).toLowerCase())) {
    cfg.monitor = stableId;
  }
  if (!cfg.default) {
    cfg.default = { enabled: false, color: '#8dbcff', top: 'off', middle: 'off', bottom: 'off', zones: [], swap_occupied: false };
  }
  return cfg;
}

function ensureLayerZones(lc, mon) {
  if (!Array.isArray(lc.zones) || lc.zones.length === 0) {
    const hadLegacy = ['top', 'middle', 'bottom'].some(k => lc[k] && lc[k] !== 'off');
    lc.zones = legacyBandsToZones(lc, mon);
    convertedNotice = hadLegacy ? 'Converted legacy bands into editable zones (e.g. Top/Bottom are now properly stacked). Click Save & Apply to save.' : '';
  } else {
    convertedNotice = '';
  }
  if (selectedZoneIdx >= lc.zones.length) selectedZoneIdx = Math.max(0, lc.zones.length - 1);
  return lc.zones;
}

function pushUndo(lc) {
  undoStack.push(cloneZones(lc.zones || []));
  if (undoStack.length > 40) undoStack.shift();
  document.getElementById('undoBtn').disabled = undoStack.length === 0;
}

function fracLabel(v) {
  const fracs = [[1, '1/1'], [0.75, '3/4'], [2/3, '2/3'], [0.5, '1/2'], [1/3, '1/3'], [0.25, '1/4']];
  for (const [f, lbl] of fracs) {
    if (Math.abs(v - f) < 0.015) return lbl;
  }
  return `${Math.round(v * 100)}%`;
}

function zoneLabel(z, mon) {
  const mw = Math.max(1, mon.work_width || mon.width);
  const mh = Math.max(1, mon.work_height || mon.height);
  const aspect = (z.w * mw) / Math.max(1, z.h * mh);
  if (z.w < 0.98 && Math.abs(z.x + z.w / 2 - 0.5) < 0.02 && Math.abs(aspect - 16 / 9) < 0.05) {
    return '16:9';
  }
  return `${fracLabel(z.w)} × ${fracLabel(z.h)}`;
}

function renderMonitors() {
  const el = document.getElementById('monPicker');
  el.innerHTML = '';
  for (const m of appState.monitors) {
    const s = shortName(m.name);
    const id = monStableId(m);
    const btn = document.createElement('button');
    btn.className = 'pill-btn' + (selectedMon === id ? ' active' : '');
    btn.title = `Hardware ID: ${m.hardware_id || 'N/A'} | Windows adapter: ${s}${m.device_path ? ' | ' + m.device_path : ''}`;
    btn.textContent = friendlyMon(m);
    btn.onclick = () => { selectedMon = id; undoStack = []; document.getElementById('undoBtn').disabled = true; selectedZoneIdx = 0; renderMonitors(); renderLayerEditor(); };
    el.appendChild(btn);
  }
}

function renderLayerEditor() {
  if (!selectedMon) return;
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  document.getElementById('layerEnabled').checked = !!lc.enabled;
  document.getElementById('layerSwapOccupied').checked = !!lc.swap_occupied;
  document.getElementById('layerEnabledLbl').textContent =
    selectedLayer === 'default'
      ? 'Override Layer 0 tiling with custom zones on this monitor (unchecked = regular GlazeWM tiling)'
      : 'Enable this layer on selected monitor';
  document.getElementById('layerColor').value = lc.color || '#8dbcff';
  ensureLayerZones(lc, mon);
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
  document.getElementById('zoneHint').textContent = convertedNotice || 'Tip: Drag any divider edge between zones to resize freely (hold Shift to disable snapping).';
}

function renderCanvas(lc, mon) {
  const canvas = document.getElementById('zoneCanvas');
  canvas.innerHTML = '';
  canvas.className = 'zone-canvas' + (lc.enabled ? '' : ' disabled');

  const maxW = 780, maxH = 380;
  const aspect = mon.width / Math.max(1, mon.height);
  let cw = maxW, ch = Math.round(cw / aspect);
  if (ch > maxH) { ch = maxH; cw = Math.round(ch * aspect); }
  cw = Math.max(180, cw); ch = Math.max(150, ch);
  canvas.style.width = cw + 'px';
  canvas.style.height = ch + 'px';

  const color = lc.color || '#8dbcff';
  const zones = lc.zones || [];

  zones.forEach((z, idx) => {
    const div = document.createElement('div');
    div.className = 'zone-rect' + (idx === selectedZoneIdx ? ' selected' : '');
    const pad = 4;
    const lx = z.x * cw + pad;
    const ty = z.y * ch + pad;
    const rw = Math.max(10, z.w * cw - pad * 2);
    const rh = Math.max(10, z.h * ch - pad * 2);
    div.style.left = lx + 'px';
    div.style.top = ty + 'px';
    div.style.width = rw + 'px';
    div.style.height = rh + 'px';
    div.style.background = color + (idx === selectedZoneIdx ? '44' : '28');
    div.style.borderColor = color;
    div.innerHTML = `<div class="z-num">Zone ${idx + 1}</div><div class="z-lbl">${zoneLabel(z, mon)}</div>`;
    div.onclick = (e) => {
      e.stopPropagation();
      hideCtxMenu();
      selectedZoneIdx = idx;
      renderCanvas(lc, mon);
      renderInspector(lc, mon);
    };
    div.oncontextmenu = (e) => {
      e.preventDefault();
      e.stopPropagation();
      selectedZoneIdx = idx;
      renderCanvas(lc, mon);
      renderInspector(lc, mon);
      showCtxMenu(e.clientX, e.clientY);
    };
    canvas.appendChild(div);
  });

  // Collect draggable vertical (X) and horizontal (Y) interior seams so
  // dragging a divider moves BOTH neighboring zones together seamlessly.
  const eps = 0.012;
  const xLines = [];
  const yLines = [];
  zones.forEach(z => {
    for (const vx of [z.x, z.x + z.w]) {
      if (vx > eps && vx < 1 - eps && !xLines.some(e => Math.abs(e - vx) < eps)) xLines.push(vx);
    }
    for (const vy of [z.y, z.y + z.h]) {
      if (vy > eps && vy < 1 - eps && !yLines.some(e => Math.abs(e - vy) < eps)) yLines.push(vy);
    }
  });

  xLines.forEach(vx => {
    const h = document.createElement('div');
    h.className = 'zone-edge ew';
    h.style.left = (vx * cw) + 'px';
    h.onpointerdown = (e) => startEdgeDrag(e, 'x', vx, cw, ch, lc, mon, h);
    canvas.appendChild(h);
  });
  yLines.forEach(vy => {
    const h = document.createElement('div');
    h.className = 'zone-edge ns';
    h.style.top = (vy * ch) + 'px';
    h.onpointerdown = (e) => startEdgeDrag(e, 'y', vy, cw, ch, lc, mon, h);
    canvas.appendChild(h);
  });
}

function snapCoord(v, freehand) {
  if (freehand) return Math.round(v * 200) / 200;
  const anchors = [0.25, 1/3, 0.5, 2/3, 0.75];
  for (const a of anchors) {
    if (Math.abs(v - a) < 0.018) return a;
  }
  return Math.round(v * 20) / 20; // gentle 5% snap
}

function startEdgeDrag(e, axis, origVal, cw, ch, lc, mon, handleEl) {
  e.preventDefault();
  e.stopPropagation();
  hideCtxMenu();
  const canvasRect = document.getElementById('zoneCanvas').getBoundingClientRect();
  const eps = 0.012;
  const leftIdx = [], rightIdx = [];
  lc.zones.forEach((z, i) => {
    if (axis === 'x') {
      if (Math.abs((z.x + z.w) - origVal) < eps) leftIdx.push(i);
      if (Math.abs(z.x - origVal) < eps) rightIdx.push(i);
    } else {
      if (Math.abs((z.y + z.h) - origVal) < eps) leftIdx.push(i);
      if (Math.abs(z.y - origVal) < eps) rightIdx.push(i);
    }
  });
  if (leftIdx.length === 0 && rightIdx.length === 0) return;

  pushUndo(lc);
  handleEl.classList.add('active');
  const origZones = cloneZones(lc.zones);
  dragInfo = { axis, canvasRect, cw, ch, leftIdx, rightIdx, origZones, origVal };

  const minSize = 0.08;
  const onMove = (ev) => {
    if (!dragInfo) return;
    const raw = axis === 'x'
      ? (ev.clientX - canvasRect.left) / cw
      : (ev.clientY - canvasRect.top) / ch;
    let nv = snapCoord(raw, ev.shiftKey);
    // Clamp so no affected zone shrinks below minSize.
    for (const i of leftIdx) {
      const start = axis === 'x' ? origZones[i].x : origZones[i].y;
      nv = Math.max(nv, start + minSize);
    }
    for (const i of rightIdx) {
      const end = axis === 'x' ? origZones[i].x + origZones[i].w : origZones[i].y + origZones[i].h;
      nv = Math.min(nv, end - minSize);
    }
    nv = Math.max(0.05, Math.min(0.95, nv));
    for (const i of leftIdx) {
      if (axis === 'x') lc.zones[i].w = r4(nv - origZones[i].x);
      else lc.zones[i].h = r4(nv - origZones[i].y);
    }
    for (const i of rightIdx) {
      if (axis === 'x') {
        const end = origZones[i].x + origZones[i].w;
        lc.zones[i].x = r4(nv);
        lc.zones[i].w = r4(end - nv);
      } else {
        const end = origZones[i].y + origZones[i].h;
        lc.zones[i].y = r4(nv);
        lc.zones[i].h = r4(end - nv);
      }
    }
    renderCanvas(lc, mon);
    renderInspector(lc, mon);
  };
  const onUp = () => {
    dragInfo = null;
    window.removeEventListener('pointermove', onMove);
    window.removeEventListener('pointerup', onUp);
    renderCanvas(lc, mon);
  };
  window.addEventListener('pointermove', onMove);
  window.addEventListener('pointerup', onUp);
}

function splitZone(axis, ratios) {
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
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
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
}

function deleteSelectedZone() {
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  if (lc.zones.length <= 1) return;
  pushUndo(lc);
  lc.zones.splice(selectedZoneIdx, 1);
  selectedZoneIdx = Math.max(0, Math.min(selectedZoneIdx, lc.zones.length - 1));
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
}

function renderInspector(lc, mon) {
  const el = document.getElementById('zoneInspector');
  const z = lc.zones[selectedZoneIdx];
  if (!z) { el.innerHTML = '<div style="font-size:12.5px;color:var(--muted);">No zone selected.</div>'; return; }
  el.innerHTML = `
    <div class="inspector-row">
      <div class="inspector-lbl">Zone ${selectedZoneIdx + 1} — Split Top/Bot ↕</div>
      <button class="tool-btn" data-sp="y:1,1">1/2 | 1/2</button>
      <button class="tool-btn" data-sp="y:1,2">1/3 | 2/3</button>
      <button class="tool-btn" data-sp="y:2,1">2/3 | 1/3</button>
      <button class="tool-btn" data-sp="y:1,3">1/4 | 3/4</button>
      <button class="tool-btn" data-sp="y:3,1">3/4 | 1/4</button>
      <button class="tool-btn" data-sp="y:1,1,1">3 Equal</button>
    </div>
    <div class="inspector-row">
      <div class="inspector-lbl">Split Left/Right ↔</div>
      <button class="tool-btn" data-sp="x:1,1">1/2 | 1/2</button>
      <button class="tool-btn" data-sp="x:1,2">1/3 | 2/3</button>
      <button class="tool-btn" data-sp="x:2,1">2/3 | 1/3</button>
      <button class="tool-btn" data-sp="x:1,3">1/4 | 3/4</button>
      <button class="tool-btn" data-sp="x:3,1">3/4 | 1/4</button>
      <button class="tool-btn" data-sp="x:1,1,1">3 Equal</button>
    </div>
    <div class="inspector-row">
      <div class="inspector-lbl">Custom Cut %</div>
      <input type="number" class="num-inp" id="cutPct" min="5" max="95" value="50" /> %
      <button class="tool-btn" id="cutBtnY">Cut ↕ Top/Bot</button>
      <button class="tool-btn" id="cutBtnX">Cut ↔ Left/Right</button>
      <span style="flex:1;"></span>
      <button class="tool-btn danger" id="delZoneBtn" ${lc.zones.length <= 1 ? 'disabled' : ''}>Delete Zone</button>
    </div>
    <div class="inspector-row">
      <div class="inspector-lbl">Exact Bounds (%)</div>
      X <input type="number" class="num-inp" id="zbX" min="0" max="95" step="1" value="${Math.round(z.x * 100)}" />
      Y <input type="number" class="num-inp" id="zbY" min="0" max="95" step="1" value="${Math.round(z.y * 100)}" />
      W <input type="number" class="num-inp" id="zbW" min="5" max="100" step="1" value="${Math.round(z.w * 100)}" />
      H <input type="number" class="num-inp" id="zbH" min="5" max="100" step="1" value="${Math.round(z.h * 100)}" />
    </div>
  `;
  el.querySelectorAll('[data-sp]').forEach(btn => {
    btn.onclick = () => {
      const [axis, rs] = btn.dataset.sp.split(':');
      splitZone(axis, rs.split(',').map(Number));
    };
  });
  document.getElementById('cutBtnY').onclick = () => {
    const p = Math.max(5, Math.min(95, Number(document.getElementById('cutPct').value) || 50));
    splitZone('y', [p, 100 - p]);
  };
  document.getElementById('cutBtnX').onclick = () => {
    const p = Math.max(5, Math.min(95, Number(document.getElementById('cutPct').value) || 50));
    splitZone('x', [p, 100 - p]);
  };
  document.getElementById('delZoneBtn').onclick = deleteSelectedZone;
  ['zbX', 'zbY', 'zbW', 'zbH'].forEach(id => {
    document.getElementById(id).onchange = () => {
      pushUndo(lc);
      z.x = r4((Number(document.getElementById('zbX').value) || 0) / 100);
      z.y = r4((Number(document.getElementById('zbY').value) || 0) / 100);
      z.w = r4(Math.max(5, Number(document.getElementById('zbW').value) || 10) / 100);
      z.h = r4(Math.max(5, Number(document.getElementById('zbH').value) || 10) / 100);
      if (z.x + z.w > 1) z.w = r4(1 - z.x);
      if (z.y + z.h > 1) z.h = r4(1 - z.y);
      renderCanvas(lc, mon);
    };
  });
}

function showCtxMenu(px, py) {
  const m = document.getElementById('ctxMenu');
  m.innerHTML = `
    <button data-a="y:1,1">Split Top / Bottom (50/50)</button>
    <button data-a="y:1,1,1">Split into 3 Stacked Rows</button>
    <button data-a="y:2,1">Split 2/3 Top + 1/3 Bottom</button>
    <div class="sep"></div>
    <button data-a="x:1,1">Split Left / Right (50/50)</button>
    <button data-a="x:1,1,1">Split into 3 Columns</button>
    <button data-a="x:2,1">Split 2/3 Left + 1/3 Right</button>
    <div class="sep"></div>
    <button data-a="del" class="danger">Delete Zone</button>
  `;
  m.style.left = Math.min(px, window.innerWidth - 200) + 'px';
  m.style.top = Math.min(py, window.innerHeight - 260) + 'px';
  m.classList.add('show');
  m.querySelectorAll('button').forEach(b => {
    b.onclick = () => {
      hideCtxMenu();
      const a = b.dataset.a;
      if (a === 'del') deleteSelectedZone();
      else {
        const [axis, rs] = a.split(':');
        splitZone(axis, rs.split(',').map(Number));
      }
    };
  });
}
function hideCtxMenu() { document.getElementById('ctxMenu').classList.remove('show'); }
window.addEventListener('click', hideCtxMenu);

function applyPreset(name) {
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  pushUndo(lc);
  let zs;
  switch (name) {
    case 'full': zs = [{ x: 0, y: 0, w: 1, h: 1 }]; break;
    case 'stack2': zs = [{ x: 0, y: 0, w: 1, h: 0.5 }, { x: 0, y: 0.5, w: 1, h: 0.5 }]; break;
    case 'stack3': zs = [0, 1, 2].map(i => ({ x: 0, y: i / 3, w: 1, h: 1 / 3 })); break;
    case 'cols2': zs = [{ x: 0, y: 0, w: 0.5, h: 1 }, { x: 0.5, y: 0, w: 0.5, h: 1 }]; break;
    case 'cols3': zs = [0, 1, 2].map(i => ({ x: i / 3, y: 0, w: 1 / 3, h: 1 })); break;
    case 'two_third': zs = [{ x: 0, y: 0, w: 2 / 3, h: 1 }, { x: 2 / 3, y: 0, w: 1 / 3, h: 1 }]; break;
    case 'three_quarter': zs = [{ x: 0, y: 0, w: 0.75, h: 1 }, { x: 0.75, y: 0, w: 0.25, h: 1 }]; break;
    case 'one_plus_two': zs = [{ x: 0, y: 0, w: 0.55, h: 1 }, { x: 0.55, y: 0, w: 0.45, h: 0.5 }, { x: 0.55, y: 0.5, w: 0.45, h: 0.5 }]; break;
    case 'grid2x2': zs = [
      { x: 0, y: 0, w: 0.5, h: 0.5 }, { x: 0.5, y: 0, w: 0.5, h: 0.5 },
      { x: 0, y: 0.5, w: 0.5, h: 0.5 }, { x: 0.5, y: 0.5, w: 0.5, h: 0.5 },
    ]; break;
    case 'center169': zs = presetRowZones('center_16_9', 0, 1, mon); break;
    default: zs = [{ x: 0, y: 0, w: 1, h: 1 }];
  }
  lc.zones = cloneZones(zs);
  convertedNotice = '';
  selectedZoneIdx = 0;
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
  document.getElementById('zoneHint').textContent = 'Tip: Drag any divider edge between zones to resize freely (hold Shift to disable snapping).';
}

function groupStockCommand(cmd) {
  if (cmd.startsWith('focus --workspace') || cmd.includes('--workspace ')) return 'Workspaces (Alt + 1..9 / Alt + Shift + 1..9)';
  if (cmd.startsWith('focus')) return 'Shifting Focus (Stock GlazeWM)';
  if (cmd.startsWith('move-workspace') || cmd.startsWith('move ')) return 'Moving Windows & Workspaces (Stock GlazeWM)';
  if (cmd.startsWith('resize') || cmd.includes('binding-mode')) return 'Resizing & Modes (Stock GlazeWM)';
  if (cmd.startsWith('toggle-') || cmd.startsWith('wm-cycle-focus') || cmd === 'close') return 'Window Actions (Stock GlazeWM)';
  if (cmd.startsWith('apply-preset') || cmd.startsWith('save-preset')) return 'Layout Presets';
  return 'General (Stock GlazeWM)';
}

function groupManagedLabel(hk) {
  if (hk.command.includes('--layer tiling')) return 'Layer 0 — Default / Tiling (Win + Arrows)';
  if (hk.command.includes('--layer alt')) return 'Layer 1 — Alt Zones (Win + Alt + Arrows)';
  if (hk.command.includes('--layer shift')) return 'Layer 2 — Shift Zones (Win + Shift + Arrows)';
  if (hk.command.includes('--layer ctrl')) return 'Layer 3 — Ctrl Zones (Win + Ctrl + Arrows)';
  return 'PowerWM Quick Actions (Editable)';
}

function renderHotkeys() {
  const list = document.getElementById('hotkeyList');
  list.innerHTML = '';

  const managedGroups = new Map();
  for (const hk of appState.hotkeys) {
    const g = groupManagedLabel(hk);
    if (!managedGroups.has(g)) managedGroups.set(g, []);
    managedGroups.get(g).push(hk);
  }
  for (const [title, items] of managedGroups) {
    const h = document.createElement('div');
    h.className = 'hk-group-title';
    h.textContent = title;
    list.appendChild(h);

    const grid = document.createElement('div');
    grid.className = 'hk-grid';
    for (const hk of items) {
      const row = document.createElement('div');
      row.className = 'hk-card';
      const lbl = document.createElement('label');
      lbl.className = 'hk-lbl';
      const cb = document.createElement('input');
      cb.type = 'checkbox'; cb.checked = hk.enabled;
      cb.onchange = () => { hk.enabled = cb.checked; };
      lbl.appendChild(cb);
      lbl.appendChild(document.createTextNode(hk.label.replace(/^Layer \d \([^)]+\) — /, '')));
      const btn = document.createElement('button');
      btn.className = 'kbd-btn';
      btn.textContent = hk.binding;
      btn.onclick = () => {
        btn.textContent = 'Press keys...';
        btn.classList.add('rec');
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
          btn.textContent = hk.binding;
          btn.classList.remove('rec');
          window.removeEventListener('keydown', handler, true);
        };
        window.addEventListener('keydown', handler, true);
      };
      row.appendChild(lbl);
      row.appendChild(btn);
      grid.appendChild(row);
    }
    list.appendChild(grid);
  }

  const stockOrder = [
    'Shifting Focus (Stock GlazeWM)',
    'Moving Windows & Workspaces (Stock GlazeWM)',
    'Resizing & Modes (Stock GlazeWM)',
    'Window Actions (Stock GlazeWM)',
    'Workspaces (Alt + 1..9 / Alt + Shift + 1..9)',
    'Layout Presets',
    'General (Stock GlazeWM)',
  ];
  const stockGroups = new Map();
  for (const sk of (appState.stock_hotkeys || [])) {
    const g = groupStockCommand(sk.command);
    if (!stockGroups.has(g)) stockGroups.set(g, []);
    stockGroups.get(g).push(sk);
  }
  for (const title of stockOrder) {
    const items = stockGroups.get(title);
    if (!items || items.length === 0) continue;
    const h = document.createElement('div');
    h.className = 'hk-group-title';
    h.textContent = title;
    list.appendChild(h);

    const grid = document.createElement('div');
    grid.className = 'hk-grid';
    for (const sk of items) {
      const card = document.createElement('div');
      card.className = 'hk-card';
      const cmdDiv = document.createElement('div');
      cmdDiv.className = 'hk-cmd';
      cmdDiv.textContent = sk.command;
      const badges = document.createElement('div');
      badges.className = 'hk-badges';
      for (const b of sk.bindings) {
        const tag = document.createElement('span');
        tag.className = 'kbd-tag';
        tag.textContent = b;
        badges.appendChild(tag);
      }
      card.appendChild(cmdDiv);
      card.appendChild(badges);
      grid.appendChild(card);
    }
    list.appendChild(grid);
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
    const row = document.createElement('div');
    row.className = 'list-row';
    const info = document.createElement('div');
    info.innerHTML = `<strong>${p.name}</strong> <span style="color:var(--muted);font-size:12px;">(${p.count} windows: ${(p.apps || []).slice(0, 6).join(', ')})</span><div class="hk-cmd">apply-preset --name ${p.name}</div>`;
    const btns = document.createElement('div');
    btns.className = 'row';
    const applyBtn = document.createElement('button');
    applyBtn.className = 'tool-btn primary';
    applyBtn.textContent = 'Apply';
    applyBtn.onclick = async () => {
      await fetch('/api/preset/apply', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ name: p.name }) });
      showToast(`Applied preset "${p.name}"`, true);
    };
    const delBtn = document.createElement('button');
    delBtn.className = 'rm-btn';
    delBtn.textContent = 'Delete';
    delBtn.onclick = async () => {
      await fetch('/api/preset/delete', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ name: p.name }) });
      await refreshState();
      renderPresets();
    };
    btns.appendChild(applyBtn);
    btns.appendChild(delBtn);
    row.appendChild(info);
    row.appendChild(btns);
    list.appendChild(row);
  }
}

function showToast(text, ok) {
  const toast = document.getElementById('toast');
  toast.textContent = text;
  toast.style.background = ok ? 'var(--ok)' : 'var(--danger)';
  toast.classList.add('show');
  setTimeout(() => toast.classList.remove('show'), 2200);
}

async function refreshState() {
  const res = await fetch('/api/state');
  appState = await res.json();
}

function renderTaskbar() {
  const list = document.getElementById('taskbarList');
  list.innerHTML = '';
  for (const m of appState.monitors) {
    const id = monStableId(m);
    const hidden = appState.hidden_taskbar_monitors.some(x => monMatchesKey(x, m));
    const row = document.createElement('div');
    row.className = 'list-row';
    const lbl = document.createElement('label');
    const cb = document.createElement('input');
    cb.type = 'checkbox'; cb.checked = !hidden;
    cb.onchange = () => {
      appState.hidden_taskbar_monitors = appState.hidden_taskbar_monitors.filter(x => !monMatchesKey(x, m));
      if (!cb.checked) appState.hidden_taskbar_monitors.push(id);
    };
    lbl.appendChild(cb);
    lbl.appendChild(document.createTextNode(`Show taskbar on ${friendlyMon(m)}`));
    row.appendChild(lbl);
    list.appendChild(row);
  }
}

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
    undoStack = [];
    document.getElementById('undoBtn').disabled = true;
    selectedZoneIdx = 0;
    renderLayerEditor();
  };
});

document.querySelectorAll('#presetBar [data-preset]').forEach(btn => {
  btn.onclick = () => applyPreset(btn.dataset.preset);
});

document.getElementById('rotateBtn').onclick = () => {
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  pushUndo(lc);
  lc.zones = lc.zones.map(z => ({ x: r4(z.y), y: r4(z.x), w: r4(z.h), h: r4(z.w) }));
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
};

document.getElementById('addZoneBtn').onclick = () => {
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  pushUndo(lc);
  lc.zones.push({ x: 0.25, y: 0.25, w: 0.5, h: 0.5 });
  selectedZoneIdx = lc.zones.length - 1;
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
};

document.getElementById('undoBtn').onclick = () => {
  if (undoStack.length === 0) return;
  const mon = currentMonObj();
  const lc = ensureMonCfg(selectedMon)[selectedLayer];
  lc.zones = undoStack.pop();
  document.getElementById('undoBtn').disabled = undoStack.length === 0;
  selectedZoneIdx = Math.min(selectedZoneIdx, Math.max(0, lc.zones.length - 1));
  renderCanvas(lc, mon);
  renderInspector(lc, mon);
};

['layerEnabled','layerSwapOccupied','layerColor'].forEach(id => {
  document.getElementById(id).oninput = () => {
    if (!selectedMon) return;
    const lc = ensureMonCfg(selectedMon)[selectedLayer];
    lc.enabled = document.getElementById('layerEnabled').checked;
    lc.swap_occupied = document.getElementById('layerSwapOccupied').checked;
    lc.color = document.getElementById('layerColor').value;
    renderCanvas(lc, currentMonObj());
  };
});

document.getElementById('savePresetBtn').onclick = async () => {
  const inp = document.getElementById('presetNameInput');
  const name = inp.value.trim();
  if (!name) { showToast('Enter a preset name first', false); return; }
  const res = await fetch('/api/preset/save', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ name }) });
  const data = await res.json();
  if (data.ok) {
    inp.value = '';
    showToast(`Saved preset "${name}"`, true);
    setTimeout(async () => { await refreshState(); renderPresets(); }, 350);
  } else {
    showToast('Error: ' + data.error, false);
  }
};

document.getElementById('saveBtn').onclick = async () => {
  const res = await fetch('/api/save', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      layers: appState.layers,
      hidden_taskbar_monitors: appState.hidden_taskbar_monitors || [],
      hotkeys: appState.hotkeys,
    }),
  });
  const data = await res.json();
  showToast(data.ok ? 'Saved & reloaded!' : ('Error: ' + data.error), data.ok);
};

async function init() {
  await refreshState();
  if (appState.monitors.length > 0) selectedMon = monStableId(appState.monitors[0]);
  renderMonitors();
  renderLayerEditor();
  renderTaskbar();
  renderHotkeys();
  renderPresets();
}
init();
</script>
</body>
</html>
"##;
