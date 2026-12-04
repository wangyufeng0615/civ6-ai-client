//! Thread-safe `DesktopController` backing the localhost console UI, native window & tray menu.
//!
//! Preserves 100% parity with `app.py`:
//! - `_probe_lock` serializing single-client FireTuner probes.
//! - Lock-free `start_session` (`starting` flag) preventing self-deadlock.
//! - Clean intentional `stop_session` (zero false `fatal_error` banner).
//! - `launching` (90s/45s/15s) and `loading` grace states preventing false alarms.
//! - Strict `/auth/ticket?t=` URL validation for `/api/portal/open`.
//! - Token preservation on partial `/api/settings` updates.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::civ6_locator;
use crate::local_queries;
use crate::local_spectator::SpectatorState;
use crate::native_hooks::{register_runtime_profile_overrides, CURRENT_STEAM_BUILD};
use crate::rpc_guard::ClientRPCHandler;
use crate::settings::{load_settings, save_settings, ClientSettings};
use crate::tuner::{Tuner, TunerExec};
use crate::updater::{
    apply_update_and_restart, check_for_update, fetch_json, normalize_http_base, post_json,
    PUBLIC_KEY_B64,
};
use crate::ws_transport::{WebSocketClient, WebSocketCloseHandle};
use crate::VERSION;

pub const LAUNCH_GRACE_SECS: f64 = 90.0;
pub const NEW_PID_GRACE_SECS: f64 = 45.0;
pub const LAUNCH_HANDOFF_SECS: f64 = 15.0;

pub fn open_external_url(url: &str) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("Refusing to open non-HTTP(S) URL".to_string());
    }
    let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
    unsafe {
        let r = ShellExecuteW(
            ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        );
        if (r as isize) <= 32 {
            return Err(format!("ShellExecuteW failed (code {})", r as isize));
        }
    }
    Ok(())
}

/// Probe result from FireTuner used by `DesktopController::poll_game_once`.
pub enum TunerProbeResult {
    Connected { states: HashSet<String>, ctx: Option<Value>, runtime_err: Option<String> },
    IoError(String),
}

pub trait ControllerEnv: Send + Sync {
    fn now_secs(&self) -> f64;
    fn find_civ6_pids(&self) -> Result<Vec<u32>, String>;
    fn launch_civ6(&self) -> Result<u32, String>;
    fn ensure_tuner_enabled(&self) -> Result<civ6_locator::TunerEnsure, String>;
    fn read_tuner_option(&self) -> Result<civ6_locator::TunerOption, String>;
    fn terminate_civ6(&self) -> Result<usize, String>;
    fn probe_tuner(&self) -> TunerProbeResult;
    fn open_url(&self, url: &str) -> Result<(), String>;
    fn save_settings_disk(&self, cfg: &ClientSettings) -> Result<(), String>;
}

pub struct RealControllerEnv {
    start: Instant,
    settings_path: Option<PathBuf>,
}

impl RealControllerEnv {
    pub fn new(settings_path: Option<PathBuf>) -> Self {
        Self {
            start: Instant::now(),
            settings_path,
        }
    }
}

