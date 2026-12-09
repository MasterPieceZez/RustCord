//! Built-in V2Ray (Xray-core) manager for Windows.
//!
//! Spawns a bundled `xray.exe` with a local HTTP + SOCKS5 inbound, routes
//! RustCord's REST, Gateway WebSocket, Voice WebSocket, media and WebView2
//! traffic through it, and ships with a ready-to-use default VLESS Reality
//! configuration.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_URI: &str = "vless://fc6fd4fb-a306-4c37-a4e3-ef85dcbfda03@103.83.86.239:443?encryption=none&flow=xtls-rprx-vision&security=reality&sni=www.samsung.com&fp=chrome&pbk=7udZWf98by1Mt8AD1r6zZxXbNgJS7H2xV75zGZ_acio&sid=65ce9453&type=tcp#VPS-TR-Reality";
pub const DEFAULT_HTTP_PORT: u16 = 10809;
pub const DEFAULT_SOCKS_PORT: u16 = 10808;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct V2RaySettings {
    pub enabled: bool,
    pub uri: String,
    pub http_port: u16,
    pub socks_port: u16,
    pub bypass_lan: bool,
}

impl Default for V2RaySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            uri: DEFAULT_URI.to_string(),
            http_port: DEFAULT_HTTP_PORT,
            socks_port: DEFAULT_SOCKS_PORT,
            bypass_lan: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum V2RayStatus {
    Running { label: String, http_port: u16, socks_port: u16 },
    Stopped,
    MissingCore(String),
    Error(String),
}

struct Manager {
    settings: V2RaySettings,
    child: Option<Child>,
    status: V2RayStatus,
}

static MANAGER: OnceLock<Mutex<Manager>> = OnceLock::new();

fn manager() -> &'static Mutex<Manager> {
    MANAGER.get_or_init(|| {
        Mutex::new(Manager {
            settings: load_settings(),
            child: None,
            status: V2RayStatus::Stopped,
        })
    })
}

fn settings_path() -> Option<PathBuf> {
    crate::paths::config_dir().map(|d| d.join("v2ray.json"))
}

fn xray_config_path() -> Option<PathBuf> {
    crate::paths::config_dir().map(|d| d.join("xray-config.json"))
}

fn load_settings() -> V2RaySettings {
    let Some(path) = settings_path() else {
        return V2RaySettings::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(s) => match serde_json::from_str::<V2RaySettings>(&s) {
            Ok(mut cfg) => {
                if cfg.uri.trim().is_empty() {
                    cfg.uri = DEFAULT_URI.to_string();
                }
                if cfg.http_port == 0 {
                    cfg.http_port = DEFAULT_HTTP_PORT;
                }
                if cfg.socks_port == 0 {
                    cfg.socks_port = DEFAULT_SOCKS_PORT;
                }
                cfg
            }
            Err(_) => V2RaySettings::default(),
        },
        Err(_) => {
            let def = V2RaySettings::default();
            save_settings(&def);
            def
        }
    }
}

fn save_settings(settings: &V2RaySettings) {
    let Some(path) = settings_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        let _ = std::fs::write(path, json);
    }
}

