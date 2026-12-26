//! Pure-Rust blocking HTTP/1.1 + RFC 6455 WebSocket server for the embedded Mobile PWA.
//!
//! Never binds to `0.0.0.0`: listens strictly on `127.0.0.1` (for `tailscale serve`) and,
//! as an automatic fallback when `tailscale serve` lacks permission, on the Tailscale
//! `100.x.y.z` address.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Deserialize;
use tungstenite::Message;

use super::push::PushSubscription;
use super::{parse_agent_name, RemoteCommand, RemoteHub, WsEvent};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;

// Embedded static PWA assets (zero external CDNs, works completely offline inside Tailscale).
const PWA_HTML: &str = include_str!("../../assets/pwa/index.html");
const PWA_CSS: &str = include_str!("../../assets/pwa/style.css");
const PWA_JS: &str = include_str!("../../assets/pwa/app.js");
const PWA_SW: &str = include_str!("../../assets/pwa/sw.js");
const PWA_MANIFEST: &str = include_str!("../../assets/pwa/manifest.webmanifest");
const PWA_ICON_192: &[u8] = include_bytes!("../../assets/pwa/icon-192.png");
const PWA_ICON_MASKABLE_192: &[u8] = include_bytes!("../../assets/pwa/icon-maskable-192.png");
const PWA_ICON_MASKABLE_512: &[u8] = include_bytes!("../../assets/pwa/icon-maskable-512.png");
const PWA_ICON_PNG: &[u8] = include_bytes!("../../assets/brand/rustty-icon.png");
const PWA_ICON_SVG: &[u8] = include_bytes!("../../assets/brand/rustty-icon.svg");

pub fn bind_localhost(port: u16) -> io::Result<(TcpListener, u16)> {
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(_) if port != 0 => TcpListener::bind(("127.0.0.1", 0))?,
        Err(err) => return Err(err),
    };
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?.port();
    Ok((listener, bound))
}

pub fn bind_ip(ip: &str, port: u16) -> io::Result<TcpListener> {
    let listener = TcpListener::bind((ip, port))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub fn spawn_accept_loop(
    listener: TcpListener,
    hub: Arc<RemoteHub>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("rustty-remote-http".into())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let conn_hub = Arc::clone(&hub);
                        let conn_stop = Arc::clone(&stop);
                        let _ = std::thread::Builder::new()
                            .name("rustty-remote-conn".into())
                            .spawn(move || handle_connection(stream, conn_hub, conn_stop));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(err) => {
                        tracing::debug!(%err, "remote listener stopped");
                        break;
                    }
                }
            }
        })
        .expect("spawning remote accept thread")
}

struct ParsedRequest {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    raw_head: Vec<u8>,
}

impl ParsedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, key: &str) -> Option<&str> {
        for pair in self.query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == key
            {
                return Some(v);
            }
        }
        None
    }

    fn is_ws_upgrade(&self) -> bool {
        self.header("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
    }
}

