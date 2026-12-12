//! FireTuner TCP client (`127.0.0.2:4318`) with fail-fast Lua execution, frame-safe drain, & GB18030 fallback.

use encoding_rs::GB18030;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_TUNER_HOST: &str = "127.0.0.2";
pub const DEFAULT_TUNER_PORT: u16 = 4318;
pub const DEFAULT_TUNER_TIMEOUT: Duration = Duration::from_secs(30);

/// Abstract trait so `local_queries`, `local_executors`, and `rpc_guard` can be tested with mocks.
pub trait TunerExec: Send {
    fn states(&self) -> &BTreeMap<i32, String>;
    fn execute_with_timeout(
        &mut self,
        code: &str,
        context: &str,
        timeout: Option<Duration>,
    ) -> Result<Vec<String>, String>;

    fn execute(&mut self, code: &str, context: &str) -> Result<Vec<String>, String> {
        self.execute_with_timeout(code, context, None)
    }

    fn execute_gc(&mut self, code: &str) -> Result<Vec<String>, String> {
        self.execute(code, "GameCore_Tuner")
    }
}

pub struct Tuner {
    stream: TcpStream,
    buf: Vec<u8>,
    timeout: Duration,
    pub identity: String,
    pub states: BTreeMap<i32, String>,
    aborted: Arc<Mutex<bool>>,
}

impl Tuner {
    pub fn connect_default() -> Result<Self, String> {
        Self::connect(DEFAULT_TUNER_HOST, DEFAULT_TUNER_PORT, DEFAULT_TUNER_TIMEOUT)
    }

