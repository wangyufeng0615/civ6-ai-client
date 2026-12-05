//! Comprehensive Rust integration & protocol tests for `civ6-ai-client`.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use civ6_ai_client::controller::{ControllerEnv, DesktopController, TunerProbeResult};
use civ6_ai_client::local_queries::{self, clear_property_cache};
use civ6_ai_client::local_spectator::SpectatorState;
use civ6_ai_client::settings::ClientSettings;
use civ6_ai_client::tuner::TunerExec;
use civ6_ai_client::updater::{canonical_manifest_bytes, verify_manifest_signature, PUBLIC_KEY_B64};
use ed25519_dalek::{Signer, SigningKey};
use rand::RngCore;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::{accept, accept_hdr, Message};

/// 1. Verify our Rust Ed25519 verifier accepts the real Python-signed `dist/release/manifest.json`
#[test]
fn verifies_real_python_signed_manifest_if_present() {
    let mf_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("dist")
        .join("release")
        .join("manifest.json");
    if !mf_path.is_file() {
        return;
    }
    let raw = fs::read_to_string(&mf_path).unwrap();
    let mf: Value = serde_json::from_str(&raw).unwrap();
    verify_manifest_signature(&mf, PUBLIC_KEY_B64)
        .expect("Rust verifier must accept Python-signed manifest.json");
}

/// 2. Memory get + CAS set + half-CAS (>4KB) cache behavior
struct PropMockTuner {
    states: BTreeMap<i32, String>,
    prop: Option<String>,
    last_sig: Option<(Option<String>, String)>,
    half_cas_hits: usize,
}

impl TunerExec for PropMockTuner {
    fn states(&self) -> &BTreeMap<i32, String> {
        &self.states
    }
    fn execute_with_timeout(
        &mut self,
        code: &str,
        _context: &str,
        _timeout: Option<Duration>,
    ) -> Result<Vec<String>, String> {
        if code.contains("CIVAI_PROP_HIT") {
            let hit = self
                .last_sig
                .as_ref()
                .map(|(v, sig)| code.contains(sig) && *v == self.prop)
                .unwrap_or(false);
            return Ok(vec![if hit { "CIVAI_PROP_HIT" } else { "CIVAI_PROP_MISS" }.into()]);
        }
        if code.contains("CIVAI_SET|OK") {
            // Half-CAS write
            self.half_cas_hits += 1;
            let marker = "local nxt=";
            let start = code.find(marker).unwrap() + marker.len();
            let end = code[start..].find(";Game:SetProperty").unwrap() + start;
            let nxt: String = serde_json::from_str(&code[start..end]).unwrap();
            let sig_m = "sig=";
            let s0 = code.rfind(sig_m).unwrap() + sig_m.len();
            let s1 = code[s0..].find('}').unwrap() + s0;
            let sig: String = serde_json::from_str(&code[s0..s1]).unwrap();
            self.prop = Some(nxt.clone());
            self.last_sig = Some((Some(nxt), sig));
            return Ok(vec!["CIVAI_SET|OK".into()]);
        }
        if code.contains("CIVAI_CAS|OK") {
            let marker = "local nxt=";
            let start = code.find(marker).unwrap() + marker.len();
            let end = code[start..].find(";Game:SetProperty").unwrap() + start;
            let nxt: String = serde_json::from_str(&code[start..end]).unwrap();
            let sig_m = "sig=";
            let s0 = code.rfind(sig_m).unwrap() + sig_m.len();
            let s1 = code[s0..].find('}').unwrap() + s0;
            let sig: String = serde_json::from_str(&code[s0..s1]).unwrap();
            self.prop = Some(nxt.clone());
            self.last_sig = Some((Some(nxt), sig));
            return Ok(vec!["CIVAI_CAS|OK".into()]);
        }
        if code.contains("CIVAI_PROP_LAST=") {
            let sig_m = "sig=";
            let s0 = code.rfind(sig_m).unwrap() + sig_m.len();
            let s1 = code[s0..].find('}').unwrap() + s0;
            let sig: String = serde_json::from_str(&code[s0..s1]).unwrap();
            self.last_sig = Some((self.prop.clone(), sig));
            return Ok(vec![format!(
                "CIVAI_JSON|{}",
                json!({"value": self.prop})
            )]);
        }
        Ok(vec![])
    }
}