/// Locate the bundled `xray.exe` (or `xray` on Unix) next to the executable or in config dir.
fn find_xray_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) { "xray.exe" } else { "xray" };
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(bin_name));
            candidates.push(dir.join("xray").join(bin_name));
            candidates.push(dir.join("bin").join(bin_name));
        }
    }
    if let Some(cfg) = crate::paths::config_dir() {
        candidates.push(cfg.join(bin_name));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn apply_proxy_hooks(http_port: Option<u16>) {
    match http_port {
        Some(port) => {
            let url = format!("http://127.0.0.1:{port}");
            discord::proxy::set_http_proxy(Some(url.clone()));
            voice::set_http_proxy(Some(url.clone()));
            std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", format!("--proxy-server={url}"));
            log::info!("v2ray: routing traffic through {url}");
        }
        None => {
            discord::proxy::set_http_proxy(None);
            voice::set_http_proxy(None);
            std::env::remove_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS");
            log::info!("v2ray: direct connection (proxy disabled)");
        }
    }
}

fn stop_child(child: &mut Option<Child>) {
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn start_locked(m: &mut Manager) -> Result<(), String> {
    stop_child(&mut m.child);
    if !m.settings.enabled {
        apply_proxy_hooks(None);
        m.status = V2RayStatus::Stopped;
        return Ok(());
    }

    let Some(xray_bin) = find_xray_binary() else {
        apply_proxy_hooks(None);
        let msg = "xray.exe not found next to rustcord.exe".to_string();
        log::warn!("v2ray: {msg}");
        m.status = V2RayStatus::MissingCore(msg.clone());
        return Err(msg);
    };

    let (label, xray_json) = build_xray_config(&m.settings)?;
    let cfg_path = xray_config_path().ok_or_else(|| "cannot resolve config directory".to_string())?;
    if let Some(parent) = cfg_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_string_pretty(&xray_json).map_err(|e| format!("failed to serialize xray config: {e}"))?;
    std::fs::write(&cfg_path, body).map_err(|e| format!("failed to write xray-config.json: {e}"))?;

    let mut cmd = Command::new(&xray_bin);
    cmd.arg("run")
        .arg("-c")
        .arg(&cfg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| format!("failed to start xray: {e}"))?;

    // Wait briefly for the local HTTP inbound port to become ready.
    let addr = SocketAddr::from(([127, 0, 0, 1], m.settings.http_port));
    let deadline = Instant::now() + Duration::from_millis(1800);
    let mut ready = false;
    while Instant::now() < deadline {
        if let Ok(Some(exit)) = child.try_wait() {
            let msg = format!("xray exited early with status {exit}");
            apply_proxy_hooks(None);
            m.status = V2RayStatus::Error(msg.clone());
            return Err(msg);
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(60));
    }

    if !ready {
        log::warn!("v2ray: xray started but port {} did not respond within 1.8s", m.settings.http_port);
    }

    apply_proxy_hooks(Some(m.settings.http_port));
    m.child = Some(child);
    m.status = V2RayStatus::Running {
        label,
        http_port: m.settings.http_port,
        socks_port: m.settings.socks_port,
    };
    Ok(())
}

/// Start built-in V2Ray at app startup if enabled.
pub fn init_and_start() {
    let mut m = manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Err(e) = start_locked(&mut m) {
        log::warn!("v2ray: startup failed: {e}");
    }
}

/// Stop the bundled Xray-core process cleanly (called on app exit).
pub fn stop() {
    let mut m = manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    stop_child(&mut m.child);
    apply_proxy_hooks(None);
    m.status = V2RayStatus::Stopped;
}

/// Save new settings and restart Xray-core.
pub fn apply(settings: V2RaySettings) -> Result<(), String> {
    let mut m = manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    m.settings = settings;
    save_settings(&m.settings);
    start_locked(&mut m)
}

/// Return a copy of the current saved V2Ray settings.
pub fn current_settings() -> V2RaySettings {
    manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner).settings.clone()
}

/// Return current runtime status (checking if the child process is still alive).
pub fn status() -> V2RayStatus {
    let mut m = manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(child) = m.child.as_mut() {
        if let Ok(Some(exit)) = child.try_wait() {
            m.child = None;
            apply_proxy_hooks(None);
            m.status = V2RayStatus::Error(format!("xray exited unexpectedly ({exit})"));
        }
    }
    m.status.clone()
}

/// Build an Xray-core JSON config from a `vless://`, `vmess://`, `trojan://`, `ss://` URI or raw JSON.
pub fn build_xray_config(settings: &V2RaySettings) -> Result<(String, Value), String> {
    let raw = settings.uri.trim();
    if raw.is_empty() {
        return Err("V2Ray config URI is empty".to_string());
    }
    if raw.starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("Invalid raw Xray JSON: {e}"))?;
        return Ok(("Custom JSON".to_string(), v));
    }

    let (label, outbound) = if raw.starts_with("vless://") {
        parse_vless(raw)?
    } else if raw.starts_with("trojan://") {
        parse_trojan(raw)?
    } else if raw.starts_with("vmess://") {
        parse_vmess(raw)?
    } else if raw.starts_with("ss://") {
        parse_shadowsocks(raw)?
    } else {
        return Err("Unsupported config format (use vless://, vmess://, trojan://, ss://, or Xray JSON)".to_string());
    };

    let mut rules = Vec::new();
    if settings.bypass_lan {
        rules.push(json!({
            "type": "field",
            "ip": [
                "127.0.0.0/8",
                "::1/128",
                "10.0.0.0/8",
                "172.16.0.0/12",
                "192.168.0.0/16",
                "169.254.0.0/16",
                "fc00::/7"
            ],
            "outboundTag": "direct"
        }));
    }

    let config = json!({
        "log": { "loglevel": "warning" },
        "inbounds": [
            {
                "tag": "http-in",
                "listen": "127.0.0.1",
                "port": settings.http_port,
                "protocol": "http",
                "settings": {}
            },
            {
                "tag": "socks-in",
                "listen": "127.0.0.1",
                "port": settings.socks_port,
                "protocol": "socks",
                "settings": { "udp": true, "auth": "noauth" }
            }
        ],
        "outbounds": [
            outbound,
            {
                "tag": "direct",
                "protocol": "freedom",
                "settings": {}
            }
        ],
        "routing": {
            "domainStrategy": "AsIs",
            "rules": rules
        }
    });

    Ok((label, config))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_map(u: &url::Url) -> std::collections::HashMap<String, String> {
    u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

fn build_stream_settings(q: &std::collections::HashMap<String, String>, default_security: &str) -> Value {
    let network = q.get("type").map(String::as_str).unwrap_or("tcp");
    let security = q.get("security").map(String::as_str).unwrap_or(default_security);
    let mut stream = serde_json::Map::new();
    stream.insert("network".into(), json!(network));
    stream.insert("security".into(), json!(security));

    match security {
        "reality" => {
            let mut reality = serde_json::Map::new();
            reality.insert("show".into(), json!(false));
            reality.insert("fingerprint".into(), json!(q.get("fp").map(String::as_str).unwrap_or("chrome")));
            if let Some(sni) = q.get("sni").filter(|s| !s.is_empty()) {
                reality.insert("serverName".into(), json!(sni));
            }
            if let Some(pbk) = q.get("pbk").filter(|s| !s.is_empty()) {
                reality.insert("publicKey".into(), json!(pbk));
            }
            if let Some(sid) = q.get("sid") {
                reality.insert("shortId".into(), json!(sid));
            }
            if let Some(spx) = q.get("spx").filter(|s| !s.is_empty()) {
                reality.insert("spiderX".into(), json!(spx));
            }
            stream.insert("realitySettings".into(), Value::Object(reality));
        }
        "tls" => {
            let mut tls = serde_json::Map::new();
            if let Some(sni) = q.get("sni").filter(|s| !s.is_empty()) {
                tls.insert("serverName".into(), json!(sni));
            }
            if let Some(fp) = q.get("fp").filter(|s| !s.is_empty()) {
                tls.insert("fingerprint".into(), json!(fp));
            }
            if let Some(alpn) = q.get("alpn").filter(|s| !s.is_empty()) {
                let list: Vec<&str> = alpn.split(',').filter(|s| !s.is_empty()).collect();
                if !list.is_empty() {
                    tls.insert("alpn".into(), json!(list));
                }
            }
            if q.get("allowInsecure").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
                tls.insert("allowInsecure".into(), json!(true));
            }
            stream.insert("tlsSettings".into(), Value::Object(tls));
        }
        _ => {}
    }

    match network {
        "ws" => {
            let mut ws = serde_json::Map::new();
            ws.insert("path".into(), json!(q.get("path").map(String::as_str).unwrap_or("/")));
            if let Some(host) = q.get("host").filter(|s| !s.is_empty()) {
                ws.insert("headers".into(), json!({ "Host": host }));
            }
            stream.insert("wsSettings".into(), Value::Object(ws));
        }
        "grpc" => {
            let mut grpc = serde_json::Map::new();
            if let Some(sn) = q.get("serviceName").filter(|s| !s.is_empty()) {
                grpc.insert("serviceName".into(), json!(sn));
            }
            if q.get("mode").is_some_and(|m| m == "multi") {
                grpc.insert("multiMode".into(), json!(true));
            }
            stream.insert("grpcSettings".into(), Value::Object(grpc));
        }
        "httpupgrade" => {
            let mut hu = serde_json::Map::new();
            hu.insert("path".into(), json!(q.get("path").map(String::as_str).unwrap_or("/")));
            if let Some(host) = q.get("host").filter(|s| !s.is_empty()) {
                hu.insert("host".into(), json!(host));
            }
            stream.insert("httpupgradeSettings".into(), Value::Object(hu));
        }
        _ => {}
    }

    Value::Object(stream)
}

