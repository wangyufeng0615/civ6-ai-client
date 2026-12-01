//! FireTuner TCP client (`127.0.0.2:4318`) with fail-fast Lua execution & GB18030 fallback.

use encoding_rs::GB18030;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub const DEFAULT_TUNER_HOST: &str = "127.0.0.2";
pub const DEFAULT_TUNER_PORT: u16 = 4318;
pub const DEFAULT_TUNER_TIMEOUT: Duration = Duration::from_secs(20);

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
            timeout,
            identity: String::new(),
            states: BTreeMap::new(),
            aborted: Arc::new(Mutex::new(false)),
        };
        tuner.drain(Duration::from_millis(20));
        tuner.send_frame(4, "APP:")?;
        let (_, ident) = tuner.recv_frame()?;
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

    fn drain(&mut self, window: Duration) {
        let _ = self.stream.set_read_timeout(Some(window));
        let mut buf = [0u8; 4096];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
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

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), String> {
        self.stream.read_exact(buf).map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock {
                format!("FireTuner timed out: {e}")
            } else {
                format!("FireTuner socket closed: {e}")
            }
        })
    }

    fn recv_frame(&mut self) -> Result<(i32, String), String> {
        let mut header = [0u8; 8];
        self.read_exact_bytes(&mut header)?;
        let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let tag = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        if length > 64 * 1024 * 1024 {
            return Err(format!("FireTuner frame too large: {length}"));
        }
        let mut raw = vec![0u8; length];
        if length > 0 {
            self.read_exact_bytes(&mut raw)?;
        }
        if raw.last() == Some(&0) {
            raw.pop();
        }
        let decoded = decode_tuner_bytes(&raw);
        Ok((tag, decoded))
    }

    pub fn refresh_states(&mut self) -> Result<(), String> {
        for _ in 0..4 {
            self.send_frame(4, "LSQ:")?;
            loop {
                let (tag, msg) = self.recv_frame()?;
                if tag == 4 && msg.starts_with("LSQ:") {
                    let mut map = BTreeMap::new();
                    for chunk in msg[4..].split('\0') {
                        if let Some((idx_s, name)) = chunk.split_once('\n') {
                            if let Ok(idx) = idx_s.trim().parse::<i32>() {
                                map.insert(idx, name.trim().to_string());
                            }
                        }
                    }
                    self.states = map;
                    break;
                }
            }
            if !self.states.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn state_index(&mut self, context: &str) -> Result<i32, String> {
        if let Some((&idx, _)) = self.states.iter().find(|(_, v)| v.as_str() == context) {
            return Ok(idx);
        }
        self.refresh_states()?;
        self.states
            .iter()
            .find(|(_, v)| v.as_str() == context)
            .map(|(&idx, _)| idx)
            .ok_or_else(|| format!("Lua state not found: {context:?}"))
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
        let prev_timeout = self.timeout;
        if let Some(t) = timeout {
            let _ = self.stream.set_read_timeout(Some(t));
            let _ = self.stream.set_write_timeout(Some(t));
        }

        let res = (|| {
            let sentinel = format!("__CIVAI_DONE_{}__", &Uuid::new_v4().simple().to_string()[..12]);
            let wrapped = format!(
                "local ok,err=pcall(function()\n{code}\nend)\nif not ok then print(\"CIVAI_ERROR|\"..tostring(err)) end\nprint(\"{sentinel}\")"
            );
            self.send_frame(3, &format!("CMD:{idx}:{wrapped}"))?;

            let mut output = Vec::new();
            let mut lua_err: Option<String> = None;
            loop {
                let (_, msg) = self.recv_frame()?;
                if let Some(err_rest) = msg.strip_prefix("ERR:") {
                    return Err(format!("FireTuner ERR: {}", err_rest.trim()));
                }
                if let Some(body) = msg.strip_prefix('O') {
                    let mut done = false;
                    for line in split_lua_lines(body) {
                        if line == sentinel {
                            done = true;
                            break;
                        }
                        if let Some(e) = line.strip_prefix("CIVAI_ERROR|") {
                            lua_err = Some(e.to_string());
                        } else {
                            output.push(line.to_string());
                        }
                    }
                    if done {
                        break;
                    }
                }
            }
            if let Some(err) = lua_err {
                return Err(err);
            }
            Ok(output)
        })();

        if timeout.is_some() {
            let _ = self.stream.set_read_timeout(Some(prev_timeout));
            let _ = self.stream.set_write_timeout(Some(prev_timeout));
        }
        res
    }
}

pub fn decode_tuner_bytes(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let (cow, _, _) = GB18030.decode(raw);
    cow.into_owned()
}

fn split_lua_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    s.lines().collect()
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
        if raw.last() == Some(&0) {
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
            write_server_frame(&mut sock, 4, b"APP:CivilizationVI");

            let (t2, m2) = read_client_frame(&mut sock);
            assert_eq!((t2, m2.as_str()), (4, "LSQ:"));
            write_server_frame(&mut sock, 4, b"LSQ:1\nGameCore_Tuner\02\nInGame");

            // Cmd 1: normal + GB18030 Chinese output
            let (t3, m3) = read_client_frame(&mut sock);
            assert_eq!(t3, 3);
            assert!(m3.starts_with("CMD:1:"));
            let sentinel = m3
                .lines()
                .last()
                .unwrap()
                .trim_start_matches("print(\"")
                .trim_end_matches("\")");
            let (gbk_city, _, _) = GB18030.encode("O北京\n");
            write_server_frame(&mut sock, 3, &gbk_city);
            write_server_frame(&mut sock, 3, format!("O{sentinel}\n").as_bytes());

            // Cmd 2: Lua error fail-fast
            let (_, m4) = read_client_frame(&mut sock);
            let sentinel2 = m4
                .lines()
                .last()
                .unwrap()
                .trim_start_matches("print(\"")
                .trim_end_matches("\")");
            write_server_frame(&mut sock, 3, b"OCIVAI_ERROR|Single player only\n");
            write_server_frame(&mut sock, 3, format!("O{sentinel2}\n").as_bytes());
        });

        let mut tuner = Tuner::connect("127.0.0.1", port, Duration::from_secs(3)).unwrap();
        assert_eq!(tuner.identity, "APP:CivilizationVI");
        assert_eq!(tuner.states.get(&1).map(String::as_str), Some("GameCore_Tuner"));
        assert_eq!(tuner.states.get(&2).map(String::as_str), Some("InGame"));

        let out = tuner.execute("print('ok')", "GameCore_Tuner").unwrap();
        assert_eq!(out, vec!["北京"]);

        let err = tuner.execute("error('boom')", "GameCore_Tuner").unwrap_err();
        assert!(err.contains("Single player only"));

        handle.join().unwrap();
    }
}