#[test]
fn memory_get_and_half_cas_set_roundtrip() {
    clear_property_cache();
    let mut t = PropMockTuner {
        states: BTreeMap::new(),
        prop: None,
        last_sig: None,
        half_cas_hits: 0,
    };
    let gid = format!("CivAI_mem_{}", uuid::Uuid::new_v4().simple());
    let key = "CIVAI_MEMORY_V1_PLAYER_1";

    assert_eq!(local_queries::memory_get(&mut t, &gid, 0, key).unwrap(), Value::Null);
    // Second get hits cache
    assert_eq!(local_queries::memory_get(&mut t, &gid, 0, key).unwrap(), Value::Null);

    // First CAS write (>4KB)
    let big1 = "X".repeat(5000);
    let saved1 = local_queries::memory_cas_set(&mut t, &gid, 0, key, None, &json!(big1), Some(1)).unwrap();
    assert_eq!(saved1.as_str().unwrap().len(), 5000);
    assert_eq!(t.half_cas_hits, 0);

    // Second CAS write with matching >4KB previous uses half-CAS optimization!
    let big2 = "Y".repeat(5200);
    let saved2 = local_queries::memory_cas_set(&mut t, &gid, 0, key, Some(&big1), &json!(big2), Some(1)).unwrap();
    assert_eq!(saved2.as_str().unwrap().len(), 5200);
    assert_eq!(t.half_cas_hits, 1);

    // Human memory write rejected
    assert!(local_queries::memory_cas_set(&mut t, &gid, 0, key, Some(&big2), &json!("z"), Some(0)).is_err());
    // Forbidden key rejected
    assert!(local_queries::memory_get(&mut t, &gid, 0, "BAD_KEY").is_err());
}

/// 3. Full DesktopController start_session (no deadlock, passes map_mode + players + Bearer),
///    live WS Reverse-RPC roundtrip, and clean stop_session (zero false fatal_error!)
struct StaticReadyEnv;
impl ControllerEnv for StaticReadyEnv {
    fn now_secs(&self) -> f64 { 100.0 }
    fn find_civ6_pids(&self) -> Result<Vec<u32>, String> { Ok(vec![1234]) }
    fn launch_civ6(&self) -> Result<u32, String> { Ok(1234) }
    fn ensure_tuner_enabled(&self) -> Result<civ6_ai_client::civ6_locator::TunerEnsure, String> {
        Ok(civ6_ai_client::civ6_locator::TunerEnsure::AlreadyEnabled)
    }
    fn read_tuner_option(&self) -> Result<civ6_ai_client::civ6_locator::TunerOption, String> {
        Ok(civ6_ai_client::civ6_locator::TunerOption::Enabled)
    }
    fn terminate_civ6(&self) -> Result<usize, String> { Err("not expected in integration tests".into()) }
    fn probe_tuner(&self) -> TunerProbeResult {
        TunerProbeResult::Connected {
            states: HashSet::from(["InGame".into(), "GameCore_Tuner".into()]),
            ctx: Some(json!({
                "is_multiplayer": false,
                "turn": 1,
                "game_id": "test-g1",
                "human": 0,
                "players": [
                    {"id": 0, "human": true, "alive": true},
                    {"id": 1, "human": false, "alive": true},
                    {"id": 2, "human": false, "alive": true},
                ],
            })),
            runtime_err: None,
        }
    }
    fn open_url(&self, _url: &str) -> Result<(), String> { Ok(()) }
    fn save_settings_disk(&self, _cfg: &ClientSettings) -> Result<(), String> { Ok(()) }
}