fn parse_vless(uri: &str) -> Result<(String, Value), String> {
    let u = url::Url::parse(uri).map_err(|e| format!("Invalid vless:// URI: {e}"))?;
    let uuid = percent_decode(u.username());
    if uuid.is_empty() {
        return Err("vless:// URI is missing UUID".to_string());
    }
    let host = u.host_str().ok_or_else(|| "vless:// URI is missing host".to_string())?.to_string();
    let port = u.port().unwrap_or(443);
    let q = query_map(&u);
    let encryption = q.get("encryption").map(String::as_str).unwrap_or("none");
    let flow = q.get("flow").map(String::as_str).unwrap_or("");
    let label = u.fragment().map(percent_decode).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{host}:{port}"));

    let mut user = serde_json::Map::new();
    user.insert("id".into(), json!(uuid));
    user.insert("encryption".into(), json!(encryption));
    if !flow.is_empty() {
        user.insert("flow".into(), json!(flow));
    }

    let outbound = json!({
        "tag": "proxy",
        "protocol": "vless",
        "settings": {
            "vnext": [{
                "address": host,
                "port": port,
                "users": [Value::Object(user)]
            }]
        },
        "streamSettings": build_stream_settings(&q, "none")
    });
    Ok((label, outbound))
}

fn parse_trojan(uri: &str) -> Result<(String, Value), String> {
    let u = url::Url::parse(uri).map_err(|e| format!("Invalid trojan:// URI: {e}"))?;
    let password = percent_decode(u.username());
    if password.is_empty() {
        return Err("trojan:// URI is missing password".to_string());
    }
    let host = u.host_str().ok_or_else(|| "trojan:// URI is missing host".to_string())?.to_string();
    let port = u.port().unwrap_or(443);
    let q = query_map(&u);
    let label = u.fragment().map(percent_decode).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{host}:{port}"));

    let outbound = json!({
        "tag": "proxy",
        "protocol": "trojan",
        "settings": {
            "servers": [{
                "address": host,
                "port": port,
                "password": password
            }]
        },
        "streamSettings": build_stream_settings(&q, "tls")
    });
    Ok((label, outbound))
}

