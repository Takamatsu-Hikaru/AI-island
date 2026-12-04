use crate::paths::{island_home, write_file_atomic};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_DAEMON_PORT: u16 = 19876;
pub const TOKEN_HEADER_NAME: &str = "X-Island-Token";

pub fn read_daemon_port(home: &Path) -> u16 {
    let port_file = home.join("daemon.port");
    if let Ok(s) = fs::read_to_string(&port_file) {
        if let Ok(p) = s.trim().parse::<u16>() {
            if p > 0 {
                return p;
            }
        }
    }
    if let Ok(env_p) = std::env::var("AGENT_ISLAND_PORT") {
        if let Ok(p) = env_p.trim().parse::<u16>() {
            if p > 0 {
                return p;
            }
        }
    }
    DEFAULT_DAEMON_PORT
}

pub fn write_daemon_port(home: &Path, port: u16) -> std::io::Result<()> {
    fs::create_dir_all(home)?;
    write_file_atomic(&home.join("daemon.port"), port.to_string().as_bytes())
}

pub fn write_daemon_pid(home: &Path, pid: u32) -> std::io::Result<()> {
    fs::create_dir_all(home)?;
    write_file_atomic(&home.join("daemon.pid"), pid.to_string().as_bytes())
}

/// Ensure a random per-install daemon auth token exists at `<home>/token` (256-bit random hex).
pub fn ensure_daemon_token(home: &Path) -> std::io::Result<String> {
    let path = home.join("token");
    if let Ok(existing) = fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 {
            return Ok(trimmed.to_string());
        }
    }
    fs::create_dir_all(home)?;
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    write_file_atomic(&path, token.as_bytes())?;
    Ok(token)
}

pub fn read_daemon_token(home: &Path) -> Option<String> {
    fs::read_to_string(home.join("token"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Fast (<0.5ms) check whether the last recorded daemon PID is still alive.
/// Lets hooks skip TCP connect retries and process-tree walks when Agent Island is closed.
pub fn is_daemon_pid_alive(home: &Path) -> bool {
    let pid_file = home.join("daemon.pid");
    let Ok(s) = fs::read_to_string(&pid_file) else {
        return false;
    };
    let Ok(pid) = s.trim().parse::<u32>() else {
        return false;
    };
    crate::win_jump::is_pid_alive(pid)
}

/// Ultra-fast fire-and-forget localhost JSON POST with a single shared deadline (designed for <50ms hooks).
/// Automatically attaches `X-Island-Token` from `island_home()/token` if present.
pub fn post_json_fast<T: Serialize>(
    port: u16,
    path: &str,
    payload: &T,
    timeout_ms: u64,
) -> Result<String, String> {
    let token = read_daemon_token(&island_home());
    send_http_json("POST", port, path, Some(payload), token.as_deref(), timeout_ms, false)
}

pub fn post_json_fast_with_home<T: Serialize>(
    home: &Path,
    port: u16,
    path: &str,
    payload: &T,
    timeout_ms: u64,
) -> Result<String, String> {
    let token = read_daemon_token(home);
    send_http_json("POST", port, path, Some(payload), token.as_deref(), timeout_ms, false)
}

/// Ultra-low-latency hook POST: sends single TCP_NODELAY request and returns as soon as the
/// HTTP response header arrives (avoiding extra TCP FIN wait on Windows loopback).
pub fn post_json_hook_fast<T: Serialize>(
    home: &Path,
    port: u16,
    path: &str,
    payload: &T,
    timeout_ms: u64,
) -> Result<(), String> {
    let token = read_daemon_token(home);
    let _ = send_http_json("POST", port, path, Some(payload), token.as_deref(), timeout_ms, true)?;
    Ok(())
}

pub fn post_json_with_token<T: Serialize>(
    port: u16,
    path: &str,
    payload: &T,
    token: Option<&str>,
    timeout_ms: u64,
) -> Result<String, String> {
    send_http_json("POST", port, path, Some(payload), token, timeout_ms, false)
}

pub fn patch_json_fast<T: Serialize>(
    port: u16,
    path: &str,
    payload: &T,
    timeout_ms: u64,
) -> Result<String, String> {
    let token = read_daemon_token(&island_home());
    send_http_json("PATCH", port, path, Some(payload), token.as_deref(), timeout_ms, false)
}

pub fn delete_fast(port: u16, path: &str, timeout_ms: u64) -> Result<String, String> {
    let token = read_daemon_token(&island_home());
    send_http_json::<()>("DELETE", port, path, None, token.as_deref(), timeout_ms, false)
}

fn send_http_json<T: Serialize>(
    method: &str,
    port: u16,
    path: &str,
    payload: Option<&T>,
    token: Option<&str>,
    timeout_ms: u64,
    first_chunk_only: bool,
) -> Result<String, String> {
    let body = match payload {
        Some(p) => serde_json::to_vec(p).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let addr: SocketAddr = format!("127.0.0.1:{}", port)
        .parse()
        .map_err(|e: std::net::AddrParseError| e.to_string())?;
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    let rem = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(Duration::from_millis(1))
    };

    let mut stream = TcpStream::connect_timeout(&addr, rem()).map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(rem()));
    let _ = stream.set_read_timeout(Some(rem()));

    let token_line = match token {
        Some(t) if !t.is_empty() => format!("{}: {}\r\n", TOKEN_HEADER_NAME, t),
        _ => String::new(),
    };

    let req = if body.is_empty() {
        format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Connection: close\r\n\r\n",
            method, path, port, token_line
        )
    } else {
        format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            method,
            path,
            port,
            token_line,
            body.len()
        )
    };
    let mut wire = Vec::with_capacity(req.len() + body.len());
    wire.extend_from_slice(req.as_bytes());
    wire.extend_from_slice(&body);
    stream.write_all(&wire).map_err(|e| e.to_string())?;
    let _ = stream.flush();

    let _ = stream.set_read_timeout(Some(rem()));
    if first_chunk_only {
        let mut head = [0u8; 256];
        let n = stream.read(&mut head).map_err(|e| e.to_string())?;
        return parse_http_body(&head[..n]);
    }
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp);
    parse_http_body(&resp)
}

pub fn get_json_fast<R: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout_ms: u64,
) -> Result<R, String> {
    let addr: SocketAddr = format!("127.0.0.1:{}", port)
        .parse()
        .map_err(|e: std::net::AddrParseError| e.to_string())?;
    let timeout = Duration::from_millis(timeout_ms);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, port
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let _ = stream.flush();

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).map_err(|e| e.to_string())?;
    let body = parse_http_body(&resp)?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

pub fn active_port() -> u16 {
    read_daemon_port(&island_home())
}

fn parse_http_body(raw: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(raw);
    let status_line = text.lines().next().unwrap_or("");
    if !status_line.contains(" 200")
        && !status_line.contains(" 201")
        && !status_line.contains(" 202")
    {
        return Err(format!("unexpected HTTP response: {}", status_line));
    }
    if let Some((_, body)) = text.split_once("\r\n\r\n") {
        Ok(body.to_string())
    } else if let Some((_, body)) = text.split_once("\n\n") {
        Ok(body.to_string())
    } else {
        Ok(String::new())
    }
}