    pub fn connect(host: &str, port: u16, timeout: Duration) -> Result<Self, String> {
        let addr: SocketAddr = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("FireTuner address resolve failed: {e}"))?
            .next()
            .ok_or_else(|| format!("FireTuner address {host}:{port} resolved to empty"))?;
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("FireTuner connect {host}:{port} failed: {e}"))?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| format!("set_read_timeout failed: {e}"))?;
        stream
            .set_write_timeout(Some(timeout))
            .map_err(|e| format!("set_write_timeout failed: {e}"))?;

        let mut tuner = Self {
            stream,
            buf: Vec::with_capacity(8192),
            timeout,
            identity: String::new(),
            states: BTreeMap::new(),
            aborted: Arc::new(Mutex::new(false)),
        };
        tuner.drain(Duration::from_millis(20));
        tuner.send_frame(4, "APP:")?;
        let (_, ident) = tuner.recv_frame(Duration::from_secs(8))?;
        tuner.identity = ident;
        tuner.refresh_states()?;
        Ok(tuner)
    }

    pub fn abort_handle(&self) -> Result<TcpStream, String> {
        self.stream
            .try_clone()
            .map_err(|e| format!("clone tuner socket failed: {e}"))
    }

    pub fn close(&mut self) {
        if let Ok(mut ab) = self.aborted.lock() {
            *ab = true;
        }
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// Instant non-blocking frame-aligned drain: discards any stale frames already queued in the
    /// OS socket buffer without paying a 5-15ms blocking timeout on every single FireTuner command.
    fn drain_nonblocking(&mut self) {
        if self.stream.set_nonblocking(true).is_err() {
            return;
        }
        let mut tmp = [0u8; 65536];
        let mut total_read = 0usize;
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    total_read += n;
                    if total_read >= 2 * 1024 * 1024 {
                        break;
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        let _ = self.stream.set_nonblocking(false);
        let _ = self.stream.set_read_timeout(Some(self.timeout));
        // Discard only complete stale frames so framing never desyncs.
        while self.buf.len() >= 8 {
            let length = u32::from_le_bytes([
                self.buf[0],
                self.buf[1],
                self.buf[2],
                self.buf[3],
            ]) as usize;
            if length == 0 || length > 16 * 1024 * 1024 || self.buf.len() < 8 + length {
                break;
            }
            self.buf.drain(..8 + length);
        }
    }

    /// Frame-aligned drain: only discards complete FireTuner frames so stream framing never desyncs.
    fn drain(&mut self, initial_wait: Duration) {
        let mut wait = initial_wait;
        loop {
            match self.recv_frame(wait) {
                Ok(_) => {
                    wait = Duration::from_millis(5);
                }
                Err(_) => break,
            }
        }
        let _ = self.stream.set_read_timeout(Some(self.timeout));
    }

    fn send_frame(&mut self, tag: i32, text: &str) -> Result<(), String> {
        let mut payload = Vec::with_capacity(text.len() + 1);
        payload.extend_from_slice(text.as_bytes());
        payload.push(0);
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        header[4..8].copy_from_slice(&tag.to_le_bytes());
        self.stream
            .write_all(&header)
            .and_then(|_| self.stream.write_all(&payload))
            .map_err(|e| format!("FireTuner send failed: {e}"))
    }

    fn recv_frame(&mut self, timeout: Duration) -> Result<(i32, String), String> {
        let deadline = Instant::now() + timeout;
        let mut tmp = [0u8; 65536];
        loop {
            if self.buf.len() >= 8 {
                let length = u32::from_le_bytes([
                    self.buf[0],
                    self.buf[1],
                    self.buf[2],
                    self.buf[3],
                ]) as usize;
                let tag = i32::from_le_bytes([
                    self.buf[4],
                    self.buf[5],
                    self.buf[6],
                    self.buf[7],
                ]);
                if length == 0 || length > 16 * 1024 * 1024 {
                    return Err(format!("Invalid FireTuner frame length {length}"));
                }
                if self.buf.len() >= 8 + length {
                    let mut raw = self.buf[8..8 + length].to_vec();
                    self.buf.drain(..8 + length);
                    while raw.last() == Some(&0) {
                        raw.pop();
                    }
                    let decoded = decode_tuner_bytes(&raw);
                    return Ok((tag, decoded));
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("FireTuner response timed out".to_string());
            }
            let rem = (deadline - now).max(Duration::from_millis(1));
            let _ = self.stream.set_read_timeout(Some(rem));
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err("FireTuner closed the socket".to_string()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e)
                    if e.kind() == io::ErrorKind::TimedOut
                        || e.kind() == io::ErrorKind::WouldBlock =>
                {
                    if Instant::now() >= deadline {
                        return Err("FireTuner response timed out".to_string());
                    }
                }
                Err(e) => return Err(format!("FireTuner socket error: {e}")),
            }
        }
    }

    pub fn refresh_states(&mut self) -> Result<(), String> {
        // A live session can interleave Lua output and state-change pushes with LSQ.
        // Consume the matching reply under one deadline instead of sleeping and
        // discarding the reply whenever an unrelated frame arrives first.
        self.send_frame(4, "LSQ:")?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let left = deadline.checked_duration_since(Instant::now())
                .ok_or_else(|| "FireTuner timed out reading Lua states".to_string())?;
            let (_, msg) = self.recv_frame(left)?;
            if msg.starts_with('O') || msg.starts_with('L') {
                continue;
            }
            let map = parse_states(&msg);
            if !map.is_empty() {
                self.states = map;
                return Ok(());
            }
        }
    }

    fn state_index(&mut self, context: &str) -> Result<i32, String> {
        let find_unique = |states: &BTreeMap<i32, String>| -> Result<Option<i32>, String> {
            let matches: Vec<i32> = states
                .iter()
                .filter_map(|(&idx, v)| (v.as_str() == context).then_some(idx))
                .collect();
            match matches.len() {
                0 => Ok(None),
                1 => Ok(Some(matches[0])),
                _ => Err(format!("Expected one {context} context, found {matches:?}")),
            }
        };
        if let Some(idx) = find_unique(&self.states)? {
            return Ok(idx);
        }
        self.refresh_states()?;
        find_unique(&self.states)?
            .ok_or_else(|| format!("Lua state not found: {context:?}; states={:?}", self.states))
    }
}

impl TunerExec for Tuner {
    fn states(&self) -> &BTreeMap<i32, String> {
        &self.states
    }