fn parse_vmess(uri: &str) -> Result<(String, Value), String> {
    let b64 = uri.strip_prefix("vmess://").unwrap_or(uri).trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(b64))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(b64))
        .map_err(|e| format!("Invalid vmess:// base64: {e}"))?;
    let v: Value = serde_json::from_slice(&decoded).map_err(|e| format!("Invalid vmess:// JSON: {e}"))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let host = s("add");
    if host.is_empty() {
        return Err("vmess:// config missing 'add' host".to_string());
    }
    let port: u16 = match v.get("port") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(443) as u16,
        Some(Value::String(p)) => p.parse().unwrap_or(443),
        _ => 443,
    };
    let uuid = s("id");
    let aid: u64 = match v.get("aid") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(p)) => p.parse().unwrap_or(0),
        _ => 0,
    };
    let mut q = std::collections::HashMap::new();
    let net = s("net");
    if !net.is_empty() { q.insert("type".into(), net); }
    let tls = s("tls");
    if !tls.is_empty() { q.insert("security".into(), tls); }
    let sni = s("sni");
    if !sni.is_empty() { q.insert("sni".into(), sni); }
    let fp = s("fp");
    if !fp.is_empty() { q.insert("fp".into(), fp); }
    let path = s("path");
    if !path.is_empty() { q.insert("path".into(), path); }
    let h = s("host");
    if !h.is_empty() { q.insert("host".into(), h); }
    let label = {
        let ps = s("ps");
        if ps.is_empty() { format!("{host}:{port}") } else { ps }
    };

    let outbound = json!({
        "tag": "proxy",
        "protocol": "vmess",
        "settings": {
            "vnext": [{
                "address": host,
                "port": port,
                "users": [{
                    "id": uuid,
                    "alterId": aid,
                    "security": s("scy").is_empty().then_some("auto").unwrap_or("auto")
                }]
            }]
        },
        "streamSettings": build_stream_settings(&q, "none")
    });
    Ok((label, outbound))
}

fn parse_shadowsocks(uri: &str) -> Result<(String, Value), String> {
    let rest = uri.strip_prefix("ss://").unwrap_or(uri);
    let (main, frag) = match rest.split_once('#') {
        Some((m, f)) => (m, percent_decode(f)),
        None => (rest, String::new()),
    };
    let main = main.split('?').next().unwrap_or(main);
    let (creds, host_port) = if let Some((u, hp)) = main.rsplit_once('@') {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(u)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(u))
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(u))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| percent_decode(u));
        (decoded, hp.to_string())
    } else {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(main)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(main))
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(main))
            .map_err(|e| format!("Invalid ss:// URI: {e}"))?;
        let text = String::from_utf8(decoded).map_err(|e| format!("Invalid ss:// UTF-8: {e}"))?;
        let (u, hp) = text.rsplit_once('@').ok_or_else(|| "Invalid ss:// format".to_string())?;
        (u.to_string(), hp.to_string())
    };
    let (method, password) = creds.split_once(':').ok_or_else(|| "ss:// missing method:password".to_string())?;
    let (host, port_s) = host_port.rsplit_once(':').ok_or_else(|| "ss:// missing host:port".to_string())?;
    let port: u16 = port_s.parse().map_err(|e| format!("Invalid ss:// port: {e}"))?;
    let label = if frag.is_empty() { format!("{host}:{port}") } else { frag };

    let outbound = json!({
        "tag": "proxy",
        "protocol": "shadowsocks",
        "settings": {
            "servers": [{
                "address": host.trim_matches(['[', ']']),
                "port": port,
                "method": method,
                "password": password
            }]
        }
    });
    Ok((label, outbound))
}
