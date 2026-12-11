//! RFC 6455 WebSocket Reverse-RPC client (`ws://` and `wss://` via Windows SChannel).
//!
//! Preserves exact protocol compatibility with `civ6-ai-server`:
//! - Custom `Authorization: Bearer <token>` and optional BYOK headers.
//! - Win32 TCP keepalive (`SIO_KEEPALIVE_VALS`: 30s idle / 5s interval).
//! - Clean intentional shutdown (no false fatal error on user stop).
//! - Loud `ServerFatalError` on `kind == "fatal_error"` or abnormal close codes (e.g. 1011).

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use native_tls::TlsConnector;
use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::client::{client_with_config, IntoClientRequest};
use tungstenite::http::header::{HeaderName, HeaderValue};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use url::Url;

const WS_GZIP_THRESHOLD: usize = 2048;
const MAX_WS_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const WS_COMPRESS_HEADER: &str = "X-CivAI-WS-Compress";
const DEFAULT_WS_HEARTBEAT_IDLE: Duration = Duration::from_secs(25);
const DEFAULT_WS_HEARTBEAT_GRACE: Duration = Duration::from_secs(20);
const WS_READ_POLL_SLICE: Duration = Duration::from_millis(35);

use windows_sys::Win32::Networking::WinSock::{SIO_KEEPALIVE_VALS, SOCKET};

extern "system" {
    fn WSAIoctl(
        s: SOCKET,
        dwIoControlCode: u32,
        lpvInBuffer: *const std::ffi::c_void,
        cbInBuffer: u32,
        lpvOutBuffer: *mut std::ffi::c_void,
        cbOutBuffer: u32,
        lpcbBytesReturned: *mut u32,
        lpOverlapped: *mut std::ffi::c_void,
        lpCompletionRoutine: *const std::ffi::c_void,
    ) -> i32;
}

#[derive(Debug, Clone)]
pub enum WsError {
    Transport(String),
    Fatal(String),
}

impl std::fmt::Display for WsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsError::Transport(s) | WsError::Fatal(s) => write!(f, "{s}"),
        }
    }
}

#[repr(C)]
struct TcpKeepAlive {
    onoff: u32,
    keepalivetime: u32,
    keepaliveinterval: u32,
}

fn enable_win32_tcp_keepalive(stream: &TcpStream) {
    let ka = TcpKeepAlive {
        onoff: 1,
        keepalivetime: 30_000,
        keepaliveinterval: 5_000,
    };
    let mut returned: u32 = 0;
    unsafe {
        let _ = WSAIoctl(
            stream.as_raw_socket() as SOCKET,
            SIO_KEEPALIVE_VALS,
            &ka as *const TcpKeepAlive as *const _,
            std::mem::size_of::<TcpKeepAlive>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        );
    }
}

pub struct WebSocketCloseHandle {
    closed: Arc<AtomicBool>,
    retry_now: Arc<AtomicBool>,
    human_turn_ended: Arc<AtomicBool>,
    raw_tcp: Mutex<Option<TcpStream>>,
}

impl WebSocketCloseHandle {
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.raw_tcp.lock() {
            if let Some(s) = guard.take() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn request_retry_now(&self) {
        self.retry_now.store(true, Ordering::SeqCst);
    }

    pub fn take_retry_now(&self) -> bool {
        self.retry_now.swap(false, Ordering::SeqCst)
    }

    pub fn notify_human_turn_ended(&self) {
        self.human_turn_ended.store(true, Ordering::SeqCst);
    }

    pub fn take_human_turn_ended(&self) -> bool {
        self.human_turn_ended.swap(false, Ordering::SeqCst)
    }
}

pub struct WebSocketClient {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    close_handle: Arc<WebSocketCloseHandle>,
    supports_gzip: bool,
    heartbeat_idle: Duration,
    heartbeat_grace: Duration,
    last_rx: Instant,
    awaiting_pong_since: Option<Instant>,
}

impl WebSocketClient {
    pub fn connect(
        url_str: &str,
        headers: &[(String, String)],
        connect_timeout: Duration,
    ) -> Result<Self, WsError> {
        let parsed = Url::parse(url_str)
            .map_err(|e| WsError::Transport(format!("Invalid WebSocket URL: {e}")))?;
        let scheme = parsed.scheme();
        if scheme != "ws" && scheme != "wss" {
            return Err(WsError::Transport(format!(
                "Unsupported WebSocket scheme: {scheme}"
            )));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| WsError::Transport("WebSocket URL missing host".to_string()))?;
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| WsError::Transport("WebSocket URL missing port".to_string()))?;

