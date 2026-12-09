//! Shared HTTP proxy configuration for REST requests and WebSocket CONNECT tunnels.

use std::sync::{OnceLock, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

static HTTP_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn slot() -> &'static RwLock<Option<String>> {
    HTTP_PROXY.get_or_init(|| RwLock::new(None))
}

/// Set or clear the active HTTP proxy URL (e.g. `Some("http://127.0.0.1:10809".into())`).
pub fn set_http_proxy(url: Option<String>) {
    let normalized = url.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    *slot().write().unwrap_or_else(std::sync::PoisonError::into_inner) = normalized;
}

/// Read the active HTTP proxy URL, if any.
pub fn http_proxy() -> Option<String> {
    slot().read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// Whether `host` is a local loopback address that must never be proxied.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1" || h.starts_with("127.")
}

/// Dynamic reqwest proxy evaluated per request so toggling V2Ray applies immediately.
pub fn reqwest_proxy() -> reqwest::Proxy {
    reqwest::Proxy::custom(|url| {
        if let Some(host) = url.host_str() {
            if is_loopback_host(host) {
                return None;
            }
        }
        let p = http_proxy()?;
        reqwest::Url::parse(&p).ok()
    })
}

/// Parse `http://host:port` (or `host:port`) into `(host, port)`.
fn parse_proxy_addr(proxy_url: &str) -> std::io::Result<(String, u16)> {
    let trimmed = proxy_url
        .trim()
        .strip_prefix("http://")
        .or_else(|| proxy_url.trim().strip_prefix("https://"))
        .unwrap_or(proxy_url.trim());
    let authority = trimmed.split('/').next().unwrap_or(trimmed);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        Ok((h.trim_matches(['[', ']']).to_string(), port))
    } else {
        Ok((authority.trim_matches(['[', ']']).to_string(), 8080))
    }
}

/// Open a TCP stream through an HTTP proxy using `CONNECT target_host:target_port`.
pub async fn connect_http_tunnel(proxy_url: &str, target_host: &str, target_port: u16) -> std::io::Result<TcpStream> {
    let (proxy_host, proxy_port) = parse_proxy_addr(proxy_url)?;
    let mut stream = TcpStream::connect((proxy_host.as_str(), proxy_port)).await?;
    let req = format!(
        "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "proxy closed connection during CONNECT",
            ));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let header = String::from_utf8_lossy(&buf);
    let first_line = header.lines().next().unwrap_or("");
    let ok = first_line
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code == "200");
    if !ok {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("proxy CONNECT failed: {first_line}"),
        ));
    }
    Ok(stream)
}