    fn execute_with_timeout(
        &mut self,
        code: &str,
        context: &str,
        timeout: Option<Duration>,
    ) -> Result<Vec<String>, String> {
        let idx = self.state_index(context)?;
        self.drain_nonblocking();
        let eff_timeout = timeout.unwrap_or(self.timeout);
        let deadline = Instant::now() + eff_timeout;

        let sentinel = format!("CIVAI_DONE_{}", Uuid::new_v4().simple());
        let wrapped = format!(
            "local ok,err=pcall(function()\n{code}\nend); if not ok then print(\"CIVAI_ERROR|\"..tostring(err)) end; print(\"{sentinel}\")"
        );
        self.send_frame(3, &format!("CMD:{idx}:{wrapped}"))?;

        let mut output = Vec::new();
        let mut lua_err: Vec<String> = Vec::new();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err("Lua command completion unknown; NOT retried".to_string());
            }
            let (_, msg) = self.recv_frame(deadline - now)?;
            if msg.starts_with("ERR:") {
                return Err(format!("FireTuner ERR: {}", msg.trim()));
            }
            if !msg.starts_with('O') {
                continue;
            }
            let text = extract_output_text(&msg);
            if text.trim() == sentinel {
                break;
            }
            if let Some(e) = text.strip_prefix("CIVAI_ERROR|") {
                lua_err.push(e.to_string());
            } else {
                output.push(text.to_string());
            }
        }
        if !lua_err.is_empty() {
            return Err(lua_err.join("\n"));
        }
        Ok(output)
    }
}