fn read_request(stream: &mut TcpStream) -> io::Result<Option<ParsedRequest>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "headers too large"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    };

    let head_bytes = &buf[..head_end];
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8 headers"))?;
    let mut lines = head_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let (path, query) = target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or_else(|| (target.to_string(), String::new()));

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0).min(MAX_BODY_BYTES);
            }
            headers.push((key, val));
        }
    }

    let body_start = head_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        body.extend_from_slice(&buf[body_start..]);
    }
    while body.len() < content_length {
        let need = (content_length - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..need]) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    body.truncate(content_length);

    Ok(Some(ParsedRequest {
        method,
        path,
        query,
        headers,
        body,
        raw_head: buf,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn extract_token(req: &ParsedRequest) -> Option<&str> {
    if let Some(auth) = req.header("authorization") {
        if let Some(tok) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            return Some(tok.trim());
        }
    }
    req.query_param("token")
}

fn handle_connection(mut stream: TcpStream, hub: Arc<RemoteHub>, stop: Arc<AtomicBool>) {
    let req = match read_request(&mut stream) {
        Ok(Some(req)) => req,
        _ => return,
    };

    if req.path == "/api/ws" && req.is_ws_upgrade() {
        let authed = extract_token(&req).is_some_and(|tok| hub.check_token(tok));
        if !authed {
            let _ = write_json(&mut stream, 401, r#"{"error":"unauthorized"}"#);
            return;
        }
        handle_websocket(stream, req.raw_head, hub, stop);
        return;
    }

    // Static embedded PWA routes (no auth required so manifest, SW, and icons load cleanly).
    if req.method == "GET" || req.method == "HEAD" {
        match req.path.as_str() {
            "/" | "/index.html" => {
                let _ = write_static(&mut stream, "text/html; charset=utf-8", PWA_HTML.as_bytes(), false);
                return;
            }
            "/style.css" => {
                let _ = write_static(&mut stream, "text/css; charset=utf-8", PWA_CSS.as_bytes(), false);
                return;
            }
            "/app.js" => {
                let _ = write_static(
                    &mut stream,
                    "application/javascript; charset=utf-8",
                    PWA_JS.as_bytes(),
                    false,
                );
                return;
            }
            "/sw.js" => {
                let _ = write_static(
                    &mut stream,
                    "application/javascript; charset=utf-8",
                    PWA_SW.as_bytes(),
                    true,
                );
                return;
            }
            "/manifest.webmanifest" => {
                let _ = write_static(
                    &mut stream,
                    "application/manifest+json; charset=utf-8",
                    PWA_MANIFEST.as_bytes(),
                    true,
                );
                return;
            }
            "/icon-192.png" => {
                let _ = write_static(&mut stream, "image/png", PWA_ICON_192, false);
                return;
            }
            "/icon-maskable-192.png" => {
                let _ = write_static(&mut stream, "image/png", PWA_ICON_MASKABLE_192, false);
                return;
            }
            "/icon-maskable-512.png" => {
                let _ = write_static(&mut stream, "image/png", PWA_ICON_MASKABLE_512, false);
                return;
            }
            "/icon-512.png" => {
                let _ = write_static(&mut stream, "image/png", PWA_ICON_PNG, false);
                return;
            }
            "/icon.svg" => {
                let _ = write_static(&mut stream, "image/svg+xml", PWA_ICON_SVG, false);
                return;
            }
            "/api/health" => {
                let _ = write_json(&mut stream, 200, r#"{"ok":true,"app":"rustty"}"#);
                return;
            }
            _ => {}
        }
    }

    // All remaining `/api/*` endpoints require a valid bearer token.
    if req.path.starts_with("/api/") {
        let authed = extract_token(&req).is_some_and(|tok| hub.check_token(tok));
        if !authed {
            let _ = write_json(&mut stream, 401, r#"{"error":"unauthorized"}"#);
            return;
        }
        handle_api(&mut stream, &req, &hub);
        return;
    }

    let _ = write_json(&mut stream, 404, r#"{"error":"not found"}"#);
}

#[derive(Deserialize)]
struct InputBody {
    data: Option<String>,
    text: Option<String>,
    enter: Option<bool>,
}

#[derive(Deserialize)]
struct OpenTabBody {
    agent: Option<String>,
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct UnsubscribeBody {
    endpoint: String,
}

fn handle_api(stream: &mut TcpStream, req: &ParsedRequest, hub: &RemoteHub) {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/state") => {
            let snap = hub.state_snapshot();
            let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
            let _ = write_json(stream, 200, &body);
        }
        ("POST", "/api/tabs") => {
            let parsed: OpenTabBody = serde_json::from_slice(&req.body).unwrap_or(OpenTabBody {
                agent: None,
                cwd: None,
            });
            let agent = match parsed.agent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                None => None,
                Some(name) => match parse_agent_name(name) {
                    Some(a) if hub.is_agent_available(a) => Some(a),
                    _ => {
                        let _ = write_json(stream, 400, r#"{"error":"agent not installed"}"#);
                        return;
                    }
                },
            };
            let cwd = parsed
                .cwd
                .as_deref()
                .map(expand_home)
                .filter(|path| path.is_dir());
            hub.emit_command(RemoteCommand::OpenTab { agent, cwd });
            let _ = write_json(stream, 202, r#"{"ok":true}"#);
        }
        ("POST", "/api/push/subscribe") => {
            let sub: PushSubscription = match serde_json::from_slice(&req.body) {
                Ok(sub) => sub,
                Err(_) => {
                    let _ = write_json(stream, 400, r#"{"error":"invalid subscription"}"#);
                    return;
                }
            };
            match hub.subscribe_push(sub) {
                Ok(count) => {
                    let _ = write_json(stream, 200, &format!(r#"{{"ok":true,"count":{count}}}"#));
                }
                Err(err) => {
                    let body = serde_json::json!({ "error": err }).to_string();
                    let _ = write_json(stream, 400, &body);
                }
            }
        }
        ("POST", "/api/push/unsubscribe") => {
            let parsed: UnsubscribeBody = match serde_json::from_slice(&req.body) {
                Ok(p) => p,
                Err(_) => {
                    let _ = write_json(stream, 400, r#"{"error":"invalid body"}"#);
                    return;
                }
            };
            match hub.unsubscribe_push(&parsed.endpoint) {
                Ok(count) => {
                    let _ = write_json(stream, 200, &format!(r#"{{"ok":true,"count":{count}}}"#));
                }
                Err(err) => {
                    let body = serde_json::json!({ "error": err }).to_string();
                    let _ = write_json(stream, 500, &body);
                }
            }
        }
        ("POST", "/api/push/test") => {
            hub.send_test_push();
            let _ = write_json(stream, 202, r#"{"ok":true}"#);
        }
        _ => {
            if let Some(rest) = req.path.strip_prefix("/api/tabs/") {
                let mut segs = rest.split('/');
                let Some(tab_id) = segs.next().and_then(|s| s.parse::<u64>().ok()) else {
                    let _ = write_json(stream, 400, r#"{"error":"invalid tab id"}"#);
                    return;
                };
                match (req.method.as_str(), segs.next(), segs.next()) {
                    ("GET", Some("screen"), None) => match hub.tab_screen(tab_id) {
                        Some((cols, rows, _gen, html, text)) => {
                            let body = serde_json::json!({
                                "tab_id": tab_id,
                                "cols": cols,
                                "rows": rows,
                                "html": html,
                                "text": text,
                            })
                            .to_string();
                            let _ = write_json(stream, 200, &body);
                        }
                        None => {
                            let _ = write_json(stream, 404, r#"{"error":"tab not found"}"#);
                        }
                    },
                    ("POST", Some("input"), None) => {
                        let parsed: InputBody = match serde_json::from_slice(&req.body) {
                            Ok(p) => p,
                            Err(_) => {
                                let _ = write_json(stream, 400, r#"{"error":"invalid body"}"#);
                                return;
                            }
                        };
                        let mut bytes = Vec::new();
                        if let Some(data) = parsed.data {
                            bytes.extend_from_slice(data.as_bytes());
                        } else if let Some(text) = parsed.text {
                            bytes.extend_from_slice(text.as_bytes());
                            if parsed.enter.unwrap_or(false) {
                                bytes.push(b'\r');
                            }
                        }
                        match hub.send_input(tab_id, &bytes) {
                            Ok(()) => {
                                let _ = write_json(stream, 200, r#"{"ok":true}"#);
                            }
                            Err(err) => {
                                let body = serde_json::json!({ "error": err }).to_string();
                                let _ = write_json(stream, 404, &body);
                            }
                        }
                    }
                    ("POST", Some("focus"), None) => {
                        hub.emit_command(RemoteCommand::FocusTab { tab_id });
                        let _ = write_json(stream, 200, r#"{"ok":true}"#);
                    }
                    ("DELETE", None, None) => {
                        hub.emit_command(RemoteCommand::CloseTab { tab_id });
                        let _ = write_json(stream, 200, r#"{"ok":true}"#);
                    }
                    _ => {
                        let _ = write_json(stream, 404, r#"{"error":"not found"}"#);
                    }
                }
            } else {
                let _ = write_json(stream, 404, r#"{"error":"not found"}"#);
            }
        }
    }
}

/// Replays already-read HTTP upgrade bytes to `tungstenite::accept`, then streams directly.
struct PrefixStream {
    prefix: Vec<u8>,
    offset: usize,
    stream: TcpStream,
}

impl Read for PrefixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.offset < self.prefix.len() {
            let n = (self.prefix.len() - self.offset).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.offset..self.offset + n]);
            self.offset += n;
            return Ok(n);
        }
        self.stream.read(buf)
    }
}

impl Write for PrefixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum WsClientMsg {
    #[serde(rename = "subscribe_tab")]
    SubscribeTab { tab_id: u64 },
    #[serde(rename = "input")]
    Input { tab_id: u64, data: String },
    #[serde(rename = "input_b64")]
    InputB64 { tab_id: u64, data_b64: String },
    #[serde(rename = "ping")]
    Ping,
}

fn handle_websocket(
    stream: TcpStream,
    raw_head: Vec<u8>,
    hub: Arc<RemoteHub>,
    stop: Arc<AtomicBool>,
) {
    let prefix = PrefixStream {
        prefix: raw_head,
        offset: 0,
        stream,
    };
    let mut ws = match tungstenite::accept(prefix) {
        Ok(ws) => ws,
        Err(err) => {
            tracing::debug!(%err, "websocket handshake failed");
            return;
        }
    };
    let _ = ws
        .get_mut()
        .stream
        .set_read_timeout(Some(Duration::from_millis(50)));
    let _ = ws
        .get_mut()
        .stream
        .set_write_timeout(Some(Duration::from_secs(5)));

    let (client_id, rx) = hub.add_ws_client();
    let mut subscribed_tab: Option<u64> = None;
    let mut last_rev: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        // 1. Flush any queued server -> client events first.
        let mut closed = false;
        loop {
            match rx.try_recv() {
                Ok(event) => {
                    let text = match event {
                        WsEvent::State(json) | WsEvent::Screen(json) => (*json).clone(),
                        WsEvent::Alert {
                            tab_id,
                            summary,
                            body,
                        } => serde_json::json!({
                            "type": "alert",
                            "tab_id": tab_id,
                            "summary": summary,
                            "body": body,
                        })
                        .to_string(),
                    };
                    if ws.send(Message::Text(text.into())).is_err() {
                        closed = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            break;
        }

        // 2. Push real parsed Term grid updates whenever the subscribed tab changed.
        if let Some(tab_id) = subscribed_tab
            && let Some(rev) = hub.tab_rev(tab_id)
            && rev != last_rev
        {
            if let Some((cols, rows, new_rev, html, text)) = hub.tab_screen(tab_id) {
                last_rev = new_rev;
                let payload = serde_json::json!({
                    "type": "screen",
                    "tab_id": tab_id,
                    "cols": cols,
                    "rows": rows,
                    "html": html,
                    "text": text,
                })
                .to_string();
                if ws.send(Message::Text(payload.into())).is_err() {
                    break;
                }
            }
        }

        // 3. Poll incoming client frames (50 ms read timeout keeps latency snappy and CPU idle).
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Ok(msg) = serde_json::from_str::<WsClientMsg>(&text) {
                    match msg {
                        WsClientMsg::SubscribeTab { tab_id } => {
                            subscribed_tab = Some(tab_id);
                            last_rev = hub.subscribe_ws_tab(client_id, tab_id).unwrap_or(0);
                        }
                        WsClientMsg::Input { tab_id, data } => {
                            let _ = hub.send_input(tab_id, data.as_bytes());
                        }
                        WsClientMsg::InputB64 { tab_id, data_b64 } => {
                            use base64::Engine;
                            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data_b64.as_bytes()) {
                                let _ = hub.send_input(tab_id, &bytes);
                            }
                        }
                        WsClientMsg::Ping => {
                            if ws
                                .send(Message::Text(r#"{"type":"pong"}"#.into()))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }
            Ok(Message::Ping(data)) => {
                if ws.send(Message::Pong(data)).is_err() {
                    break;
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }

    hub.remove_ws_client(client_id);
    let _ = ws.close(None);
}

fn expand_home(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

fn write_static(
    stream: &mut TcpStream,
    content_type: &str,
    body: &[u8],
    is_sw: bool,
) -> io::Result<()> {
    let extra = if is_sw {
        "Service-Worker-Allowed: /\r\nCache-Control: no-cache\r\n"
    } else {
        "Cache-Control: no-cache\r\n"
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn write_json(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{RemoteAvailableAgent, RemoteLimitInfo, RemoteStateSnapshot, RemoteTabInfo};
    use std::sync::Mutex;

    fn http_post(port: u16, path: &str, token: Option<&str>, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let status = resp
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let body = resp.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        (status, body)
    }

    fn http_get_bytes(port: u16, path: &str, token: Option<&str>) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Connection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let sep = find_header_end(&resp).unwrap();
        let head = String::from_utf8_lossy(&resp[..sep]);
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, resp[sep + 4..].to_vec())
    }

    fn http_get(port: u16, path: &str, token: Option<&str>) -> (u16, String) {
        let (status, body) = http_get_bytes(port, path, token);
        (status, String::from_utf8(body).unwrap())
    }

    #[test]
    fn serves_pwa_shell_and_enforces_token_on_api_and_ws() {
        let dir = std::env::temp_dir().join(format!("rustty-http-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cmds = Arc::new(Mutex::new(Vec::new()));
        let cmds_cb = Arc::clone(&cmds);
        let hub = RemoteHub::for_test(dir.clone(), move |cmd| {
            cmds_cb.lock().unwrap().push(cmd);
        });
        hub.update_state(RemoteStateSnapshot {
            host: "devbox".to_string(),
            tabs: vec![RemoteTabInfo {
                id: 7,
                index: 0,
                title: "Claude Code".to_string(),
                agent: Some("claude".to_string()),
                agent_color: Some("#D97757".to_string()),
                cwd: Some("/tmp/repo".to_string()),
                status: "working".to_string(),
                progress: Some(42),
                active: true,
            }],
            limits: vec![RemoteLimitInfo {
                id: "claude".to_string(),
                label: "Claude".to_string(),
                percent: 84,
                color: "#D97757".to_string(),
                hint: None,
                sub_percent: Some(72),
                sub_label: Some("5h".to_string()),
                agent: Some("claude".to_string()),
            }],
            available_agents: vec![RemoteAvailableAgent {
                id: "claude".to_string(),
                label: "Claude".to_string(),
                color: "#d97757".to_string(),
            }],
            vapid_public_key: String::new(),
            push_subscribers: 0,
        });

        let stop = Arc::new(AtomicBool::new(false));
        let (listener, port) = bind_localhost(0).unwrap();
        let handle = spawn_accept_loop(listener, Arc::clone(&hub), Arc::clone(&stop));
        let token = hub.token();

        // Static assets load without auth
        let (st, html) = http_get(port, "/", None);
        assert_eq!(st, 200);
        assert!(html.contains("Rustty"));
        let (st, sw) = http_get(port, "/sw.js", None);
        assert_eq!(st, 200);
        assert!(sw.contains("push"));
        let (st, icon192) = http_get_bytes(port, "/icon-192.png", None);
        assert_eq!(st, 200);
        assert!(icon192.starts_with(b"\x89PNG"));
        let (st, mask192) = http_get_bytes(port, "/icon-maskable-192.png", None);
        assert_eq!(st, 200);
        assert!(mask192.starts_with(b"\x89PNG"));
        let (st, mask512) = http_get_bytes(port, "/icon-maskable-512.png", None);
        assert_eq!(st, 200);
        assert!(mask512.starts_with(b"\x89PNG"));
        let (st, health) = http_get(port, "/api/health", None);
        assert_eq!(st, 200);
        assert!(health.contains("rustty"));

        // API enforces token
        assert_eq!(http_get(port, "/api/state", None).0, 401);
        assert_eq!(http_get(port, "/api/state", Some("wrong")).0, 401);
        let (st, state_json) = http_get(port, "/api/state", Some(&token));
        assert_eq!(st, 200);
        assert!(state_json.contains("Claude Code"));
        assert!(state_json.contains("devbox"));
        assert!(state_json.contains("available_agents"));

        // POST /api/tabs rejects uninstalled agents and accepts installed ones / plain shell.
        assert_eq!(http_post(port, "/api/tabs", Some(&token), r#"{"agent":"kiro"}"#).0, 400);
        assert_eq!(http_post(port, "/api/tabs", Some(&token), r#"{"agent":"claude"}"#).0, 202);
        assert_eq!(http_post(port, "/api/tabs", Some(&token), r#"{}"#).0, 202);

        // WebSocket connects with token and receives state immediately
        let ws_url = format!("ws://127.0.0.1:{port}/api/ws?token={token}");
        let (mut ws, _) = tungstenite::connect(ws_url).expect("ws connect");
        let first = ws.read().expect("initial state");
        assert!(first.to_text().unwrap().contains("Claude Code"));
        ws.send(Message::Text(r#"{"type":"ping"}"#.into())).unwrap();
        let pong = ws.read().expect("pong");
        assert!(pong.to_text().unwrap().contains("pong"));
        let _ = ws.close(None);

        stop.store(true, Ordering::Release);
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