impl ControllerEnv for RealControllerEnv {
    fn now_secs(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn find_civ6_pids(&self) -> Result<Vec<u32>, String> {
        civ6_locator::find_civ6_pids()
    }

    fn launch_civ6(&self) -> Result<u32, String> {
        let child = civ6_locator::launch_civ6_dx11("127.0.0.2")?;
        Ok(child.id())
    }

    fn ensure_tuner_enabled(&self) -> Result<civ6_locator::TunerEnsure, String> {
        civ6_locator::ensure_tuner_enabled()
    }

    fn read_tuner_option(&self) -> Result<civ6_locator::TunerOption, String> {
        civ6_locator::read_tuner_option()
    }

    fn terminate_civ6(&self) -> Result<usize, String> {
        civ6_locator::terminate_civ6(Duration::from_secs(20))
    }

    fn probe_tuner(&self) -> TunerProbeResult {
        match Tuner::connect_default() {
            Err(e) => TunerProbeResult::IoError(e),
            Ok(mut t) => {
                let states: HashSet<String> = t.states().values().cloned().collect();
                if !states.contains("InGame") || !states.contains("GameCore_Tuner") {
                    return TunerProbeResult::Connected {
                        states,
                        ctx: None,
                        runtime_err: None,
                    };
                }
                match local_queries::game_context(&mut t) {
                    Ok(ctx) => TunerProbeResult::Connected {
                        states,
                        ctx: Some(ctx),
                        runtime_err: None,
                    },
                    Err(e) => {
                        if e.contains("FireTuner") || e.contains("timed out") || e.contains("socket") {
                            TunerProbeResult::IoError(e)
                        } else {
                            TunerProbeResult::Connected {
                                states,
                                ctx: None,
                                runtime_err: Some(e),
                            }
                        }
                    }
                }
            }
        }
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        open_external_url(url)
    }

    fn save_settings_disk(&self, cfg: &ClientSettings) -> Result<(), String> {
        save_settings(cfg, self.settings_path.as_deref()).map(|_| ())
    }
}

struct CtrlInner {
    settings: ClientSettings,
    ws_close: Option<Arc<WebSocketCloseHandle>>,
    guard: Option<Arc<ClientRPCHandler>>,
    session_thread: Option<thread::JoinHandle<()>>,
    session_active: Arc<AtomicBool>,
    starting: bool,
    stop_requested: bool,
    latest_manifest: Option<Value>,
    launched_at: Option<f64>,
    seen_pids: HashMap<u32, f64>,
    tuner_ok_pids: HashSet<u32>,
}

pub struct DesktopController {
    pub spectator: SpectatorState,
    pub stop_event: Arc<AtomicBool>,
    pub allow_test_human: bool,
    pub public_key_b64: String,
    env: Arc<dyn ControllerEnv>,
    probe_lock: Mutex<()>,
    inner: Mutex<CtrlInner>,
    on_shutdown: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl DesktopController {
    pub fn new(spectator: SpectatorState, settings_path: Option<PathBuf>, allow_test_human: bool) -> Arc<Self> {
        let initial = load_settings(settings_path.as_deref());
        Self::with_env(
            spectator,
            initial,
            Arc::new(RealControllerEnv::new(settings_path)),
            allow_test_human,
            PUBLIC_KEY_B64,
        )
    }

    pub fn with_env(
        spectator: SpectatorState,
        initial: ClientSettings,
        env: Arc<dyn ControllerEnv>,
        allow_test_human: bool,
        public_key_b64: &str,
    ) -> Arc<Self> {
        spectator.update_control(json!({
            "server_url": initial.server_url,
            "token_configured": !initial.token.trim().is_empty(),
            "remember_token": initial.remember_token,
            "map_mode": initial.map_mode,
        }));
        Arc::new(Self {
            spectator,
            stop_event: Arc::new(AtomicBool::new(false)),
            allow_test_human,
            public_key_b64: public_key_b64.to_string(),
            env,
            probe_lock: Mutex::new(()),
            inner: Mutex::new(CtrlInner {
                settings: initial,
                ws_close: None,
                guard: None,
                session_thread: None,
                session_active: Arc::new(AtomicBool::new(false)),
                starting: false,
                stop_requested: false,
                latest_manifest: None,
                launched_at: None,
                seen_pids: HashMap::new(),
                tuner_ok_pids: HashSet::new(),
            }),
            on_shutdown: Mutex::new(None),
        })
    }

    pub fn set_on_shutdown(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.on_shutdown.lock().unwrap() = Some(cb);
    }

    pub fn trigger_shutdown(&self) {
        self.stop_session();
        self.stop_event.store(true, Ordering::SeqCst);
        if let Some(cb) = self.on_shutdown.lock().unwrap().clone() {
            cb();
        }
    }

    pub fn current_settings(&self) -> ClientSettings {
        self.inner.lock().unwrap().settings.clone()
    }

    /// Fetches `/v1/bootstrap` and the signed update manifest. Needs no invite code, so a player
    /// whose code was rejected can still see and apply an update.
    fn sync_bootstrap_and_update(&self) -> Result<(String, Value, Value), String> {
        let server_url = self.inner.lock().unwrap().settings.server_url.clone();
        let base = normalize_http_base(&server_url)?;
        let boot = fetch_json(&format!("{base}/v1/bootstrap"), &[], 8)?;
        let cfg = boot
            .get("config")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        register_runtime_profile_overrides(cfg.get("native_profiles_override"));
        self.spectator.update_control(json!({"bootstrap": cfg}));

        let min_cv = cfg.get("min_client_version").and_then(|v| v.as_str());
        let upd = check_for_update(&base, VERSION, min_cv, &self.public_key_b64)?;
        let manifest = upd.get("manifest").filter(|v| !v.is_null()).cloned();
        let mut upd_public = upd.as_object().cloned().unwrap_or_default();
        upd_public.remove("manifest");
        let upd_val = Value::Object(upd_public);
        {
            let mut g = self.inner.lock().unwrap();
            g.latest_manifest = manifest;
        }
        self.spectator.update_control(json!({"update": upd_val}));
        Ok((base, cfg, upd_val))
    }

    /// Bootstrap + update check first, then the invite code (`/v1/me`). An invalid code is still
    /// an error, but only after the update banner has been refreshed.
    pub fn sync_server_state(&self) -> Result<Value, String> {
        let (base, cfg, upd_val) = self.sync_bootstrap_and_update()?;
        let tok = self.inner.lock().unwrap().settings.token.trim().to_string();
        let mut account = Value::Null;
        if !tok.is_empty() {
            let auth = format!("Bearer {tok}");
            match fetch_json(&format!("{base}/v1/me"), &[("Authorization", &auth)], 8) {
                Ok(me) => {
                    account = me.get("account").cloned().unwrap_or(Value::Null);
                }
                Err(e) => {
                    return Err(format!("邀请码验证失败 ({e})"));
                }
            }
        }
        self.spectator.update_control(json!({
            "account": account,
            "token_configured": !tok.is_empty(),
        }));
        Ok(json!({
            "bootstrap": cfg,
            "account": account,
            "update": upd_val,
        }))
    }

    /// Turns on FireTuner in `AppOptions.txt` (game must be closed), then launches Civ 6 DX11.
    /// Callers hold `probe_lock`.
    fn launch_game_with_tuner(&self) -> Result<Value, String> {
        let tuner = match self.env.ensure_tuner_enabled()? {
            civ6_locator::TunerEnsure::AlreadyEnabled => "already_enabled",
            civ6_locator::TunerEnsure::Enabled { backup } => {
                crate::diag::append_log(&format!(
                    "[game] enabled FireTuner in AppOptions.txt (backup: {})",
                    backup.display()
                ));
                "enabled_now"
            }
            civ6_locator::TunerEnsure::FileMissing => {
                crate::diag::append_log("[game] AppOptions.txt missing (first run); game will create it");
                "file_missing"
            }
        };
        let pid = self.env.launch_civ6()?;
        let now = self.env.now_secs();
        {
            let mut g = self.inner.lock().unwrap();
            g.launched_at = Some(now);
            if pid > 0 {
                g.seen_pids.insert(pid, now);
            }
        }
        self.spectator.update_control(json!({
            "game": {"status": "launching", "turn": null, "game_id": null, "players": []}
        }));
        Ok(json!({"ok": true, "pid": pid, "tuner": tuner}))
    }

    pub fn poll_game_once(&self, allow_while_starting: bool) -> Result<Value, String> {
        let _probe = self.probe_lock.lock().unwrap();
        let launched_at = {
            let g = self.inner.lock().unwrap();
            if (!allow_while_starting && g.starting) || g.session_active.load(Ordering::SeqCst) {
                return Ok(self.spectator.snapshot()["game"].clone());
            }
            g.launched_at
        };

        let now = self.env.now_secs();
        let pids = self.env.find_civ6_pids()?;
        if pids.is_empty() {
            if let Some(la) = launched_at {
                if (now - la) < LAUNCH_HANDOFF_SECS {
                    let info = json!({"status": "launching", "turn": null, "game_id": null, "players": []});
                    self.spectator.update_control(json!({"game": info}));
                    return Ok(info);
                }
            }
            {
                let mut g = self.inner.lock().unwrap();
                g.launched_at = None;
                g.seen_pids.clear();
                g.tuner_ok_pids.clear();
            }
            let info = json!({"status": "not_running", "turn": null, "game_id": null, "players": []});
            self.spectator.update_control(json!({"game": info}));
            return Ok(info);
        }

        let pid_set: HashSet<u32> = pids.iter().copied().collect();
        let (earliest_seen, launched_at) = {
            let mut g = self.inner.lock().unwrap();
            g.seen_pids.retain(|p, _| pid_set.contains(p));
            g.tuner_ok_pids.retain(|p| pid_set.contains(p));
            for &pid in &pids {
                g.seen_pids.entry(pid).or_insert(now);
            }
            let earliest = pids
                .iter()
                .filter_map(|p| g.seen_pids.get(p).copied())
                .fold(f64::INFINITY, f64::min);
            (earliest, g.launched_at)
        };

        match self.env.probe_tuner() {
            TunerProbeResult::IoError(_) => {
                let had_tuner_ok = {
                    let g = self.inner.lock().unwrap();
                    pid_set.iter().any(|p| g.tuner_ok_pids.contains(p))
                };
                let status = if had_tuner_ok {
                    "loading"
                } else if launched_at.map(|la| (now - la) < LAUNCH_GRACE_SECS).unwrap_or(false)
                    || (now - earliest_seen) < NEW_PID_GRACE_SECS
                {
                    "launching"
                } else {
                    "running_no_tuner"
                };
                let mut info = json!({"status": status, "turn": null, "game_id": null, "players": []});
                if status == "running_no_tuner" {
                    // Tell the UI *why* FireTuner is silent: switch off vs. game not opened by us.
                    info["tuner_option"] = match self.env.read_tuner_option() {
                        Ok(opt) => json!(opt.code()),
                        Err(e) => json!(format!("error: {e}")),
                    };
                }
                self.spectator.update_control(json!({"game": info}));
                Ok(info)
            }
            TunerProbeResult::Connected {
                states,
                ctx,
                runtime_err,
            } => {
                {
                    let mut g = self.inner.lock().unwrap();
                    g.launched_at = None;
                    g.tuner_ok_pids.extend(pid_set.iter().copied());
                }
                if !states.contains("InGame") || !states.contains("GameCore_Tuner") {
                    let info = json!({"status": "menu", "turn": null, "game_id": null, "players": []});
                    self.spectator.update_control(json!({"game": info}));
                    return Ok(info);
                }
                if let Some(detail) = runtime_err {
                    let info = json!({"status": "menu", "turn": null, "game_id": null, "players": [], "detail": detail});
                    self.spectator.update_control(json!({"game": info}));
                    return Ok(info);
                }
                let ctx = ctx.unwrap_or_else(|| json!({}));
                if ctx.get("is_multiplayer").and_then(|v| v.as_bool()) == Some(true) {
                    let info = json!({
                        "status": "multiplayer_blocked",
                        "turn": ctx.get("turn").cloned().unwrap_or(Value::Null),
                        "game_id": ctx.get("game_id").cloned().unwrap_or(Value::Null),
                        "players": [],
                    });
                    self.spectator.update_control(json!({"game": info}));
                    return Ok(info);
                }
                let info = json!({
                    "status": "ingame_ready",
                    "turn": ctx.get("turn").cloned().unwrap_or(Value::Null),
                    "game_id": ctx.get("game_id").cloned().unwrap_or(Value::Null),
                    "players": ctx.get("players").cloned().unwrap_or_else(|| json!([])),
                });
                self.spectator.update_control(json!({"game": info}));
                Ok(info)
            }
        }
    }

    pub fn start_game_loop_poller(self: &Arc<Self>) {
        let this = Arc::clone(self);
        thread::Builder::new()
            .name("civ6-game-poll".into())
            .spawn(move || {
                while !this.stop_event.load(Ordering::Relaxed) {
                    let _ = this.poll_game_once(false);
                    for _ in 0..25 {
                        if this.stop_event.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok();
    }

    pub fn open_portal(&self) -> Result<Value, String> {
        let (server_url, tok) = {
            let g = self.inner.lock().unwrap();
            (g.settings.server_url.clone(), g.settings.token.trim().to_string())
        };
        if tok.is_empty() {
            return Err("请先在上方填写并保存邀请码".to_string());
        }
        let base = normalize_http_base(&server_url)?;
        let auth = format!("Bearer {tok}");
        let res = post_json(
            &format!("{base}/v1/player/ticket"),
            &[("Authorization", &auth)],
            &json!({}),
            8,
        )
        .map_err(|e| format!("换取免密登录票据失败：{e}"))?;

        let login_url = res.get("login_url").and_then(|v| v.as_str()).unwrap_or("");
        if !login_url.starts_with("/auth/ticket?t=")
            || login_url.chars().any(|c| (c as u32) < 32 || c.is_whitespace())
        {
            return Err("服务端未返回有效登录地址".to_string());
        }
        let full_url = format!("{base}{login_url}");
        self.env.open_url(&full_url)?;
        Ok(json!({"ok": true, "url": full_url}))
    }

    pub fn handle_action(self: &Arc<Self>, path: &str, payload: Value) -> Result<Value, String> {
        match path {
            "/api/settings" => {
                let clear_token = payload
                    .get("clear_token")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let old = self.current_settings();
                let eff_token = if clear_token {
                    String::new()
                } else if let Some(s) = payload
                    .get("token")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    s.to_string()
                } else {
                    old.token.trim().to_string()
                };
                let server_url = normalize_http_base(
                    payload
                        .get("server_url")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&old.server_url),
                )?;
                let remember_token = payload
                    .get("remember_token")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(old.remember_token);
                let map_mode = payload
                    .get("map_mode")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&old.map_mode)
                    .to_string();
                if !matches!(map_mode.as_str(), "fog" | "terrain" | "live" | "none") {
                    return Err("Invalid map_mode".to_string());
                }
                let new_cfg = ClientSettings {
                    server_url,
                    token: eff_token,
                    remember_token,
                    map_mode,
                };
                {
                    self.inner.lock().unwrap().settings = new_cfg.clone();
                }
                let synced = match self.sync_server_state() {
                    Ok(v) => v,
                    Err(e) => {
                        self.inner.lock().unwrap().settings = old;
                        return Err(e);
                    }
                };
                self.env.save_settings_disk(&new_cfg)?;
                self.spectator.update_control(json!({
                    "server_url": new_cfg.server_url,
                    "token_configured": !new_cfg.token.is_empty(),
                    "remember_token": new_cfg.remember_token,
                    "map_mode": new_cfg.map_mode,
                }));
                let mut resp = synced.as_object().cloned().unwrap_or_default();
                resp.insert("ok".into(), json!(true));
                Ok(Value::Object(resp))
            }

            "/api/game/launch" => {
                // Held across the launch so an in-flight poll cannot overwrite `launching` with stale state.
                let _probe = self.probe_lock.lock().unwrap();
                if !self.env.find_civ6_pids()?.is_empty() {
                    return Err(
                        "检测到《文明 6》已在运行；如果是从 Steam 直接点开的，请先关闭后再点击一键启动。"
                            .to_string(),
                    );
                }
                self.launch_game_with_tuner()
            }

            "/api/game/restart" => {
                {
                    let g = self.inner.lock().unwrap();
                    if g.starting || g.session_active.load(Ordering::SeqCst) {
                        return Err("托管进行中，不能重启游戏；请先停止托管。".to_string());
                    }
                }
                // Held for probe + close + relaunch: a poll that started before the restart would
                // otherwise publish its stale `running_no_tuner` over the new `launching` state.
                let _probe = self.probe_lock.lock().unwrap();
                if let TunerProbeResult::Connected { .. } = self.env.probe_tuner() {
                    return Err("游戏已经和客户端连上了，不需要重启。".to_string());
                }
                let closed = self.env.terminate_civ6()?;
                crate::diag::append_log(&format!("[game] restart: closed {closed} CivilizationVI.exe process(es)"));
                {
                    let mut g = self.inner.lock().unwrap();
                    g.seen_pids.clear();
                    g.tuner_ok_pids.clear();
                    g.launched_at = None;
                }
                self.launch_game_with_tuner()
            }

            "/api/game/refresh" => {
                let game = self.poll_game_once(false)?;
                Ok(json!({"ok": true, "game": game}))
            }

            "/api/update/check" => {
                // Version check only: an invalid or expired invite code must not block updating.
                let (_, cfg, upd_val) = self.sync_bootstrap_and_update()?;
                Ok(json!({"ok": true, "bootstrap": cfg, "update": upd_val}))
            }

            "/api/update/apply" => {
                let mut mf = self.inner.lock().unwrap().latest_manifest.clone();
                if mf.is_none() {
                    self.sync_bootstrap_and_update()?;
                    mf = self.inner.lock().unwrap().latest_manifest.clone();
                }
                let Some(manifest) = mf else {
                    return Err("当前已是最新版本，无可用更新包。".to_string());
                };
                self.stop_session();
                let server_url = self.current_settings().server_url;
                apply_update_and_restart(&manifest, &server_url, &self.public_key_b64, VERSION)?;
                self.trigger_shutdown();
                Ok(json!({"ok": true}))
            }

            "/api/portal/open" => self.open_portal(),

            "/api/session/start" => self.start_session(&payload),

            "/api/session/stop" => {
                self.stop_session();
                Ok(json!({"ok": true}))
            }

            "/api/app/shutdown" => {
                self.trigger_shutdown();
                Ok(json!({"ok": true}))
            }

            "/api/app/diagnostics" => Ok(json!({"ok": true, "report": self.diagnostics_report()})),

            other => Err(format!("Unsupported endpoint: {other}")),
        }
    }

    /// Copy-paste report for the QQ group (no token / key material).
    pub fn diagnostics_report(&self) -> String {
        let cfg = self.current_settings();
        let snap = self.spectator.snapshot();
        let s = |k: &str| match snap.get(k) {
            Some(Value::Null) | None => "无".to_string(),
            Some(Value::String(v)) => v.clone(),
            Some(v) => v.to_string(),
        };
        let game = snap.get("game").cloned().unwrap_or(Value::Null);
        let extra = vec![
            format!("服务器：{}", cfg.server_url),
            format!("邀请码：{}", if cfg.token.trim().is_empty() { "未填写" } else { "已填写" }),
            format!("托管中：{}", s("running")),
            format!("状态：{}", s("status_zh")),
            format!("对局：game_id={} 回合={}", s("game_id"), s("turn")),
            format!(
                "游戏状态：{}",
                game.get("status").and_then(|v| v.as_str()).unwrap_or("未知")
            ),
            format!("托管文明：{}", s("selected_players")),
            format!("已用额度：${}", s("used_usd")),
            format!("最近错误：{}", s("fatal_error")),
        ];
        crate::diag::build_report(&extra)
    }

    pub fn start_session(self: &Arc<Self>, payload: &Value) -> Result<Value, String> {
        {
            let mut g = self.inner.lock().unwrap();
            if g.starting || g.session_active.load(Ordering::SeqCst) {
                return Err("当前已有托管会话正在运行".to_string());
            }
            g.starting = true;
        }
        struct ResetStarting<'a>(&'a DesktopController);
        impl Drop for ResetStarting<'_> {
            fn drop(&mut self) {
                self.0.inner.lock().unwrap().starting = false;
            }
        }
        let _reset = ResetStarting(self);

        let settings = self.current_settings();
        let tok = settings.token.trim().to_string();
        if tok.is_empty() {
            return Err("请先在上方填写并保存您的邀请码".to_string());
        }

        let synced = self.sync_server_state()?;
        if synced["update"]["required"].as_bool() == Some(true) {
            let min_v = synced["bootstrap"]["min_client_version"]
                .as_str()
                .unwrap_or("");
            return Err(format!(
                "服务端要求最低客户端版本 v{min_v}，请先点击“立即更新”。"
            ));
        }

        let (players_spec, selected_val) = match payload.get("players") {
            Some(Value::Array(arr)) => {
                if arr.is_empty() {
                    return Err("请至少勾选 1 个要托管的电脑文明".to_string());
                }
                let mut parts = Vec::with_capacity(arr.len());
                for x in arr {
                    let n = x
                        .as_i64()
                        .ok_or_else(|| "无效的文明编号".to_string())?;
                    parts.push(n.to_string());
                }
                (parts.join(","), Value::Array(arr.clone()))
            }
            other => {
                let s = other
                    .and_then(|v| v.as_str())
                    .unwrap_or("rival")
                    .trim()
                    .to_string();
                if s.is_empty() {
                    return Err("请指定要托管的文明".to_string());
                }
                (s.clone(), json!([s]))
            }
        };

        let game = self.poll_game_once(true)?;
        if game.get("status").and_then(|v| v.as_str()) != Some("ingame_ready") {
            return Err("请先进入单人游戏局内地图，再开始托管".to_string());
        }

        let map_mode = payload
            .get("map_mode")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let s = settings.map_mode.trim();
                (!s.is_empty()).then_some(s)
            })
            .or_else(|| synced["bootstrap"]["default_map_mode"].as_str())
            .unwrap_or("fog")
            .trim()
            .to_string();
        if !matches!(map_mode.as_str(), "fog" | "terrain" | "live" | "none") {
            return Err(format!("Invalid map_mode: {map_mode:?}"));
        }