/// Exact FireTuner `LSQ:` parser matching real Civ 6 wire frames (`0\0Main State\01\0...` or `L\00\0...`).
pub fn parse_states(raw: &str) -> BTreeMap<i32, String> {
    let parts: Vec<&str> = raw
        .split(['\0', '\n'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let mut map = BTreeMap::new();
    for i in 0..parts.len().saturating_sub(1) {
        if parts[i].chars().all(|c| c.is_ascii_digit()) {
            if let Ok(idx) = parts[i].parse::<i32>() {
                map.insert(idx, parts[i + 1].to_string());
            }
        }
    }
    map
}

/// Extract Lua `print(...)` body from a real Civ 6 FireTuner `O` frame (`O\0GameCore_Tuner: foo` -> `foo`).
pub fn extract_output_text(payload: &str) -> &str {
    let rest = payload.strip_prefix('O').unwrap_or(payload);
    let after_nul = rest.trim_start_matches('\0');
    if let Some((prefix, body)) = after_nul.split_once(": ") {
        if !prefix.is_empty() && !prefix.contains([' ', '\t', '{', '"', '|']) {
            return body.trim_end_matches(['\r', '\n']);
        }
    }
    after_nul.trim_end_matches(['\r', '\n'])
}

pub fn decode_tuner_bytes(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let (cow, _, _) = GB18030.decode(raw);
    cow.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn write_server_frame(stream: &mut TcpStream, tag: i32, payload: &[u8]) {
        let mut with_nul = payload.to_vec();
        with_nul.push(0);
        let mut hdr = [0u8; 8];
        hdr[0..4].copy_from_slice(&(with_nul.len() as u32).to_le_bytes());
        hdr[4..8].copy_from_slice(&tag.to_le_bytes());
        stream.write_all(&hdr).unwrap();
        stream.write_all(&with_nul).unwrap();
    }

    fn read_client_frame(stream: &mut TcpStream) -> (i32, String) {
        let mut hdr = [0u8; 8];
        stream.read_exact(&mut hdr).unwrap();
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let tag = i32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let mut raw = vec![0u8; len];
        stream.read_exact(&mut raw).unwrap();
        while raw.last() == Some(&0) {
            raw.pop();
        }
        (tag, String::from_utf8_lossy(&raw).into_owned())
    }

    #[test]
    fn tuner_handshake_execute_gb18030_and_lua_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let (t1, m1) = read_client_frame(&mut sock);
            assert_eq!((t1, m1.as_str()), (4, "APP:"));
            write_server_frame(
                &mut sock,
                4,
                b"Civ6\x00Sid Meier's Civilization 6\x00Debug",
            );

            let (t2, m2) = read_client_frame(&mut sock);
            assert_eq!((t2, m2.as_str()), (4, "LSQ:"));
            write_server_frame(&mut sock, -1, b"O\x00InGame: debug\x001\x00noise");
            write_server_frame(&mut sock, -1, b"L\x000\x00Main State\x001\x00stale");
            // Exact real Civ 6 LSQ reply format (no `LSQ:` prefix, NUL-delimited pairs)
            write_server_frame(
                &mut sock,
                4,
                b"0\x00Main State\x001\x00GameCore_Tuner\x002\x00InGame",
            );

            // Cmd 1: real Civ 6 O-frame format `O\0GameCore_Tuner: <text>` + GB18030 + JSON with `: `
            let (t3, m3) = read_client_frame(&mut sock);
            assert_eq!(t3, 3);
            assert!(m3.starts_with("CMD:1:"));
            let sentinel = m3
                .rsplit_once("print(\"")
                .unwrap()
                .1
                .trim_end_matches("\")");
            let (gbk_city, _, _) = GB18030.encode("O\x00GameCore_Tuner: 北京");
            write_server_frame(&mut sock, -1, &gbk_city);
            write_server_frame(&mut sock, -1, b"O\x00GameCore_Tuner: CIVAI_JSON|{\"k\": 1}");
            // Unsolicited state-change push interleaved during execution must be skipped safely
            write_server_frame(&mut sock, -1, b"L\x000\x00Main State\x001\x00GameCore_Tuner");
            write_server_frame(
                &mut sock,
                -1,
                format!("O\x00GameCore_Tuner: {sentinel}").as_bytes(),
            );

            // Cmd 2: Lua error fail-fast
            let (_, m4) = read_client_frame(&mut sock);
            let sentinel2 = m4
                .rsplit_once("print(\"")
                .unwrap()
                .1
                .trim_end_matches("\")");
            write_server_frame(&mut sock, -1, b"O\x00GameCore_Tuner: CIVAI_ERROR|Single player only");
            write_server_frame(
                &mut sock,
                -1,
                format!("O\x00GameCore_Tuner: {sentinel2}").as_bytes(),
            );
        });

        let mut tuner = Tuner::connect("127.0.0.1", port, Duration::from_secs(3)).unwrap();
        assert!(tuner.identity.starts_with("Civ6"));
        assert_eq!(tuner.states.get(&1).map(String::as_str), Some("GameCore_Tuner"));
        assert_eq!(tuner.states.get(&2).map(String::as_str), Some("InGame"));

        let out = tuner.execute("print('ok')", "GameCore_Tuner").unwrap();
        assert_eq!(out, vec!["北京", r#"CIVAI_JSON|{"k": 1}"#]);

        let err = tuner.execute("error('boom')", "GameCore_Tuner").unwrap_err();
        assert!(err.contains("Single player only"));

        handle.join().unwrap();
    }

    #[test]
    fn parse_states_and_extract_output_handle_real_civ6_wire_variants() {
        let st = parse_states("L\00\0Main State\01\0MainMenu\02\0InGame");
        assert_eq!(st.get(&0).map(String::as_str), Some("Main State"));
        assert_eq!(st.get(&1).map(String::as_str), Some("MainMenu"));
        assert_eq!(st.get(&2).map(String::as_str), Some("InGame"));

        assert_eq!(extract_output_text("O\0MainMenu: HELLO_WIRE"), "HELLO_WIRE");
        assert_eq!(
            extract_output_text("O\0GameCore_Tuner: CIVAI_JSON|{\"a\": 1}"),
            "CIVAI_JSON|{\"a\": 1}"
        );
        assert_eq!(
            extract_output_text("O\0CIVAI_JSON|{\"a\": 1}"),
            "CIVAI_JSON|{\"a\": 1}"
        );
        assert_eq!(extract_output_text("O北京"), "北京");
    }
}