#[test]
fn start_session_no_deadlock_passes_map_mode_and_clean_stop_without_fatal_error() {
    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let sk = SigningKey::from_bytes(&secret);
    let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
    let mut mf = json!({
        "version": "0.0.1",
        "min_required_version": "0.0.1",
        "url": "/v1/releases/app.exe",
        "sha256": "a".repeat(64),
        "size": 10,
        "release_notes_zh": "ok",
    });
    let sig = sk.sign(&canonical_manifest_bytes(&mf).unwrap());
    mf["signature"] = Value::String(B64.encode(sig.to_bytes()));

    // Unified HTTP + WebSocket listener on a single port (just like real civ6-ai-server!)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_ws_uri = Arc::new(Mutex::new(String::new()));
    let seen_ws_auth = Arc::new(Mutex::new(String::new()));
    let seen_forbidden_err = Arc::new(Mutex::new(String::new()));
    let ws_connected = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let uri_bg = Arc::clone(&seen_ws_uri);
    let auth_bg = Arc::clone(&seen_ws_auth);
    let forb_bg = Arc::clone(&seen_forbidden_err);
    let conn_bg = Arc::clone(&ws_connected);

    let srv = thread::spawn(move || {
        use std::io::{Read, Write};
        listener.set_nonblocking(false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut peek_buf = [0u8; 2048];
            let n = stream.peek(&mut peek_buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&peek_buf[..n]).to_string();
            if head.to_ascii_lowercase().contains("upgrade: websocket") {
                let u_c = Arc::clone(&uri_bg);
                let a_c = Arc::clone(&auth_bg);
                let mut ws = accept_hdr(stream, move |req: &tungstenite::handshake::server::Request, resp| {
                    *u_c.lock().unwrap() = req.uri().to_string();
                    *a_c.lock().unwrap() = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    Ok(resp)
                })
                .unwrap();
                conn_bg.store(true, std::sync::atomic::Ordering::SeqCst);

                // Push spectator event
                ws.send(Message::Text(
                    json!({"kind": "event", "payload": {"kind": "status", "status_zh": "测试回合运行中"}}).to_string(),
                ))
                .unwrap();

                // Send forbidden `eval` RPC -> client MUST reject with RPCGuardError
                ws.send(Message::Text(
                    json!({"kind": "rpc_request", "id": "bad1", "method": "eval", "params": {"code": "1+1"}}).to_string(),
                ))
                .unwrap();
                let reply = ws.read().unwrap().into_text().unwrap();
                let rv: Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(rv["ok"], json!(false));
                *forb_bg.lock().unwrap() = rv["error"]["type"].as_str().unwrap_or("").to_string();

                // Hold open until client intentionally closes
                while let Ok(msg) = ws.read() {
                    if msg.is_close() {
                        let _ = ws.close(Some(CloseFrame {
                            code: CloseCode::Normal,
                            reason: "bye".into(),
                        }));
                        break;
                    }
                }
                break;
            } else {
                // Simple HTTP response
                let mut req_buf = vec![0u8; n];
                let _ = stream.read(&mut req_buf);
                let first_line = head.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = match path {
                    "/v1/bootstrap" => json!({"config": {"default_map_mode": "fog", "min_client_version": "0.0.1"}}).to_string(),
                    "/v1/me" => json!({"account": {"label": "ok", "quota_usd": 5.0}}).to_string(),
                    "/v1/update/manifest.json" => mf.to_string(),
                    _ => json!({"error": "not found"}).to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let st = SpectatorState::new(Some(HashMap::new()), false);
    let ctrl = DesktopController::with_env(
        st.clone(),
        ClientSettings {
            server_url: format!("http://127.0.0.1:{port}"),
            token: "civ6_tok_live".into(),
            remember_token: true,
            map_mode: "live".into(),
            ..ClientSettings::default()
        },
        Arc::new(StaticReadyEnv),
        false,
        &pub_b64,
    );

    let res = ctrl
        .handle_action("/api/session/start", json!({"players": [1, 2], "map_mode": "live"}))
        .unwrap();
    assert_eq!(res["ok"], json!(true));

    // Wait for WS connection + RPC exchange
    let dl = Instant::now() + Duration::from_secs(5);
    while seen_forbidden_err.lock().unwrap().is_empty() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(ws_connected.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(*seen_forbidden_err.lock().unwrap(), "RPCGuardError");
    let uri = seen_ws_uri.lock().unwrap().clone();
    assert!(uri.contains("players=1%2C2"), "uri={uri}");
    assert!(uri.contains("map_mode=live"), "uri={uri}");
    assert!(uri.contains(&format!("client_version={}", civ6_ai_client::VERSION)), "uri={uri}");
    assert_eq!(*seen_ws_auth.lock().unwrap(), "Bearer civ6_tok_live");

    // Intentional stop MUST NOT show fatal_error banner!
    ctrl.stop_session();
    let snap = st.snapshot();
    assert!(snap["fatal_error"].is_null(), "fatal_error was: {:?}", snap["fatal_error"]);
    assert_eq!(snap["running"], json!(false));

    let _ = srv.join();
}

/// 4. Spawn the REAL compiled Rust client binary (`--no-window --port 0`),
///    verify instant startup, HTML CSP/CSRF, ETag 304, /api/game/refresh, and clean /api/app/shutdown rc=0.
#[test]
fn real_compiled_binary_headless_lifecycle_and_clean_exit() {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_civ6-ai-client"));
    assert!(exe.is_file(), "Missing compiled binary: {}", exe.display());

    let td = std::env::temp_dir().join(format!("civ6_bin_test_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&td).unwrap();
    let ready_file = td.join("ready.txt");
    let settings_file = td.join("settings.json");

    let t0 = Instant::now();
    let mut child = Command::new(&exe)
        .args([
            "--port",
            "0",
            "--no-window",
            "--settings-path",
            settings_file.to_str().unwrap(),
            "--ready-file",
            ready_file.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn civ6-ai-client");

    let dl = Instant::now() + Duration::from_secs(5);
    while !ready_file.is_file() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(20));
    }
    let startup_ms = t0.elapsed().as_millis();
    assert!(ready_file.is_file(), "Binary did not become ready within 5s");
    assert!(startup_ms < 2500, "Startup too slow: {startup_ms}ms");

    let base = fs::read_to_string(&ready_file).unwrap().trim().trim_end_matches('/').to_string();
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(3)).build();

    let html = agent.get(&format!("{base}/")).call().unwrap().into_string().unwrap();
    let csrf_marker = r#"<meta name="civ6-csrf" content=""#;
    let c0 = html.find(csrf_marker).expect("missing csrf meta") + csrf_marker.len();
    let c1 = html[c0..].find('"').unwrap() + c0;
    let csrf = &html[c0..c1];
    assert!(csrf.len() >= 20);

    let st_resp = agent.get(&format!("{base}/api/state")).call().unwrap();
    let etag = st_resp.header("ETag").unwrap().to_string();
    let st_json: Value = st_resp.into_json().unwrap();
    assert_eq!(st_json["app_version"], civ6_ai_client::VERSION);

    // 304 via ETag
    let r304 = agent
        .get(&format!("{base}/api/state"))
        .set("If-None-Match", &etag)
        .call()
        .unwrap();
    assert_eq!(r304.status(), 304);

    // Clean shutdown via POST /api/app/shutdown with CSRF
    let shut = agent
        .post(&format!("{base}/api/app/shutdown"))
        .set("Content-Type", "application/json")
        .set("X-Civ6-CSRF", csrf)
        .set("Origin", &base)
        .send_string("{}")
        .unwrap();
    assert_eq!(shut.status(), 200);

    let status = child.wait().unwrap();
    assert!(status.success(), "Binary exited non-zero: {status:?}");
    let _ = fs::remove_dir_all(&td);
}

/// 5. Verify built-in Windows `winsqlite3.dll` extracts full Chinese localization directly from
///    the user's local Civilization VI SQLite caches (bypassing JSON cache).
#[test]
fn winsqlite3_extracts_local_civ6_zh_dict_when_installed() {
    let loc_db = std::env::var("LOCALAPPDATA")
        .ok()
        .map(|base| {
            PathBuf::from(base)
                .join("Firaxis Games")
                .join("Sid Meier's Civilization VI")
                .join("Cache")
                .join("DebugLocalization.sqlite")
        });
    if !loc_db.as_ref().map(|p| p.is_file()).unwrap_or(false) {
        return;
    }
    let dict = civ6_ai_client::civ6_locator::build_local_zh_dict(None);
    eprintln!("[winsqlite3] extracted {} zh entries", dict.len());
    assert!(dict.len() > 1000, "Expected >1000 zh entries, got {}", dict.len());
    assert_eq!(dict.get("CIVILIZATION_AUSTRALIA").map(String::as_str), Some("澳大利亚"));
    assert_eq!(dict.get("TECH_ROCKETRY").map(String::as_str), Some("火箭研究"));
    assert_eq!(dict.get("DISTRICT_SPACEPORT").map(String::as_str), Some("宇航中心"));
}

/// 6. Verify BOTH HTTPS (`ureq` + Windows SChannel) and WSS (`tungstenite` + Windows SChannel)
///    complete real TLS handshakes cleanly against live `https://civ6.wangyufeng.org`.
#[test]
fn live_https_and_wss_tls_handshake_against_sg_server() {
    let boot = civ6_ai_client::updater::fetch_json(
        "https://civ6.wangyufeng.org/v1/bootstrap",
        &[],
        10,
    )
    .expect("HTTPS GET /v1/bootstrap via SChannel failed");
    assert!(boot.get("config").is_some());

    // Live WSS TLS handshake: server should complete TLS and reject invalid bearer token with HTTP 401/403
    let ws_err = civ6_ai_client::ws_transport::WebSocketClient::connect(
        "wss://civ6.wangyufeng.org/v1/session?players=1&map_mode=fog&client_version=0.0.1",
        &[("Authorization".into(), "Bearer civ6_invalid_probe_token".into())],
        Duration::from_secs(10),
    )
    .err()
    .expect("Invalid token should be rejected");
    let msg = ws_err.to_string();
    eprintln!("[live wss TLS probe] server reply: {msg}");
    assert!(
        msg.contains("401") || msg.contains("403") || msg.contains("HTTP"),
        "Expected HTTP auth rejection over valid TLS, got: {msg}"
    );
}

/// 7. Verify mid-session WebSocket Close 1001 (server drain/reload) triggers automatic seamless
///    reconnect without clearing live spectator state or raising a fatal_error banner.
#[test]
fn controller_auto_reconnects_after_server_1001_drain_close() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let pub_b64 = PUBLIC_KEY_B64.to_string();
    let mf = json!({"available": false});
    let ws_accepts = Arc::new(AtomicUsize::new(0));
    let ws_accepts_bg = Arc::clone(&ws_accepts);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut peek = [0u8; 4096];
            let Ok(n) = stream.peek(&mut peek) else { continue };
            let head = String::from_utf8_lossy(&peek[..n]).to_string();
            if head.to_ascii_lowercase().contains("upgrade: websocket") {
                let Ok(mut ws) = accept(stream) else { continue };
                let idx = ws_accepts_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if idx == 1 {
                    let _ = ws.send(Message::Text(
                        json!({"kind": "event", "payload": {"kind": "status", "status_zh": "第1回合运行中"}}).to_string(),
                    ));
                    // Simulate graceful server drain/restart (close code 1001 Going Away)
                    let _ = ws.close(Some(CloseFrame {
                        code: CloseCode::Away,
                        reason: "draining".into(),
                    }));
                    let _ = ws.flush();
                } else {
                    let _ = ws.send(Message::Text(
                        json!({"kind": "event", "payload": {"kind": "status", "status_zh": "重连后继续运行"}}).to_string(),
                    ));
                    while let Ok(msg) = ws.read() {
                        if msg.is_close() {
                            let _ = ws.close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "bye".into(),
                            }));
                            break;
                        }
                    }
                    break;
                }
            } else {
                let mut req_buf = vec![0u8; n];
                let _ = stream.read(&mut req_buf);
                let first_line = head.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = match path {
                    "/v1/bootstrap" => json!({"config": {"default_map_mode": "fog", "min_client_version": "0.0.1"}}).to_string(),
                    "/v1/me" => json!({"account": {"label": "ok", "quota_usd": 5.0}}).to_string(),
                    "/v1/update/manifest.json" => mf.to_string(),
                    _ => json!({"error": "not found"}).to_string(),
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let st = SpectatorState::new(Some(HashMap::new()), false);
    let ctrl = DesktopController::with_env(
        st.clone(),
        ClientSettings {
            server_url: format!("http://127.0.0.1:{port}"),
            token: "civ6_tok_reconn".into(),
            remember_token: true,
            map_mode: "fog".into(),
            ..ClientSettings::default()
        },
        Arc::new(StaticReadyEnv),
        false,
        &pub_b64,
    );

    ctrl.handle_action("/api/session/start", json!({"players": [1], "map_mode": "fog"}))
        .unwrap();

    let dl = Instant::now() + Duration::from_secs(8);
    while ws_accepts.load(std::sync::atomic::Ordering::SeqCst) < 2 && Instant::now() < dl {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        ws_accepts.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "Expected automatic reconnect after WS 1001 close"
    );
    thread::sleep(Duration::from_millis(120));
    let snap = st.snapshot();
    assert!(snap["fatal_error"].is_null(), "Unexpected fatal_error: {:?}", snap["fatal_error"]);
    assert_eq!(snap["running"], json!(true));

    ctrl.stop_session();
    let _ = srv.join();
}

#[test]
fn auto_resume_after_update_starts_matching_session_once() {
    use civ6_ai_client::settings::{now_unix_secs, PendingResume};

    let mut secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut secret);
    let sk = SigningKey::from_bytes(&secret);
    let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
    let mut mf = json!({
        "version": "0.0.1",
        "min_required_version": "0.0.1",
        "url": "/v1/releases/a.exe",
        "sha256": "a".repeat(64),
        "size": 10,
        "release_notes_zh": "ok",
    });
    let sig = sk.sign(&canonical_manifest_bytes(&mf).unwrap());
    mf["signature"] = Value::String(B64.encode(sig.to_bytes()));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mf_bg = mf.clone();
    let captured_ws_req = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_ws_bg = Arc::clone(&captured_ws_req);

    let srv = thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.peek(&mut buf) else { continue };
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first = head.lines().next().unwrap_or("");
            if first.starts_with("GET /v1/session?") {
                *captured_ws_bg.lock().unwrap() = first.to_string();
                if let Ok(mut ws) = tungstenite::accept(stream) {
                    while let Ok(msg) = ws.read() {
                        if msg.is_close() {
                            break;
                        }
                    }
                }
                break;
            }
            let mut req_buf = vec![0u8; n];
            let _ = stream.read(&mut req_buf);
            let body = if first.starts_with("GET /v1/bootstrap") {
                json!({"config": {"default_map_mode": "fog", "min_client_version": "0.0.1"}}).to_string()
            } else if first.starts_with("GET /v1/update/manifest.json") {
                mf_bg.to_string()
            } else if first.starts_with("GET /v1/me") {
                json!({"account": {"label": "resume-ok"}}).to_string()
            } else {
                json!({"error": "not found"}).to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let st = SpectatorState::new(Some(HashMap::new()), false);
    let ctrl = DesktopController::with_env(
        st.clone(),
        ClientSettings {
            server_url: format!("http://127.0.0.1:{port}"),
            token: "civ6_tok_resume".into(),
            remember_token: true,
            map_mode: "fog".into(),
            pending_resume: Some(PendingResume {
                game_id: "test-g1".into(),
                players: vec![2, 9], // 9 does not exist -> must filter to [2]
                scenario: "standard".into(),
                route: "science".into(),
                map_mode: "fog".into(),
                expires_at: now_unix_secs() + 180,
            }),
            ..ClientSettings::default()
        },
        Arc::new(StaticReadyEnv),
        false,
        &pub_b64,
    );

    assert!(ctrl.try_auto_resume_pending(), "Expected matching game_id to auto-resume");
    assert!(
        ctrl.current_settings().pending_resume.is_none(),
        "One-shot pending_resume must be cleared immediately"
    );

    let dl = Instant::now() + Duration::from_secs(5);
    while captured_ws_req.lock().unwrap().is_empty() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(40));
    }
    let ws_line = captured_ws_req.lock().unwrap().clone();
    assert!(ws_line.contains("players=2&"), "Unexpected WS query: {ws_line}");
    assert!(
        ws_line.contains("victory_goals=2%3Ascience"),
        "Expected restored victory_goals in WS query: {ws_line}"
    );

    ctrl.stop_session();
    let _ = srv.join();
}