        let base_http = normalize_http_base(&settings.server_url)?;
        let parsed = Url::parse(&base_http).map_err(|e| format!("Invalid server_url: {e}"))?;
        let ws_scheme = if parsed.scheme() == "https" { "wss" } else { "ws" };
        let mut ws_url = Url::parse(&format!(
            "{ws_scheme}://{}{}/v1/session",
            parsed.host_str().unwrap_or("127.0.0.1"),
            parsed.port().map(|p| format!(":{p}")).unwrap_or_default()
        ))
        .map_err(|e| format!("Build ws URL failed: {e}"))?;
        {
            let mut qp = ws_url.query_pairs_mut();
            qp.append_pair("players", &players_spec)
                .append_pair("map_mode", &map_mode)
                .append_pair("client_version", VERSION);
            if let Some(vg_val) = payload.get("victory_goals") {
                let vg_str = match vg_val {
                    Value::String(s) => s.trim().to_string(),
                    Value::Object(map) => {
                        let mut pairs: Vec<String> = map
                            .iter()
                            .filter_map(|(k, v)| {
                                v.as_str()
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(|s| format!("{}:{s}", k.trim()))
                            })
                            .collect();
                        pairs.sort();
                        pairs.join(",")
                    }
                    _ => String::new(),
                };
                if !vg_str.is_empty() {
                    qp.append_pair("victory_goals", &vg_str);
                }
            }
            if self.allow_test_human {
                qp.append_pair("allow_test_human", "1");
                if payload
                    .get("continue_after_victory")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    qp.append_pair("continue_after_victory", "1");
                }
                for key in [
                    "game_id",
                    "decision_provider",
                    "decision_model",
                    "plan_provider",
                    "plan_model",
                    "plan_effort",
                ] {
                    if let Some(s) = payload
                        .get(key)
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                    {
                        qp.append_pair(key, s);
                    }
                }
                for key in ["rounds", "plan_every", "max_decisions_per_turn", "checkpoint_every"] {
                    if let Some(n) = payload.get(key).and_then(|v| v.as_i64()) {
                        qp.append_pair(key, &n.to_string());
                    }
                }
            }
        }
        let ws_url_str = ws_url.to_string();

        self.spectator.reset_session_view("正在连接云端大脑...");
        self.spectator.update_control(json!({
            "running": true,
            "selected_players": selected_val,
        }));

        let guard = Arc::new(ClientRPCHandler::new(
            Some(self.spectator.clone()),
            Some(CURRENT_STEAM_BUILD),
            self.allow_test_human,
        ));
        let session_active = Arc::new(AtomicBool::new(true));
        let this = Arc::clone(self);
        let guard_bg = Arc::clone(&guard);
        let active_bg = Arc::clone(&session_active);
        let auth_hdr = format!("Bearer {tok}");

        let th = thread::Builder::new()
            .name("civ6-ws-session".into())
            .spawn(move || {
                let headers = vec![("Authorization".to_string(), auth_hdr)];
                let backoff_secs: [u64; 6] = [2, 3, 5, 8, 12, 15];
                let mut ever_connected = false;
                let mut retry_idx: usize = 0;

                let is_non_retryable_http = |msg: &str| {
                    let low = msg.to_ascii_lowercase();
                    low.contains("401")
                        || low.contains("402")
                        || low.contains("403")
                        || low.contains("400")
                        || low.contains("404")
                        || low.contains("426")
                };
                let is_fast_server_reload = |msg: &str| {
                    let low = msg.to_ascii_lowercase();
                    low.contains("503") || low.contains("1001") || low.contains("4012") || low.contains("draining")
                };

                let run_res: Result<(), crate::ws_transport::WsError> = loop {
                    if this.inner.lock().unwrap().stop_requested {
                        break Ok(());
                    }
                    let conn_res = WebSocketClient::connect(&ws_url_str, &headers, Duration::from_secs(20));
                    let mut ws = match conn_res {
                        Ok(ws) => ws,
                        Err(err) => {
                            let user_stopped = this.inner.lock().unwrap().stop_requested;
                            let max_tries = if ever_connected { backoff_secs.len() } else { 2 };
                            let can_retry = !user_stopped
                                && retry_idx < max_tries
                                && matches!(&err, crate::ws_transport::WsError::Transport(m) if !is_non_retryable_http(m));
                            if can_retry {
                                let fast = matches!(&err, crate::ws_transport::WsError::Transport(m) if is_fast_server_reload(m));
                                let wait_s = if fast && retry_idx == 0 { 1 } else { backoff_secs[retry_idx] };
                                retry_idx += 1;
                                this.spectator.push(&json!({
                                    "kind": "status",
                                    "status_zh": if ever_connected {
                                        format!("网络波动，正在自动重连 ({retry_idx}/{max_tries})...")
                                    } else {
                                        format!("云端繁忙，正在重试连接 ({retry_idx}/{max_tries})...")
                                    },
                                }));
                                let mut elapsed_ms = 0u64;
                                while elapsed_ms < wait_s * 1000 {
                                    if this.inner.lock().unwrap().stop_requested {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(200));
                                    elapsed_ms += 200;
                                }
                                continue;
                            }
                            break Err(err);
                        }
                    };

                    let was_reconnect = ever_connected;
                    ever_connected = true;
                    retry_idx = 0;

                    let ch = ws.close_handle();
                    {
                        let mut g = this.inner.lock().unwrap();
                        if g.stop_requested {
                            ws.close();
                            break Ok(());
                        }
                        g.ws_close = Some(ch);
                    }
                    this.spectator.push(&json!({
                        "kind": "status",
                        "status_zh": if was_reconnect { "已自动重连云端大脑" } else { "已连云端大脑" }
                    }));

                    match ws.run_rpc_loop(
                        |method, params| guard_bg.handle(method, params),
                        |ev| {
                            this.spectator.push(ev);
                        },
                    ) {
                        Ok(()) => break Ok(()),
                        Err(err) => {
                            {
                                let mut g = this.inner.lock().unwrap();
                                g.ws_close = None;
                            }
                            let user_stopped = this.inner.lock().unwrap().stop_requested;
                            let can_retry = !user_stopped
                                && retry_idx < backoff_secs.len()
                                && matches!(&err, crate::ws_transport::WsError::Transport(m) if !is_non_retryable_http(m));
                            if can_retry {
                                let fast = matches!(&err, crate::ws_transport::WsError::Transport(m) if is_fast_server_reload(m));
                                let wait_s = if fast && retry_idx == 0 { 1 } else { backoff_secs[retry_idx] };
                                retry_idx += 1;
                                this.spectator.push(&json!({
                                    "kind": "status",
                                    "status_zh": if fast {
                                        format!("云端平滑切换中，正在无感重连 ({retry_idx}/{})...", backoff_secs.len())
                                    } else {
                                        format!("网络波动，正在自动重连 ({retry_idx}/{})...", backoff_secs.len())
                                    },
                                }));
                                let mut elapsed_ms = 0u64;
                                while elapsed_ms < wait_s * 1000 {
                                    if this.inner.lock().unwrap().stop_requested {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(200));
                                    elapsed_ms += 200;
                                }
                                continue;
                            }
                            break Err(err);
                        }
                    }
                };

                if let Err(err) = run_res {
                    let user_stopped = this.inner.lock().unwrap().stop_requested;
                    if !user_stopped {
                        crate::diag::append_log(&format!("[session fatal] {err}"));
                        this.spectator.push(&json!({
                            "kind": "fatal_error",
                            "error_type": "SessionError",
                            "message": crate::diag::friendly_error(&err.to_string()),
                        }));
                    }
                }

                guard_bg.close();
                active_bg.store(false, Ordering::SeqCst);
                {
                    let mut g = this.inner.lock().unwrap();
                    g.ws_close = None;
                    g.guard = None;
                }
                this.spectator.update_control(json!({"running": false}));
                let _ = this.sync_server_state();
            })
            .map_err(|e| format!("Failed spawning session thread: {e}"))?;

        {
            let mut g = self.inner.lock().unwrap();
            g.stop_requested = false;
            g.guard = Some(guard);
            g.session_active = session_active;
            g.session_thread = Some(th);
        }
        Ok(json!({"ok": true}))
    }

    pub fn stop_session(&self) {
        let (ws_close, guard, th, was_active) = {
            let mut g = self.inner.lock().unwrap();
            g.stop_requested = true;
            let active = g.ws_close.is_some()
                || g.guard.is_some()
                || g.session_active.load(Ordering::SeqCst);
            (
                g.ws_close.take(),
                g.guard.take(),
                g.session_thread.take(),
                active,
            )
        };
        if let Some(ch) = ws_close {
            ch.close();
        }
        if let Some(handle) = th {
            // Bounded wait (up to 8s) so stop never blocks UI indefinitely
            let deadline = Instant::now() + Duration::from_secs(8);
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        if let Some(g) = guard {
            g.close();
        }
        if was_active {
            self.spectator.update_control(json!({
                "running": false,
                "status_zh": "已停止托管（已交回原版 AI）",
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::RngCore;
    use std::sync::atomic::AtomicU64;
    use tiny_http::{Response, Server};

    struct FakeEnv {
        now_ms: AtomicU64,
        pids: Mutex<Vec<u32>>,
        probe_mode: Mutex<u8>, // 0=io_err, 1=menu, 2=ingame
        opened_urls: Mutex<Vec<String>>,
        saved_cfgs: Mutex<Vec<ClientSettings>>,
        tuner_opt: Mutex<civ6_locator::TunerOption>,
        ensure_calls: AtomicU64,
        terminate_calls: AtomicU64,
    }

    impl FakeEnv {
        fn new(t_sec: f64) -> Arc<Self> {
            Arc::new(Self {
                now_ms: AtomicU64::new((t_sec * 1000.0) as u64),
                pids: Mutex::new(vec![]),
                probe_mode: Mutex::new(0),
                opened_urls: Mutex::new(vec![]),
                saved_cfgs: Mutex::new(vec![]),
                tuner_opt: Mutex::new(civ6_locator::TunerOption::Disabled),
                ensure_calls: AtomicU64::new(0),
                terminate_calls: AtomicU64::new(0),
            })
        }
        fn set_now(&self, t_sec: f64) {
            self.now_ms.store((t_sec * 1000.0) as u64, Ordering::SeqCst);
        }
    }

    impl ControllerEnv for FakeEnv {
        fn now_secs(&self) -> f64 {
            self.now_ms.load(Ordering::SeqCst) as f64 / 1000.0
        }
        fn find_civ6_pids(&self) -> Result<Vec<u32>, String> {
            Ok(self.pids.lock().unwrap().clone())
        }
        fn launch_civ6(&self) -> Result<u32, String> {
            Ok(4242)
        }
        fn ensure_tuner_enabled(&self) -> Result<civ6_locator::TunerEnsure, String> {
            self.ensure_calls.fetch_add(1, Ordering::SeqCst);
            let mut opt = self.tuner_opt.lock().unwrap();
            if *opt == civ6_locator::TunerOption::Enabled {
                return Ok(civ6_locator::TunerEnsure::AlreadyEnabled);
            }
            *opt = civ6_locator::TunerOption::Enabled;
            Ok(civ6_locator::TunerEnsure::Enabled { backup: PathBuf::from("AppOptions.txt.h2o-backup") })
        }
        fn read_tuner_option(&self) -> Result<civ6_locator::TunerOption, String> {
            Ok(self.tuner_opt.lock().unwrap().clone())
        }
        fn terminate_civ6(&self) -> Result<usize, String> {
            self.terminate_calls.fetch_add(1, Ordering::SeqCst);
            let mut p = self.pids.lock().unwrap();
            let n = p.len();
            p.clear();
            Ok(n)
        }
        fn probe_tuner(&self) -> TunerProbeResult {
            match *self.probe_mode.lock().unwrap() {
                0 => TunerProbeResult::IoError("booting".into()),
                1 => TunerProbeResult::Connected {
                    states: ["MainMenu".to_string()].into_iter().collect(),
                    ctx: None,
                    runtime_err: None,
                },
                _ => TunerProbeResult::Connected {
                    states: ["InGame".to_string(), "GameCore_Tuner".to_string()]
                        .into_iter()
                        .collect(),
                    ctx: Some(json!({
                        "is_multiplayer": false,
                        "turn": 1,
                        "game_id": "test-g1",
                        "human": 0,
                        "players": [
                            {"id": 0, "human": true, "alive": true},
                            {"id": 1, "human": false, "alive": true},
                        ],
                    })),
                    runtime_err: None,
                },
            }
        }
        fn open_url(&self, url: &str) -> Result<(), String> {
            self.opened_urls.lock().unwrap().push(url.to_string());
            Ok(())
        }
        fn save_settings_disk(&self, cfg: &ClientSettings) -> Result<(), String> {
            self.saved_cfgs.lock().unwrap().push(cfg.clone());
            Ok(())
        }
    }

    #[test]
    fn launch_and_loading_grace_state_machine() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(1000.0);
        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings {
                server_url: "https://example.org".into(),
                token: "civ6_tok".into(),
                remember_token: true,
                map_mode: "fog".into(),
            },
            env.clone(),
            false,
            PUBLIC_KEY_B64,
        );

        let res = ctrl.handle_action("/api/game/launch", json!({})).unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["tuner"], json!("enabled_now"));
        assert_eq!(env.ensure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(st.snapshot()["game"]["status"], "launching");

        // Steam handoff empty PID within 15s -> launching
        env.set_now(1005.0);
        assert_eq!(ctrl.poll_game_once(false).unwrap()["status"], "launching");

        // PID spawned, FireTuner not ready at +20s -> launching
        *env.pids.lock().unwrap() = vec![4242];
        env.set_now(1020.0);
        assert_eq!(ctrl.poll_game_once(false).unwrap()["status"], "launching");

        // Past 90s grace -> running_no_tuner, reporting the AppOptions switch state
        env.set_now(1100.0);
        let info = ctrl.poll_game_once(false).unwrap();
        assert_eq!(info["status"], "running_no_tuner");
        assert_eq!(info["tuner_option"], "enabled");

        // FireTuner reaches menu, then transient freeze -> loading
        *env.probe_mode.lock().unwrap() = 1;
        env.set_now(1105.0);
        assert_eq!(ctrl.poll_game_once(false).unwrap()["status"], "menu");

        *env.probe_mode.lock().unwrap() = 0;
        env.set_now(1110.0);
        assert_eq!(ctrl.poll_game_once(false).unwrap()["status"], "loading");
    }

    #[test]
    fn restart_enables_tuner_then_relaunches() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(2000.0);
        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings {
                server_url: "https://example.org".into(),
                token: "civ6_tok".into(),
                remember_token: true,
                map_mode: "fog".into(),
            },
            env.clone(),
            false,
            PUBLIC_KEY_B64,
        );

        // Game opened outside the client long ago with FireTuner switched off.
        *env.pids.lock().unwrap() = vec![77];
        env.set_now(2001.0);
        ctrl.poll_game_once(false).unwrap();
        env.set_now(2100.0);
        let info = ctrl.poll_game_once(false).unwrap();
        assert_eq!(info["status"], "running_no_tuner");
        assert_eq!(info["tuner_option"], "disabled");

        // Plain launch refuses while the game runs.
        assert!(ctrl.handle_action("/api/game/launch", json!({})).is_err());

        let res = ctrl.handle_action("/api/game/restart", json!({})).unwrap();
        assert_eq!(res["tuner"], json!("enabled_now"));
        assert_eq!(env.terminate_calls.load(Ordering::SeqCst), 1);
        assert_eq!(st.snapshot()["game"]["status"], "launching");

        // Restart is refused once FireTuner answers.
        *env.pids.lock().unwrap() = vec![4242];
        *env.probe_mode.lock().unwrap() = 1;
        let err = ctrl.handle_action("/api/game/restart", json!({})).unwrap_err();
        assert!(err.contains("不需要重启"));
        assert_eq!(env.terminate_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn update_check_works_with_rejected_invite_code() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        use crate::updater::canonical_manifest_bytes;

        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let sk = SigningKey::from_bytes(&secret);
        let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
        let mut mf = json!({
            "version": "9.9.9",
            "min_required_version": "0.0.1",
            "url": "/v1/releases/app.exe",
            "sha256": "a".repeat(64),
            "size": 10,
            "release_notes_zh": "new",
        });
        let sig = sk.sign(&canonical_manifest_bytes(&mf).unwrap());
        mf["signature"] = Value::String(B64.encode(sig.to_bytes()));

        let srv = Server::http("127.0.0.1:0").unwrap();
        let port = srv.server_addr().to_ip().unwrap().port();
        let me_calls = Arc::new(AtomicU64::new(0));
        let me_calls_bg = Arc::clone(&me_calls);
        let srv_handle = thread::spawn(move || {
            for _ in 0..6 {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_secs(3)) else { break };
                let (code, body) = match req.url() {
                    "/v1/bootstrap" => (200, json!({"config": {"default_map_mode": "fog", "min_client_version": "0.0.1"}})),
                    "/v1/update/manifest.json" => (200, mf.clone()),
                    "/v1/me" => {
                        me_calls_bg.fetch_add(1, Ordering::SeqCst);
                        (401, json!({"ok": false, "error": "Invalid bearer token"}))
                    }
                    _ => (404, json!({"error": "404"})),
                };
                let resp = Response::from_string(body.to_string())
                    .with_status_code(code)
                    .with_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap());
                let _ = req.respond(resp);
            }
        });

        let st = SpectatorState::new(Some(HashMap::new()), false);
        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings {
                server_url: format!("http://127.0.0.1:{port}"),
                token: "civ6_revoked".into(),
                remember_token: true,
                map_mode: "fog".into(),
            },
            FakeEnv::new(100.0),
            false,
            &pub_b64,
        );

        // Full sync still reports the bad invite code, but only after publishing the update banner.
        let err = ctrl.sync_server_state().unwrap_err();
        assert!(err.contains("邀请码验证失败"), "{err}");
        assert_eq!(st.snapshot()["update"]["available"], json!(true));

        // "检查更新" never touches the invite code.
        let calls_before = me_calls.load(Ordering::SeqCst);
        let res = ctrl.handle_action("/api/update/check", json!({})).unwrap();
        assert_eq!(res["update"]["available"], json!(true));
        assert_eq!(res["update"]["latest_version"], json!("9.9.9"));
        assert_eq!(me_calls.load(Ordering::SeqCst), calls_before);
        drop(ctrl);
        let _ = srv_handle.join();
    }

    #[test]
    fn settings_preserve_token_and_portal_url_guard() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        use crate::updater::canonical_manifest_bytes;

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

        let srv = Server::http("127.0.0.1:0").unwrap();
        let port = srv.server_addr().to_ip().unwrap().port();
        let bad_ticket = Arc::new(AtomicBool::new(true));
        let bad_ticket_bg = Arc::clone(&bad_ticket);
        let mf_bg = mf.clone();
        let srv_handle = thread::spawn(move || {
            for _ in 0..8 {
                let Ok(Some(req)) = srv.recv_timeout(Duration::from_secs(3)) else { break };
                let url = req.url().to_string();
                let body = match url.as_str() {
                    "/v1/bootstrap" => json!({"config": {"default_map_mode": "fog", "min_client_version": "0.0.1"}}),
                    "/v1/me" => json!({"account": {"label": "ok"}}),
                    "/v1/update/manifest.json" => mf_bg.clone(),
                    "/v1/player/ticket" => {
                        if bad_ticket_bg.load(Ordering::SeqCst) {
                            json!({"login_url": "//evil.example/steal"})
                        } else {
                            json!({"login_url": "/auth/ticket?t=tkt_123"})
                        }
                    }
                    _ => json!({"error": "404"}),
                };
                let resp = Response::from_string(body.to_string()).with_header(
                    tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap(),
                );
                let _ = req.respond(resp);
            }
        });

        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(100.0);
        let base = format!("http://127.0.0.1:{port}");
        let ctrl = DesktopController::with_env(
            st,
            ClientSettings {
                server_url: base.clone(),
                token: "civ6_saved_token_1".into(),
                remember_token: true,
                map_mode: "fog".into(),
            },
            env.clone(),
            false,
            &pub_b64,
        );

        // Partial update with empty token preserves existing token
        ctrl.handle_action("/api/settings", json!({"map_mode": "terrain", "token": ""}))
            .unwrap();
        assert_eq!(ctrl.current_settings().token, "civ6_saved_token_1");
        assert_eq!(ctrl.current_settings().map_mode, "terrain");

        // Bad login_url rejected
        let err = ctrl.handle_action("/api/portal/open", json!({})).unwrap_err();
        assert!(err.contains("有效登录地址"));

        // Valid /auth/ticket?t= opens full URL
        bad_ticket.store(false, Ordering::SeqCst);
        let ok = ctrl.handle_action("/api/portal/open", json!({})).unwrap();
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(
            env.opened_urls.lock().unwrap().as_slice(),
            &[format!("{base}/auth/ticket?t=tkt_123")]
        );

        // Explicit clear_token clears saved token
        ctrl.handle_action("/api/settings", json!({"clear_token": true}))
            .unwrap();
        assert_eq!(ctrl.current_settings().token, "");

        let _ = srv_handle.join();
    }
}