        let mut addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|e| WsError::Transport(format!("DNS resolve {host}:{port} failed: {e}")))?
            .collect();
        // Many home networks advertise IPv6 but cannot route it; try IPv4 first and cap each
        // attempt so one dead address cannot eat the whole reconnect budget.
        addrs.sort_by_key(|a| a.is_ipv6());
        let per_addr_timeout = if addrs.len() > 1 {
            connect_timeout.min(Duration::from_secs(6))
        } else {
            connect_timeout
        };
        let mut last_err: Option<io::Error> = None;
        let mut tcp_opt: Option<TcpStream> = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, per_addr_timeout) {
                Ok(s) => {
                    tcp_opt = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp_opt.ok_or_else(|| {
            WsError::Transport(format!(
                "Connect {host}:{port} failed: {}",
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no addresses".into())
            ))
        })?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(connect_timeout));
        let _ = tcp.set_write_timeout(Some(connect_timeout));
        enable_win32_tcp_keepalive(&tcp);

        let tcp_for_close = tcp.try_clone().ok();
        let stream = if scheme == "wss" {
            let connector = TlsConnector::new()
                .map_err(|e| WsError::Transport(format!("TLS init failed: {e}")))?;
            let tls = connector
                .connect(host, tcp)
                .map_err(|e| WsError::Transport(format!("TLS handshake failed: {e}")))?;
            MaybeTlsStream::NativeTls(tls)
        } else {
            MaybeTlsStream::Plain(tcp)
        };

        let mut req = url_str
            .into_client_request()
            .map_err(|e| WsError::Transport(format!("Build WS request failed: {e}")))?;
        let mut has_compress_hdr = false;
        for (k, v) in headers {
            if !v.is_empty() {
                if k.eq_ignore_ascii_case(WS_COMPRESS_HEADER) {
                    has_compress_hdr = true;
                }
                let name = HeaderName::from_bytes(k.as_bytes())
                    .map_err(|e| WsError::Transport(format!("Invalid header {k}: {e}")))?;
                let val = HeaderValue::from_str(v)
                    .map_err(|e| WsError::Transport(format!("Invalid header value: {e}")))?;
                req.headers_mut().insert(name, val);
            }
        }
        if !has_compress_hdr {
            req.headers_mut().insert(
                HeaderName::from_static("x-civai-ws-compress"),
                HeaderValue::from_static("gzip"),
            );
        }

        let mut cfg = WebSocketConfig::default();
        cfg.max_message_size = Some(64 * 1024 * 1024);
        cfg.max_frame_size = Some(64 * 1024 * 1024);

        let (mut ws, resp) = client_with_config(req, stream, Some(cfg)).map_err(|e| match e {
            // Keep the server's rejection reason (e.g. "Token quota exhausted") instead of a bare "403 Forbidden".
            tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r)) => {
                let body = r
                    .body()
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(b).trim().to_string())
                    .unwrap_or_default();
                WsError::Transport(format!(
                    "WebSocket upgrade failed: HTTP {}: {}",
                    r.status().as_u16(),
                    if body.is_empty() { r.status().canonical_reason().unwrap_or("") } else { body.as_str() }
                ))
            }
            other => WsError::Transport(format!("WebSocket upgrade failed: {other}")),
        })?;
        let supports_gzip = resp
            .headers()
            .get("x-civai-ws-compress")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').any(|p| p.trim().eq_ignore_ascii_case("gzip")))
            .unwrap_or(false);

        // Use bounded read slice so silent half-open proxy/Wi-Fi drops trigger an active
        // WebSocket Ping/Pong liveness check and client control frames (e.g. retry_now) flush promptly.
        let read_slice = DEFAULT_WS_HEARTBEAT_IDLE.min(WS_READ_POLL_SLICE);
        match ws.get_mut() {
            MaybeTlsStream::Plain(s) => {
                let _ = s.set_read_timeout(Some(read_slice));
                let _ = s.set_write_timeout(Some(Duration::from_secs(45)));
            }
            MaybeTlsStream::NativeTls(tls) => {
                let _ = tls.get_ref().set_read_timeout(Some(read_slice));
                let _ = tls.get_ref().set_write_timeout(Some(Duration::from_secs(45)));
            }
            _ => {}
        }

        Ok(Self {
            ws,
            close_handle: Arc::new(WebSocketCloseHandle {
                closed: Arc::new(AtomicBool::new(false)),
                retry_now: Arc::new(AtomicBool::new(false)),
                human_turn_ended: Arc::new(AtomicBool::new(false)),
                raw_tcp: Mutex::new(tcp_for_close),
            }),
            supports_gzip,
            heartbeat_idle: DEFAULT_WS_HEARTBEAT_IDLE,
            heartbeat_grace: DEFAULT_WS_HEARTBEAT_GRACE,
            last_rx: Instant::now(),
            awaiting_pong_since: None,
        })
    }

    pub fn set_heartbeat_timeouts(&mut self, idle: Duration, grace: Duration) {
        self.heartbeat_idle = idle;
        self.heartbeat_grace = grace;
        let read_slice = idle.min(WS_READ_POLL_SLICE);
        match self.ws.get_mut() {
            MaybeTlsStream::Plain(s) => {
                let _ = s.set_read_timeout(Some(read_slice));
            }
            MaybeTlsStream::NativeTls(tls) => {
                let _ = tls.get_ref().set_read_timeout(Some(read_slice));
            }
            _ => {}
        }
    }

    pub fn close_handle(&self) -> Arc<WebSocketCloseHandle> {
        Arc::clone(&self.close_handle)
    }

    pub fn supports_gzip(&self) -> bool {
        self.supports_gzip
    }

    pub fn send_json(&mut self, obj: &Value) -> Result<(), WsError> {
        let text = serde_json::to_string(obj)
            .map_err(|e| WsError::Transport(format!("JSON encode failed: {e}")))?;
        if self.supports_gzip && text.len() >= WS_GZIP_THRESHOLD {
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            if enc.write_all(text.as_bytes()).is_ok() {
                if let Ok(comp) = enc.finish() {
                    if comp.len() < text.len() {
                        return self
                            .ws
                            .send(Message::Binary(comp))
                            .map_err(|e| WsError::Transport(format!("WS send failed: {e}")));
                    }
                }
            }
        }
        self.ws
            .send(Message::Text(text))
            .map_err(|e| WsError::Transport(format!("WS send failed: {e}")))
    }

    pub fn recv_message(&mut self) -> Result<Option<String>, WsError> {
        loop {
            if self.close_handle.is_closed() {
                return Ok(None);
            }
            if self.close_handle.take_retry_now() {
                let _ = self.send_json(&json!({"kind": "client_control", "action": "retry_now"}));
            }
            if self.close_handle.take_human_turn_ended() {
                let _ = self.send_json(&json!({"kind": "client_control", "action": "human_turn_ended"}));
            }
            match self.ws.read() {
                Ok(Message::Text(txt)) => {
                    self.last_rx = Instant::now();
                    self.awaiting_pong_since = None;
                    return Ok(Some(txt));
                }
                Ok(Message::Binary(bin)) => {
                    self.last_rx = Instant::now();
                    self.awaiting_pong_since = None;
                    if bin.len() >= 2 && bin[0] == 0x1f && bin[1] == 0x8b {
                        let mut decoder =
                            GzDecoder::new(&bin[..]).take((MAX_WS_DECOMPRESSED_BYTES + 1) as u64);
                        let mut out = Vec::new();
                        decoder
                            .read_to_end(&mut out)
                            .map_err(|e| WsError::Transport(format!("Invalid gzip WS frame: {e}")))?;
                        if out.len() > MAX_WS_DECOMPRESSED_BYTES {
                            return Err(WsError::Transport(
                                "Oversized decompressed WebSocket message".to_string(),
                            ));
                        }
                        let s = String::from_utf8(out).map_err(|e| {
                            WsError::Transport(format!("Invalid UTF-8 gzip frame: {e}"))
                        })?;
                        return Ok(Some(s));
                    }
                    let s = String::from_utf8(bin)
                        .map_err(|e| WsError::Transport(format!("Invalid UTF-8 binary frame: {e}")))?;
                    return Ok(Some(s));
                }
                Ok(Message::Ping(payload)) => {
                    self.last_rx = Instant::now();
                    self.awaiting_pong_since = None;
                    let _ = self.ws.send(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {
                    self.last_rx = Instant::now();
                    self.awaiting_pong_since = None;
                    continue;
                }
                Ok(Message::Close(frame)) => {
                    self.awaiting_pong_since = None;
                    let code = frame.as_ref().map(|f| u16::from(f.code));
                    self.close();
                    if let Some(c) = code {
                        if matches!(c, 1001 | 1006 | 1012 | 1013 | 4012 | 4013) {
                            return Err(WsError::Transport(format!(
                                "Server draining or reloading (close code {c})"
                            )));
                        }
                        if c != 1000 {
                            return Err(WsError::Fatal(format!(
                                "Server closed connection with error code {c}"
                            )));
                        }
                    }
                    return Ok(None);
                }
                Err(tungstenite::Error::Io(ref io_err))
                    if io_err.kind() == io::ErrorKind::TimedOut
                        || io_err.kind() == io::ErrorKind::WouldBlock =>
                {
                    if self.close_handle.is_closed() {
                        return Ok(None);
                    }
                    if self.close_handle.take_retry_now() {
                        let _ = self.send_json(&json!({"kind": "client_control", "action": "retry_now"}));
                    }
                    if self.close_handle.take_human_turn_ended() {
                        let _ = self.send_json(&json!({"kind": "client_control", "action": "human_turn_ended"}));
                    }
                    if let Some(sent) = self.awaiting_pong_since {
                        if sent.elapsed() >= self.heartbeat_grace {
                            return Err(WsError::Transport(
                                "WebSocket heartbeat timed out (no pong from server)".to_string(),
                            ));
                        }
                        continue;
                    }
                    if self.last_rx.elapsed() >= self.heartbeat_idle {
                        self.ws
                            .send(Message::Ping(b"hb".to_vec()))
                            .map_err(|e| WsError::Transport(format!("WS heartbeat ping failed: {e}")))?;
                        self.awaiting_pong_since = Some(Instant::now());
                    }
                    continue;
                }
                Err(e) => {
                    if self.close_handle.is_closed() {
                        return Ok(None);
                    }
                    return Err(WsError::Transport(format!("WebSocket connection closed: {e}")));
                }
            }
        }
    }

    pub fn run_rpc_loop<H, E>(&mut self, mut handler: H, mut on_event: E) -> Result<(), WsError>
    where
        H: FnMut(&str, &Value) -> Result<Value, (String, String)>,
        E: FnMut(&Value),
    {
        let res = (|| -> Result<(), WsError> {
            while !self.close_handle.is_closed() {
                let Some(raw) = self.recv_message()? else {
                    break;
                };
                let msg: Value = serde_json::from_str(&raw)
                    .map_err(|e| WsError::Transport(format!("Invalid server JSON: {e}")))?;
                let kind = msg.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "event" => {
                        let payload = msg.get("payload").cloned().unwrap_or_else(|| json!({}));
                        on_event(&payload);
                    }
                    "fatal_error" => {
                        let err = msg.get("error").cloned().unwrap_or_else(|| json!({}));
                        let etype = err
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("ServerError")
                            .to_string();
                        let emsg = err
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        on_event(&json!({
                            "kind": "fatal_error",
                            "error_type": etype,
                            "message": emsg,
                        }));
                        let full = if emsg.is_empty() {
                            etype
                        } else {
                            format!("{etype}: {emsg}")
                        };
                        return Err(WsError::Fatal(full));
                    }
                    "rpc_request" => {
                        let req_id = msg.get("id").cloned().unwrap_or(Value::Null);
                        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                        let resp = match handler(method, &params) {
                            Ok(result) => json!({
                                "kind": "rpc_response",
                                "id": req_id,
                                "ok": true,
                                "result": result,
                            }),
                            Err((etype, emsg)) => json!({
                                "kind": "rpc_response",
                                "id": req_id,
                                "ok": false,
                                "error": {"type": etype, "message": emsg},
                            }),
                        };
                        self.send_json(&resp)?;
                    }
                    _ => {}
                }
            }
            Ok(())
        })();
        self.close();
        res
    }

    pub fn close(&mut self) {
        if !self.close_handle.closed.swap(true, Ordering::SeqCst) {
            let _ = self.ws.close(None);
        }
        self.close_handle.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use tungstenite::accept;
    use tungstenite::protocol::frame::coding::CloseCode;
    use tungstenite::protocol::CloseFrame;

    #[test]
    fn ws_large_payload_rpc_and_abnormal_1011_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let big = "A".repeat(1_200_000);
        let big_srv = big.clone();

        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut ws = accept(sock).unwrap();
            // 1. Send >1MB RPC request & verify client response
            ws.send(Message::Text(
                json!({"kind": "rpc_request", "id": "r1", "method": "echo", "params": {"blob": big_srv}})
                    .to_string(),
            ))
            .unwrap();
            let reply = ws.read().unwrap().into_text().unwrap();
            let v: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(v["ok"], Value::Bool(true));
            assert_eq!(v["result"]["len"], json!(1_200_000));

            // 2. Send abnormal 1011 close
            ws.close(Some(CloseFrame {
                code: CloseCode::Error,
                reason: "boom".into(),
            }))
            .unwrap();
            let _ = ws.read();
        });

        let mut client = WebSocketClient::connect(
            &format!("ws://127.0.0.1:{port}/v1/session"),
            &[("Authorization".into(), "Bearer test_tok".into())],
            Duration::from_secs(3),
        )
        .unwrap();

        let res = client.run_rpc_loop(
            |method, params| {
                assert_eq!(method, "echo");
                let len = params["blob"].as_str().unwrap().len();
                Ok(json!({"len": len}))
            },
            |_ev| {},
        );
        match res {
            Err(WsError::Fatal(msg)) => assert!(msg.contains("1011"), "unexpected msg: {msg}"),
            other => panic!("Expected Fatal(1011), got {other:?}"),
        }
        srv.join().unwrap();
    }

    #[test]
    fn ws_gzip_negotiated_roundtrip_over_binary_frames() {
        use tungstenite::accept_hdr;
        use tungstenite::handshake::server::{Request, Response};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let big = "civ6-snapshot-chunk-".repeat(8_000);
        let big_srv = big.clone();

        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut saw_hdr = false;
            let mut ws = accept_hdr(sock, |req: &Request, mut resp: Response| {
                if let Some(v) = req.headers().get("x-civai-ws-compress") {
                    if v.to_str().unwrap_or("").eq_ignore_ascii_case("gzip") {
                        saw_hdr = true;
                        resp.headers_mut().insert(
                            HeaderName::from_static("x-civai-ws-compress"),
                            HeaderValue::from_static("gzip"),
                        );
                    }
                }
                Ok(resp)
            })
            .unwrap();
            assert!(saw_hdr, "client must advertise X-CivAI-WS-Compress: gzip");

            // Send server->client gzipped Binary RPC request
            let req_text = json!({
                "kind": "rpc_request",
                "id": "gz1",
                "method": "echo",
                "params": {"blob": big_srv}
            })
            .to_string();
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(req_text.as_bytes()).unwrap();
            let comp = enc.finish().unwrap();
            assert!(comp.len() < req_text.len() / 10);
            ws.send(Message::Binary(comp)).unwrap();

            // Verify client->server large response arrived gzip-compressed as Binary frame
            let msg = ws.read().unwrap();
            let bin = match msg {
                Message::Binary(b) => b,
                other => panic!("Expected gzip Binary reply, got {other:?}"),
            };
            assert!(bin.len() >= 2 && bin[0] == 0x1f && bin[1] == 0x8b);
            assert!(bin.len() < big_srv.len() / 10);
            let mut dec = GzDecoder::new(&bin[..]);
            let mut decoded = String::new();
            dec.read_to_string(&mut decoded).unwrap();
            let v: Value = serde_json::from_str(&decoded).unwrap();
            assert_eq!(v["ok"], Value::Bool(true));
            assert_eq!(v["result"]["echo"].as_str().unwrap().len(), big_srv.len());

            ws.close(None).unwrap();
            let _ = ws.read();
        });

        let mut client = WebSocketClient::connect(
            &format!("ws://127.0.0.1:{port}/v1/session"),
            &[("Authorization".into(), "Bearer test_gz".into())],
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(client.supports_gzip());

        let res = client.run_rpc_loop(
            |_method, params| Ok(json!({"echo": params["blob"]})),
            |_ev| {},
        );
        assert!(res.is_ok(), "unexpected error: {res:?}");
        srv.join().unwrap();
    }

    #[test]
    fn ws_heartbeat_recovers_on_pong_and_detects_silent_half_open_drop() {
        // Part 1: silent blackhole server ignores client Ping -> client detects dead socket promptly
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let _ws = accept(sock).unwrap();
            // Intentionally never read/pong to simulate a dead proxy/NAT tunnel
            thread::sleep(Duration::from_millis(700));
        });
        let mut client = WebSocketClient::connect(
            &format!("ws://127.0.0.1:{port}/v1/session"),
            &[("Authorization".into(), "Bearer hb".into())],
            Duration::from_secs(3),
        )
        .unwrap();
        client.set_heartbeat_timeouts(Duration::from_millis(120), Duration::from_millis(100));
        let err = client.recv_message().unwrap_err();
        assert!(
            matches!(&err, WsError::Transport(m) if m.contains("heartbeat timed out")),
            "expected heartbeat timeout transport error, got {err:?}"
        );
        srv.join().unwrap();

        // Part 2: server sends Close 1012 (Service Restart) -> classified as retryable Transport
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let srv2 = thread::spawn(move || {
            let (sock, _) = listener2.accept().unwrap();
            let mut ws = accept(sock).unwrap();
            ws.close(Some(CloseFrame {
                code: CloseCode::Restart,
                reason: "gateway restart".into(),
            }))
            .unwrap();
            let _ = ws.read();
        });
        let mut client2 = WebSocketClient::connect(
            &format!("ws://127.0.0.1:{port2}/v1/session"),
            &[("Authorization".into(), "Bearer rc".into())],
            Duration::from_secs(3),
        )
        .unwrap();
        let err2 = client2.recv_message().unwrap_err();
        assert!(
            matches!(&err2, WsError::Transport(m) if m.contains("1012")),
            "close code 1012 must be retryable Transport, got {err2:?}"
        );
        srv2.join().unwrap();
    }

    #[test]
    fn ws_retry_now_sends_client_control_frame_and_4013_is_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut ws = accept(sock).unwrap();
            let txt = ws.read().unwrap().into_text().unwrap();
            let v: Value = serde_json::from_str(&txt).unwrap();
            assert_eq!(v["kind"], "client_control");
            assert_eq!(v["action"], "retry_now");
            ws.close(Some(CloseFrame {
                code: CloseCode::from(4013),
                reason: "balance wait".into(),
            }))
            .unwrap();
            let _ = ws.read();
        });
        let mut client = WebSocketClient::connect(
            &format!("ws://127.0.0.1:{port}/v1/session"),
            &[("Authorization".into(), "Bearer rn".into())],
            Duration::from_secs(3),
        )
        .unwrap();
        let ch = client.close_handle();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            ch.request_retry_now();
        });
        let err = client.recv_message().unwrap_err();
        assert!(
            matches!(&err, WsError::Transport(m) if m.contains("4013")),
            "close code 4013 must be retryable Transport, got {err:?}"
        );
        srv.join().unwrap();
    }
}
