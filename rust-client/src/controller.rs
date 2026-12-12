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
use crate::native_hooks::current_steam_build;
use crate::rpc_guard::ClientRPCHandler;
use crate::settings::{
    load_settings, normalize_map_mode, normalize_route, normalize_scenario, now_unix_secs,
    prune_saved_matches, sanitize_player_ids, save_settings, ClientSettings,
    PendingLobbySelection, PendingResume, SavedMatchPrefs,
};
use crate::tuner::{Tuner, TunerExec};
use crate::updater::{
    check_for_update, download_verified_update_with_progress, fetch_json, normalize_http_base,
    post_json, spawn_swap_helper, version_lt, DownloadProgress, PUBLIC_KEY_B64,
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
    fn set_observer_mode(&self, enable: bool, return_player: i32) -> Result<Value, String> {
        Ok(json!({
            "active": enable,
            "local_player": if enable { 1000 } else { return_player },
            "return_player": return_player,
        }))
    }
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

    fn set_observer_mode(&self, enable: bool, return_player: i32) -> Result<Value, String> {
        let mut t = Tuner::connect_default()?;
        local_queries::set_observer_mode(&mut t, enable, return_player)
    }
}

#[derive(Debug, Clone)]
struct ActiveSessionPrefs {
    game_id: Option<String>,
    players: Vec<i64>,
    scenario: String,
    route: String,
    map_mode: String,
}

struct CtrlInner {
    settings: ClientSettings,
    ws_close: Option<Arc<WebSocketCloseHandle>>,
    guard: Option<Arc<ClientRPCHandler>>,
    session_thread: Option<thread::JoinHandle<()>>,
    session_active: Arc<AtomicBool>,
    retry_now_flag: Arc<AtomicBool>,
    active_session: Option<ActiveSessionPrefs>,
    starting: bool,
    stop_requested: bool,
    latest_manifest: Option<Value>,
    mirror_http_base: Option<String>,
    auto_update_enabled: bool,
    auto_update_in_progress: bool,
    auto_update_attempted_version: Option<String>,
    auto_update_state: String,
    auto_update_error: Option<String>,
    auto_update_progress: Option<Value>,
    launched_at: Option<f64>,
    seen_pids: HashMap<u32, f64>,
    tuner_ok_pids: HashSet<u32>,
    last_difficulty: Option<String>,
    last_origin_human_id: Option<i64>,
    last_context_game_id: Option<String>,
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
                retry_now_flag: Arc::new(AtomicBool::new(false)),
                active_session: None,
                starting: false,
                stop_requested: false,
                latest_manifest: None,
                mirror_http_base: None,
                auto_update_enabled: false,
                auto_update_in_progress: false,
                auto_update_attempted_version: None,
                auto_update_state: "idle".to_string(),
                auto_update_error: None,
                auto_update_progress: None,
                launched_at: None,
                seen_pids: HashMap::new(),
                tuner_ok_pids: HashSet::new(),
                last_difficulty: None,
                last_origin_human_id: None,
                last_context_game_id: None,
            }),
            on_shutdown: Mutex::new(None),
        })
    }

    pub fn set_on_shutdown(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.on_shutdown.lock().unwrap() = Some(Arc::clone(&cb));
        if self.stop_event.load(Ordering::SeqCst) {
            cb();
        }
    }

    pub fn enable_auto_update(&self) {
        self.inner.lock().unwrap().auto_update_enabled = true;
    }

    fn set_update_auto_state(&self, auto_state: &str, auto_error: Option<&str>) {
        let progress = {
            let mut g = self.inner.lock().unwrap();
            g.auto_update_state = auto_state.to_string();
            g.auto_update_error = auto_error.map(|s| s.to_string());
            if auto_state != "downloading" {
                g.auto_update_progress = None;
            } else if g.auto_update_progress.is_none() {
                g.auto_update_progress = Some(json!({
                    "downloaded": 0u64,
                    "total": 0u64,
                    "pct": 0u64,
                    "speed_bps": 0u64,
                }));
            }
            g.auto_update_progress.clone()
        };
        let mut upd_obj = self
            .spectator
            .field("update")
            .as_object()
            .cloned()
            .unwrap_or_default();
        upd_obj.insert("auto_state".into(), json!(auto_state));
        upd_obj.insert(
            "auto_error".into(),
            auto_error.map(|s| json!(s)).unwrap_or(Value::Null),
        );
        upd_obj.insert("progress".into(), progress.unwrap_or(Value::Null));
        self.spectator
            .update_control(json!({"update": Value::Object(upd_obj)}));
    }

    fn set_update_download_progress(&self, prog: DownloadProgress) {
        let pct = if prog.total > 0 {
            prog.downloaded.saturating_mul(100).checked_div(prog.total).unwrap_or(0).min(100)
        } else {
            0
        };
        let pval = json!({
            "downloaded": prog.downloaded,
            "total": prog.total,
            "pct": pct,
            "speed_bps": prog.speed_bps,
        });
        {
            let mut g = self.inner.lock().unwrap();
            if g.auto_update_state != "downloading" {
                return;
            }
            g.auto_update_progress = Some(pval.clone());
        }
        let mut upd_obj = self
            .spectator
            .field("update")
            .as_object()
            .cloned()
            .unwrap_or_default();
        upd_obj.insert("progress".into(), pval);
        self.spectator
            .update_control(json!({"update": Value::Object(upd_obj)}));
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

    fn resolve_match_prefs(&self, game_id: Option<&str>, players: &[Value]) -> Value {
        let now = now_unix_secs();
        let g = self.inner.lock().unwrap();
        if let Some(gid) = game_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(pref) = g.settings.saved_matches.get(gid) {
                if !pref.players.is_empty() {
                    return json!({
                        "key": gid,
                        "players": pref.players,
                        "scenario": pref.scenario,
                        "route": pref.route,
                    });
                }
            }
        }
        let fp = lobby_fingerprint(players);
        if !fp.is_empty() {
            if let Some(pl) = &g.settings.pending_lobby {
                if pl.expires_at >= now && pl.lobby_fingerprint == fp && !pl.players.is_empty() {
                    return json!({
                        "key": format!("lobby:{fp}"),
                        "players": pl.players,
                        "scenario": pl.scenario,
                        "route": pl.route,
                    });
                }
            }
        }
        Value::Null
    }

    fn persist_match_prefs(&self, game_id: &str, players: &[i64], scenario: &str, route: &str) {
        let gid = game_id.trim();
        let clean_players = sanitize_player_ids(players);
        if gid.is_empty() || clean_players.is_empty() {
            return;
        }
        let scen = normalize_scenario(scenario);
        let rt = if scen != "standard" {
            "auto".to_string()
        } else {
            normalize_route(route)
        };
        let pref = SavedMatchPrefs {
            players: clean_players.clone(),
            scenario: scen.clone(),
            route: rt.clone(),
            updated_at: now_unix_secs(),
        };
        let cfg_snapshot = {
            let mut g = self.inner.lock().unwrap();
            if let Some(cur) = g.settings.saved_matches.get(gid) {
                if cur.players == pref.players && cur.scenario == pref.scenario && cur.route == pref.route {
                    return;
                }
            }
            g.settings.saved_matches.insert(gid.to_string(), pref);
            prune_saved_matches(&mut g.settings.saved_matches);
            g.settings.pending_lobby = None;
            g.settings.clone()
        };
        if let Err(e) = self.env.save_settings_disk(&cfg_snapshot) {
            crate::diag::append_log(&format!("[settings] save match prefs failed: {e}"));
        }
        self.spectator.update_control(json!({
            "match_prefs": {
                "key": gid,
                "players": clean_players,
                "scenario": scen,
                "route": rt,
            }
        }));
    }

    /// Persist active session (for automatic reconnect after update) or current lobby selection
    /// right before applying an update and restarting.
    fn save_pre_update_state(&self, payload: &Value) {
        let now = now_unix_secs();
        let (snap_game_id, snap_game) = (self.spectator.field("game_id"), self.spectator.field("game"));
        let snap_gid = snap_game_id
            .as_str()
            .or_else(|| snap_game.get("game_id").and_then(|v| v.as_str()))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let (active_opt, was_active) = {
            let g = self.inner.lock().unwrap();
            let active = g.session_active.load(Ordering::SeqCst);
            (g.active_session.clone(), active)
        };

        if was_active {
            if let Some(act) = active_opt {
                let players = sanitize_player_ids(&act.players);
                let gid = act
                    .game_id
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| snap_gid.clone());
                if let (Some(gid), false) = (gid, players.is_empty()) {
                    let scen = normalize_scenario(&act.scenario);
                    let rt = if scen != "standard" {
                        "auto".to_string()
                    } else {
                        normalize_route(&act.route)
                    };
                    let mm = normalize_map_mode(&act.map_mode);
                    let cfg_snapshot = {
                        let mut g = self.inner.lock().unwrap();
                        g.settings.saved_matches.insert(
                            gid.clone(),
                            SavedMatchPrefs {
                                players: players.clone(),
                                scenario: scen.clone(),
                                route: rt.clone(),
                                updated_at: now,
                            },
                        );
                        prune_saved_matches(&mut g.settings.saved_matches);
                        g.settings.pending_resume = Some(PendingResume {
                            game_id: gid.clone(),
                            players: players.clone(),
                            scenario: scen,
                            route: rt,
                            map_mode: mm,
                            expires_at: now + 180,
                        });
                        g.settings.pending_lobby = None;
                        g.settings.clone()
                    };
                    if let Err(e) = self.env.save_settings_disk(&cfg_snapshot) {
                        crate::diag::append_log(&format!("[update] save pending_resume failed: {e}"));
                    } else {
                        crate::diag::append_log(&format!(
                            "[update] saved pending_resume for gid={gid} players={players:?}"
                        ));
                    }
                    return;
                }
            }
        }

        // Not actively hosting: preserve whatever the player has selected in the lobby.
        let lobby_players: Vec<i64> = payload
            .get("players")
            .and_then(|v| v.as_array())
            .map(|arr| {
                let raw: Vec<i64> = arr.iter().filter_map(|x| x.as_i64()).collect();
                sanitize_player_ids(&raw)
            })
            .unwrap_or_default();
        if lobby_players.is_empty() {
            return;
        }
        let scen = normalize_scenario(
            payload.get("scenario").and_then(|v| v.as_str()).unwrap_or("standard"),
        );
        let rt = if scen != "standard" {
            "auto".to_string()
        } else {
            normalize_route(payload.get("route").and_then(|v| v.as_str()).unwrap_or("auto"))
        };
        if let Some(gid) = snap_gid {
            self.persist_match_prefs(&gid, &lobby_players, &scen, &rt);
            return;
        }
        let game_players = snap_game
            .get("players")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let fp = lobby_fingerprint(&game_players);
        if fp.is_empty() {
            return;
        }
        let cfg_snapshot = {
            let mut g = self.inner.lock().unwrap();
            g.settings.pending_lobby = Some(PendingLobbySelection {
                lobby_fingerprint: fp,
                players: lobby_players,
                scenario: scen,
                route: rt,
                expires_at: now + 300,
            });
            g.settings.clone()
        };
        if let Err(e) = self.env.save_settings_disk(&cfg_snapshot) {
            crate::diag::append_log(&format!("[update] save pending_lobby failed: {e}"));
        }
    }

    /// After an auto-update restart, automatically resume hosting if the player was actively
    /// hosting the same match right before updating. Consumes the one-shot marker immediately so
    /// it can never loop.
    pub fn try_auto_resume_pending(self: &Arc<Self>) -> bool {
        let (pending, cfg_after_clear) = {
            let mut g = self.inner.lock().unwrap();
            let pr = g.settings.pending_resume.take();
            (pr, g.settings.clone())
        };
        let Some(pr) = pending else {
            return false;
        };
        let _ = self.env.save_settings_disk(&cfg_after_clear);

        let now = now_unix_secs();
        if pr.expires_at < now || pr.game_id.trim().is_empty() || pr.players.is_empty() {
            return false;
        }
        if self.stop_event.load(Ordering::Relaxed) || self.is_session_active() {
            return false;
        }

        // Probe the game (briefly waiting if Civ 6 is momentarily loading).
        let mut ready_game: Option<Value> = None;
        for attempt in 0..6 {
            if self.stop_event.load(Ordering::Relaxed) || self.is_session_active() {
                return false;
            }
            if let Ok(game) = self.poll_game_once(false) {
                let st = game.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if st == "ingame_ready" {
                    ready_game = Some(game);
                    break;
                }
                if st != "loading" && st != "launching" {
                    crate::diag::append_log(&format!(
                        "[auto-resume] skipped: game status is {st:?}"
                    ));
                    return false;
                }
            }
            if attempt < 5 {
                thread::sleep(Duration::from_millis(500));
            }
        }
        let Some(game) = ready_game else {
            return false;
        };
        let cur_gid = game
            .get("game_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if cur_gid != pr.game_id {
            crate::diag::append_log(&format!(
                "[auto-resume] skipped: game_id mismatch (expected {:?}, got {:?})",
                pr.game_id, cur_gid
            ));
            return false;
        }
        let alive_ai: HashSet<i64> = game
            .get("players")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter(|p| {
                p.get("human").and_then(|v| v.as_bool()) == Some(false)
                    && p.get("alive").and_then(|v| v.as_bool()).unwrap_or(true)
            })
            .filter_map(|p| p.get("id").and_then(|v| v.as_i64()))
            .collect();
        let filtered: Vec<i64> = pr
            .players
            .iter()
            .copied()
            .filter(|id| alive_ai.contains(id))
            .collect();
        if filtered.is_empty() {
            crate::diag::append_log("[auto-resume] skipped: no previously selected AI civs remain alive");
            return false;
        }
        let payload = build_resume_start_payload(&filtered, &pr.map_mode, &pr.scenario, &pr.route);
        match self.start_session(&payload) {
            Ok(_) => {
                crate::diag::append_log(&format!(
                    "[auto-resume] seamlessly resumed gid={} players={filtered:?}",
                    pr.game_id
                ));
                true
            }
            Err(e) => {
                crate::diag::append_log(&format!("[auto-resume] start_session failed: {e}"));
                false
            }
        }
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
        self.spectator.update_control(json!({"bootstrap": cfg}));

        let min_cv = cfg.get("min_client_version").and_then(|v| v.as_str());
        let upd = check_for_update(&base, VERSION, min_cv, &self.public_key_b64)?;
        let manifest = upd.get("manifest").filter(|v| !v.is_null()).cloned();
        let mut upd_public = upd.as_object().cloned().unwrap_or_default();
        upd_public.remove("manifest");
        let mirror_http_base = cfg
            .get("session_ws_url")
            .and_then(|v| v.as_str())
            .and_then(|ws| Url::parse(ws.trim()).ok())
            .and_then(|u| {
                let scheme = match u.scheme() {
                    "wss" => "https",
                    "ws" => "http",
                    _ => return None,
                };
                let host = u.host_str()?;
                let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
                Some(format!("{scheme}://{host}{port}"))
            });
        let (auto_state, auto_error, auto_progress) = {
            let mut g = self.inner.lock().unwrap();
            let prev_ver = g
                .latest_manifest
                .as_ref()
                .and_then(|m| m.get("version"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let next_ver = manifest
                .as_ref()
                .and_then(|m| m.get("version"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if next_ver.is_some() && next_ver != prev_ver && !g.auto_update_in_progress {
                g.auto_update_state = "idle".to_string();
                g.auto_update_error = None;
                g.auto_update_progress = None;
            }
            g.latest_manifest = manifest;
            g.mirror_http_base = mirror_http_base;
            (
                g.auto_update_state.clone(),
                g.auto_update_error.clone(),
                g.auto_update_progress.clone(),
            )
        };
        upd_public.insert("auto_state".into(), json!(auto_state));
        upd_public.insert(
            "auto_error".into(),
            auto_error.map(|s| json!(s)).unwrap_or(Value::Null),
        );
        upd_public.insert("progress".into(), auto_progress.unwrap_or(Value::Null));
        let upd_val = Value::Object(upd_public);
        self.spectator.update_control(json!({"update": upd_val}));
        Ok((base, cfg, upd_val))
    }

    /// Fetch and install a newer signed probe pack when the bootstrap advertises one for this
    /// client version. Never fatal: on any failure the current probes stay in use.
    fn sync_probe_pack(&self, base: &str, cfg: &Value, auth: &str) {
        let Some(info) = cfg.get("probe_pack").filter(|v| v.is_object()) else { return };
        let offered = info.get("pack_version").and_then(|v| v.as_u64()).unwrap_or(0);
        let in_range = |k: &str, newer_ok: bool| {
            info.get(k).and_then(|v| v.as_str()).is_some_and(|b| {
                if newer_ok { !version_lt(VERSION, b) } else { !version_lt(b, VERSION) }
            })
        };
        if offered <= crate::asset_pack::active_version() || !in_range("min_client_version", true) || !in_range("max_client_version", false) {
            return;
        }
        let res = fetch_json(&format!("{base}/v1/assets/probe-pack"), &[("Authorization", auth)], 15).and_then(|pack| {
            crate::asset_pack::install(&pack, VERSION, &self.public_key_b64, &crate::asset_pack::state_dir())
        });
        match res {
            Ok(outcome) => crate::diag::append_log(&format!("[probe pack] {outcome:?}")),
            Err(e) => crate::diag::append_log(&format!("[probe pack] not applied: {e}")),
        }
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
                    self.sync_probe_pack(&base, &cfg, &auth);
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

    pub fn poll_game_once(&self, force_probe: bool) -> Result<Value, String> {
        let _probe = self.probe_lock.lock().unwrap();
        let launched_at = {
            let g = self.inner.lock().unwrap();
            if !force_probe && (g.starting || g.session_active.load(Ordering::SeqCst)) {
                return Ok(self.spectator.field("game"));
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
                g.last_difficulty = None;
                g.last_origin_human_id = None;
                g.last_context_game_id = None;
            }
            let info = json!({"status": "not_running", "turn": null, "game_id": null, "players": []});
            self.spectator.update_control(json!({"game": info, "match_prefs": Value::Null}));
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
                    {
                        let mut g = self.inner.lock().unwrap();
                        g.last_difficulty = None;
                        g.last_origin_human_id = None;
                        g.last_context_game_id = None;
                    }
                    let info = json!({"status": "menu", "turn": null, "game_id": null, "players": []});
                    self.spectator.update_control(json!({"game": info, "match_prefs": Value::Null}));
                    return Ok(info);
                }
                if let Some(detail) = runtime_err {
                    let info = json!({"status": "menu", "turn": null, "game_id": null, "players": [], "detail": detail});
                    self.spectator.update_control(json!({"game": info, "match_prefs": Value::Null}));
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
                    self.spectator.update_control(json!({"game": info, "match_prefs": Value::Null}));
                    return Ok(info);
                }
                let ruleset = ctx
                    .get("ruleset")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                if let Some(rs) = ruleset {
                    if rs != "RULESET_EXPANSION_2" {
                        let info = json!({
                            "status": "ruleset_unsupported",
                            "ruleset": rs,
                            "turn": ctx.get("turn").cloned().unwrap_or(Value::Null),
                            "game_id": ctx.get("game_id").cloned().unwrap_or(Value::Null),
                            "players": [],
                        });
                        self.spectator.update_control(json!({"game": info, "match_prefs": Value::Null}));
                        return Ok(info);
                    }
                }
                let mut players_val = ctx.get("players").cloned().unwrap_or_else(|| json!([]));
                let gid_opt = ctx
                    .get("game_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let autoplay_active = ctx
                    .get("autoplay_active")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let local_human = ctx
                    .get("human")
                    .and_then(|v| v.as_i64())
                    .filter(|&id| (0..62).contains(&id));
                let ctx_diff = ctx
                    .get("difficulty")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let ctx_origin_human = ctx
                    .get("origin_human_id")
                    .and_then(|v| v.as_i64())
                    .filter(|&id| (0..62).contains(&id))
                    .or_else(|| (!autoplay_active).then_some(local_human).flatten())
                    .or_else(|| {
                        players_val
                            .as_array()
                            .and_then(|arr| {
                                arr.iter().find_map(|p| {
                                    (p.get("human").and_then(|v| v.as_bool()) == Some(true))
                                        .then(|| p.get("id").and_then(|v| v.as_i64()))
                                        .flatten()
                                        .filter(|&id| (0..62).contains(&id))
                                })
                            })
                    });
                let (difficulty, origin_human_id) = {
                    let mut g = self.inner.lock().unwrap();
                    let same_match = match (gid_opt, g.last_context_game_id.as_deref()) {
                        (Some(cur), Some(prev)) => cur == prev,
                        _ => true,
                    };
                    if !same_match {
                        g.last_difficulty = None;
                        g.last_origin_human_id = None;
                    }
                    if let Some(gid) = gid_opt {
                        g.last_context_game_id = Some(gid.to_string());
                    }
                    if let Some(ref d) = ctx_diff {
                        g.last_difficulty = Some(d.clone());
                    }
                    if let Some(oh) = ctx_origin_human {
                        g.last_origin_human_id = Some(oh);
                    } else if g.last_origin_human_id.is_none()
                        && autoplay_active
                        && players_val.as_array().is_some_and(|arr| {
                            arr.iter().any(|p| p.get("id").and_then(|v| v.as_i64()) == Some(0))
                        })
                    {
                        g.last_origin_human_id = Some(0);
                    }
                    (g.last_difficulty.clone(), g.last_origin_human_id)
                };
                if let Some(arr) = players_val.as_array_mut() {
                    for p in arr.iter_mut() {
                        if let Some(obj) = p.as_object_mut() {
                            let pid = obj.get("id").and_then(|v| v.as_i64());
                            let no_ai_bonus = crate::local_spectator::seat_has_no_ai_bonus(
                                pid,
                                origin_human_id,
                                difficulty.as_deref(),
                            );
                            obj.insert("no_ai_bonus".into(), json!(no_ai_bonus));
                        }
                    }
                }
                let match_prefs = self.resolve_match_prefs(
                    gid_opt,
                    players_val.as_array().map(Vec::as_slice).unwrap_or(&[]),
                );
                let diff_val = difficulty.as_deref().map(|s| json!(s)).unwrap_or(Value::Null);
                let ohid_val = origin_human_id.map(|id| json!(id)).unwrap_or(Value::Null);
                let info = json!({
                    "status": "ingame_ready",
                    "ruleset": ruleset.map(|s| Value::String(s.to_string())).unwrap_or(Value::Null),
                    "turn": ctx.get("turn").cloned().unwrap_or(Value::Null),
                    "game_id": ctx.get("game_id").cloned().unwrap_or(Value::Null),
                    "human": ctx.get("human").cloned().unwrap_or(Value::Null),
                    "autoplay_active": autoplay_active,
                    "difficulty": diff_val.clone(),
                    "origin_human_id": ohid_val.clone(),
                    "players": players_val,
                });
                self.spectator.update_control(json!({
                    "game": info,
                    "match_prefs": match_prefs,
                    "difficulty": diff_val,
                    "origin_human_id": ohid_val,
                }));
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

    pub fn apply_update_now(&self, payload: &Value, is_auto: bool) -> Result<Value, String> {
        {
            let mut g = self.inner.lock().unwrap();
            if g.auto_update_in_progress {
                return Err("正在为您下载最新版本，请稍候片刻...".to_string());
            }
            g.auto_update_in_progress = true;
        }
        struct ResetUpdating<'a>(&'a DesktopController);
        impl Drop for ResetUpdating<'_> {
            fn drop(&mut self) {
                self.0.inner.lock().unwrap().auto_update_in_progress = false;
            }
        }
        let _reset = ResetUpdating(self);

        let mut mf = self.inner.lock().unwrap().latest_manifest.clone();
        if mf.is_none() {
            if let Err(e) = self.sync_bootstrap_and_update() {
                self.set_update_auto_state("failed", Some(&crate::diag::friendly_error(&e)));
                return Err(e);
            }
            mf = self.inner.lock().unwrap().latest_manifest.clone();
        }
        let Some(manifest) = mf else {
            self.set_update_auto_state("idle", None);
            return Err("当前已是最新版本，无可用更新包。".to_string());
        };
        let new_ver = manifest
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !version_lt(VERSION, new_ver) {
            self.set_update_auto_state("idle", None);
            return Err(format!(
                "拒绝降级或重复覆盖：目标版本 {new_ver} 不高于当前版本 {VERSION}"
            ));
        }

        self.set_update_auto_state("downloading", None);
        crate::diag::append_log(&format!(
            "[updater] starting {} update v{VERSION} -> v{new_ver}",
            if is_auto { "auto" } else { "manual" }
        ));

        let current_exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("Cannot resolve current exe: {e}");
                self.set_update_auto_state("failed", Some(&crate::diag::friendly_error(&msg)));
                return Err(msg);
            }
        };
        let server_url = self.current_settings().server_url;
        let base = if server_url.trim().is_empty() {
            crate::DEFAULT_SERVER_URL.to_string()
        } else {
            server_url
        };
        let mirror_base = self.inner.lock().unwrap().mirror_http_base.clone();

        // Download & verify first so a failed download never interrupts an active match.
        let staged = match download_verified_update_with_progress(
            &manifest,
            &current_exe,
            &base,
            mirror_base.as_deref(),
            &self.public_key_b64,
            Some(&|p| self.set_update_download_progress(p)),
        ) {
            Ok(p) => p,
            Err(e) => {
                crate::diag::append_log(&format!("[updater] download/verify failed: {e}"));
                self.set_update_auto_state("failed", Some(&crate::diag::friendly_error(&e)));
                return Err(e);
            }
        };

        self.save_pre_update_state(payload);
        self.set_update_auto_state("restarting", None);
        self.stop_session();
        if let Err(e) = spawn_swap_helper(&current_exe, &staged) {
            crate::diag::append_log(&format!("[updater] spawn_swap_helper failed: {e}"));
            self.set_update_auto_state("failed", Some(&crate::diag::friendly_error(&e)));
            return Err(e);
        }
        if is_auto {
            // Let the UI render the gentle "restarting" notice before tearing down.
            thread::sleep(Duration::from_millis(450));
        }
        self.trigger_shutdown();
        Ok(json!({"ok": true}))
    }

    /// Automatically downloads, verifies, swaps, and restarts when a newer release is published
    /// and no active takeover session is running. Never loops on failure (falls back to a polite
    /// highlighted button for manual one-click retry).
    pub fn maybe_trigger_auto_update(self: &Arc<Self>) -> bool {
        if self.stop_event.load(Ordering::Relaxed) || self.is_session_active() {
            return false;
        }
        let target_ver = {
            let mut g = self.inner.lock().unwrap();
            if !g.auto_update_enabled || g.auto_update_in_progress {
                return false;
            }
            let Some(ver) = g
                .latest_manifest
                .as_ref()
                .and_then(|m| m.get("version"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
            else {
                return false;
            };
            if !version_lt(VERSION, &ver) {
                return false;
            }
            if g.auto_update_attempted_version.as_deref() == Some(ver.as_str()) {
                return false;
            }
            g.auto_update_attempted_version = Some(ver.clone());
            ver
        };

        let this = Arc::clone(self);
        crate::diag::append_log(&format!(
            "[auto-update] detected newer v{target_ver}; starting seamless upgrade"
        ));
        thread::Builder::new()
            .name("civ6-auto-update".into())
            .spawn(move || {
                if let Err(e) = this.apply_update_now(&json!({}), true) {
                    crate::diag::append_log(&format!(
                        "[auto-update] fallback to manual prompt for v{target_ver}: {e}"
                    ));
                }
            })
            .is_ok()
    }

    /// Periodically checks for newly published releases (every 3 minutes) while the client stays
    /// open; silently upgrades when idle, or surfaces a polite banner if a match is in progress.
    pub fn start_update_watcher(self: &Arc<Self>) {
        let this = Arc::clone(self);
        thread::Builder::new()
            .name("civ6-update-watch".into())
            .spawn(move || {
                while !this.stop_event.load(Ordering::Relaxed) {
                    for _ in 0..180 {
                        if this.stop_event.load(Ordering::Relaxed) {
                            return;
                        }
                        thread::sleep(Duration::from_secs(1));
                    }
                    if this.stop_event.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Ok((_, _, upd_val)) = this.sync_bootstrap_and_update() {
                        if upd_val.get("available").and_then(|v| v.as_bool()) == Some(true) {
                            this.maybe_trigger_auto_update();
                        }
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
                    saved_matches: old.saved_matches.clone(),
                    pending_resume: old.pending_resume.clone(),
                    pending_lobby: old.pending_lobby.clone(),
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

            "/api/update/apply" => self.apply_update_now(&payload, false),

            "/api/portal/open" => self.open_portal(),

            "/api/session/start" => self.start_session(&payload),

            "/api/session/retry" => self.retry_session_now(),

            "/api/session/stop" => {
                self.stop_session();
                Ok(json!({"ok": true}))
            }

            "/api/app/shutdown" => {
                self.trigger_shutdown();
                Ok(json!({"ok": true}))
            }

            "/api/app/diagnostics" => Ok(json!({"ok": true, "report": self.diagnostics_report()})),

            "/api/app/upload-crash" => self.upload_crash_report(),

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

    /// One-click package & upload crash logs (client diagnostics + latest Civ 6 dump header.json + Lua/Renderer logs) to h2o.
    pub fn upload_crash_report(&self) -> Result<Value, String> {
        let cfg = self.current_settings();
        let base = normalize_http_base(&cfg.server_url)?;
        let snap = self.spectator.snapshot();
        let fatal = snap
            .get("fatal_error")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let diag_text = self.diagnostics_report();
        let bundle = crate::diag::collect_crash_bundle(&diag_text, &fatal);
        let auth_val = format!("Bearer {}", cfg.token.trim());
        let mut hdrs: Vec<(&str, &str)> = Vec::new();
        if !cfg.token.trim().is_empty() {
            hdrs.push(("Authorization", auth_val.as_str()));
        }
        let url = format!("{base}/v1/crash-report");
        let resp = post_json(&url, &hdrs, &bundle, 25)?;
        let code = resp
            .get("report_code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let has_hdr = resp
            .get("has_header_json")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        crate::diag::append_log(&format!("[crash-upload] ok code={code} has_header={has_hdr}"));
        Ok(json!({
            "ok": true,
            "report_code": code,
            "has_header_json": has_hdr,
        }))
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
        if synced["update"]["required"].as_bool() == Some(true)
            || synced["update"]["available"].as_bool() == Some(true)
        {
            let latest_v = synced["update"]["latest_version"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| synced["bootstrap"]["min_client_version"].as_str())
                .unwrap_or("");
            return Err(format!(
                "内测阶段需升级至最新版 v{latest_v} 后才能继续托管，麻烦先轻点页面上的「立即自动更新」，几秒即可完成并自动重启，感谢配合！"
            ));
        }

        let (players_spec, selected_val, numeric_players) = match payload.get("players") {
            Some(Value::Array(arr)) => {
                if arr.is_empty() {
                    return Err("请至少勾选 1 个要托管的电脑文明".to_string());
                }
                let mut parts = Vec::with_capacity(arr.len());
                let mut nums = Vec::with_capacity(arr.len());
                for x in arr {
                    let n = x
                        .as_i64()
                        .ok_or_else(|| "无效的文明编号".to_string())?;
                    parts.push(n.to_string());
                    nums.push(n);
                }
                (parts.join(","), Value::Array(arr.clone()), sanitize_player_ids(&nums))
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
                (s.clone(), json!([s]), Vec::new())
            }
        };

        let was_ready = self.spectator.field("game")["status"] == "ingame_ready";
        let mut game = self.poll_game_once(true)?;
        // A freshly closed probe may still own the only socket. Retry only
        // the read, never a start request, and require a fresh ready result.
        if was_ready && game["status"] == "loading" {
            thread::sleep(Duration::from_millis(150));
            game = self.poll_game_once(true)?;
        }
        if game.get("status").and_then(|v| v.as_str()) == Some("ruleset_unsupported") {
            return Err("当前存档不是「风云变幻」规则集，请开启全官方 DLC 的风云变幻单人存档后再开始托管".to_string());
        }
        if game.get("status").and_then(|v| v.as_str()) != Some("ingame_ready") {
            return Err("请先进入单人游戏局内地图，再开始托管".to_string());
        }
        let initial_gid = game
            .get("game_id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let scenario_norm = normalize_scenario(
            payload.get("scenario").and_then(|v| v.as_str()).unwrap_or("standard"),
        );
        let is_observer = scenario_norm == "observer";
        let return_human = game
            .get("origin_human_id")
            .and_then(|v| v.as_i64())
            .or_else(|| game.get("human").and_then(|v| v.as_i64()))
            .filter(|&h| (0..62).contains(&h))
            .unwrap_or(0) as i32;
        let session_difficulty = game.get("difficulty").cloned().unwrap_or(Value::Null);
        let route_norm = extract_route_from_payload(payload, &scenario_norm);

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
        let default_ws = format!(
            "{ws_scheme}://{}{}/v1/session",
            parsed.host_str().unwrap_or("127.0.0.1"),
            parsed.port().map(|p| format!(":{p}")).unwrap_or_default()
        );
        let override_ws = synced["bootstrap"]["session_ws_url"]
            .as_str()
            .map(|s| s.trim())
            .filter(|s| {
                s.starts_with("wss://")
                    || s.starts_with("ws://127.0.0.1")
                    || s.starts_with("ws://localhost")
            });
        let mut ws_url = Url::parse(override_ws.unwrap_or(&default_ws))
            .map_err(|e| format!("Build ws URL failed: {e}"))?;
        {
            let mut qp = ws_url.query_pairs_mut();
            qp.append_pair("players", &players_spec)
                .append_pair("map_mode", &map_mode)
                .append_pair("client_version", VERSION)
                .append_pair("probe_pack", &crate::asset_pack::active_version().to_string());
            if let Some(sc_raw) = payload
                .get("scenario")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && *s != "standard")
            {
                if !matches!(sc_raw, "tower_defense_t25" | "tower_defense_now" | "tower_defense" | "observer") {
                    return Err(format!("Invalid scenario: {sc_raw:?}"));
                }
                qp.append_pair("scenario", sc_raw);
            }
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
        let mut ws_url_str = ws_url.to_string();
        let mut fallback_ws_url: Option<String> = override_ws
            .filter(|&ov| ov != default_ws)
            .and_then(|_| Url::parse(&default_ws).ok())
            .map(|mut fb| {
                fb.set_query(ws_url.query());
                fb.to_string()
            });
        let orig_players_spec = players_spec.clone();

        if is_observer {
            self.env.set_observer_mode(true, return_human).map_err(|e| {
                format!("开启看海观战模式失败（AutoplayManager）：{e}")
            })?;
            {
                let mut g = self.inner.lock().unwrap();
                g.last_origin_human_id = Some(return_human as i64);
            }
            crate::diag::append_log(&format!(
                "[observer] AutoplayManager activated (return_player={return_human}, players={players_spec})"
            ));
            // Wait for Civ 6 to actually transition the former human seat out of human control
            // (especially after loading a late-game save, which can take >350ms before Autoplay flips human=-1).
            let obs_deadline = Instant::now() + Duration::from_millis(2500);
            thread::sleep(Duration::from_millis(350));
            while Instant::now() < obs_deadline {
                if let Ok(polled) = self.poll_game_once(true) {
                    let cur_human = polled.get("human").and_then(|v| v.as_i64());
                    let human_cleared_targets = cur_human.map(|h| !numeric_players.contains(&h)).unwrap_or(true);
                    let flipped = matches!(cur_human, Some(h) if !(0..62).contains(&h))
                        || (human_cleared_targets
                            && (cur_human.is_some()
                                || polled.get("autoplay_active").and_then(|v| v.as_bool()) == Some(true)));
                    if flipped {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(150));
            }
        }

        self.spectator.reset_session_view(if is_observer {
            "正在开启看海模式并连接云端大脑..."
        } else {
            "正在连接云端大脑..."
        });
        self.spectator.update_control(json!({
            "running": true,
            "selected_players": selected_val,
            "difficulty": session_difficulty,
            "origin_human_id": return_human,
        }));

        let active_prefs = ActiveSessionPrefs {
            game_id: initial_gid.clone(),
            players: numeric_players.clone(),
            scenario: scenario_norm.clone(),
            route: route_norm.clone(),
            map_mode: map_mode.clone(),
        };
        if let Some(ref gid) = initial_gid {
            if !numeric_players.is_empty() {
                self.persist_match_prefs(gid, &numeric_players, &scenario_norm, &route_norm);
            }
        }

        let guard = Arc::new(ClientRPCHandler::new(
            Some(self.spectator.clone()),
            Some(current_steam_build()),
            self.allow_test_human,
        ));
        let session_active = Arc::new(AtomicBool::new(true));
        let retry_now_bg = {
            let g = self.inner.lock().unwrap();
            g.retry_now_flag.store(false, Ordering::SeqCst);
            Arc::clone(&g.retry_now_flag)
        };
        let this = Arc::clone(self);
        let guard_bg = Arc::clone(&guard);
        let active_bg = Arc::clone(&session_active);
        let auth_hdr = format!("Bearer {tok}");

        let th = thread::Builder::new()
            .name("civ6-ws-session".into())
            .spawn(move || {
                let headers = vec![("Authorization".to_string(), auth_hdr)];
                let backoff_secs: [u64; 8] = [2, 3, 5, 8, 12, 15, 20, 25];
                let balance_backoff_secs: [u64; 6] = [15, 20, 30, 30, 45, 60];
                const MAX_BALANCE_RETRIES: usize = 120;
                let mut ever_connected = false;
                let mut retry_idx: usize = 0;
                let mut balance_retry_idx: usize = 0;
                let mut using_fallback_ws = false;
                let mut primary_connect_fails: usize = 0;

                let is_non_retryable_http = |msg: &str| {
                    let low = msg.to_ascii_lowercase();
                    low.contains("401")
                        || low.contains("403")
                        || low.contains("400")
                        || low.contains("404")
                        || low.contains("426")
                };
                let is_balance_retryable = |msg: &str| {
                    let low = msg.to_ascii_lowercase();
                    low.contains("402")
                        || low.contains("4013")
                        || low.contains("upstreambalanceerror")
                        || low.contains("insufficient balance")
                        || low.contains("insufficient_balance")
                        || low.contains("insufficient credits")
                        || low.contains("insufficient_credits")
                        || low.contains("credit_balance_exhausted")
                        || low.contains("billing_hard_limit_reached")
                        || low.contains("insufficient_quota")
                        || low.contains("out of credits")
                        || low.contains("credit balance is too low")
                        || low.contains("exceeded your current quota")
                        || low.contains("余额不足")
                };
                let is_fast_server_reload = |msg: &str| {
                    let low = msg.to_ascii_lowercase();
                    low.contains("503")
                        || low.contains("1001")
                        || low.contains("1012")
                        || low.contains("1013")
                        || low.contains("4012")
                        || low.contains("draining")
                };
                let sleep_interruptible = |wait_s: u64, this_ref: &DesktopController, retry_flag: &AtomicBool| {
                    let mut elapsed_ms = 0u64;
                    let total_ms = wait_s.saturating_mul(1000);
                    while elapsed_ms < total_ms {
                        if this_ref.inner.lock().unwrap().stop_requested {
                            break;
                        }
                        if retry_flag.swap(false, Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(200));
                        elapsed_ms += 200;
                    }
                };
                let push_client_balance_wait = |this_ref: &DesktopController, attempt: usize, wait_s: u64, retrying_now: bool, first_popup: bool| {
                    let status_zh = if retrying_now {
                        format!("余额不足（群主处理中），正在第 {attempt} 次重试...")
                    } else {
                        format!("余额不足（群主处理中），{wait_s} 秒后自动重试（第 {attempt} 次）...")
                    };
                    this_ref.spectator.push(&json!({
                        "kind": "upstream_balance",
                        "paused": true,
                        "recovered": false,
                        "popup": first_popup,
                        "retrying": retrying_now,
                        "attempt": attempt,
                        "retry_in_sec": if retrying_now { 0 } else { wait_s },
                        "mode": "managed",
                        "title_zh": "云端 AI 余额暂时不足",
                        "message_zh": "云端 AI 服务账户余额暂时不足，群主处理中，会尽快处理。当前托管已暂停并会自动重试，充值恢复后将自动继续，无需关闭游戏。",
                        "status_zh": status_zh,
                    }));
                };

                let run_res: Result<(), crate::ws_transport::WsError> = loop {
                    if this.inner.lock().unwrap().stop_requested {
                        break Ok(());
                    }
                    let conn_res = WebSocketClient::connect(&ws_url_str, &headers, Duration::from_secs(20));
                    let mut ws = match conn_res {
                        Ok(ws) => {
                            primary_connect_fails = 0;
                            ws
                        }
                        Err(err) => {
                            let user_stopped = this.inner.lock().unwrap().stop_requested;
                            let err_str = err.to_string();
                            let already_balance_paused = this
                                .spectator
                                .field("upstream_balance")
                                .get("paused")
                                .and_then(|v| v.as_bool())
                                == Some(true);
                            let is_balance_err = is_balance_retryable(&err_str);
                            if !user_stopped
                                && (is_balance_err || already_balance_paused)
                                && balance_retry_idx < MAX_BALANCE_RETRIES
                            {
                                let wait_s = balance_backoff_secs
                                    [balance_retry_idx.min(balance_backoff_secs.len() - 1)];
                                balance_retry_idx += 1;
                                let first_popup = balance_retry_idx == 1 && !already_balance_paused;
                                crate::diag::append_log(&format!(
                                    "[balance retry] connect failed ({err_str}); attempt={balance_retry_idx}/{MAX_BALANCE_RETRIES} wait={wait_s}s"
                                ));
                                push_client_balance_wait(&this, balance_retry_idx, wait_s, false, first_popup);
                                sleep_interruptible(wait_s, &this, &retry_now_bg);
                                if !this.inner.lock().unwrap().stop_requested {
                                    push_client_balance_wait(&this, balance_retry_idx, 0, true, false);
                                }
                                continue;
                            }
                            let is_retryable_transport = matches!(
                                &err,
                                crate::ws_transport::WsError::Transport(m) if !is_non_retryable_http(m)
                            );
                            if !user_stopped && is_retryable_transport && !using_fallback_ws {
                                primary_connect_fails += 1;
                                if primary_connect_fails >= 2 {
                                    if let Some(ref fb_url) = fallback_ws_url {
                                        crate::diag::append_log(&format!(
                                            "[ws failover] primary endpoint unreachable ({err}); switching to fallback"
                                        ));
                                        ws_url_str = fb_url.clone();
                                        using_fallback_ws = true;
                                        retry_idx = 0;
                                        primary_connect_fails = 0;
                                        this.spectator.push(&json!({
                                            "kind": "status",
                                            "status_zh": "加速节点暂不可用，已自动切换备用线路...",
                                        }));
                                        continue;
                                    }
                                }
                            }
                            let max_tries = if ever_connected { backoff_secs.len() } else { 2 };
                            let can_retry = !user_stopped
                                && retry_idx < max_tries
                                && is_retryable_transport;
                            if can_retry {
                                let fast = matches!(&err, crate::ws_transport::WsError::Transport(m) if is_fast_server_reload(m));
                                let wait_s = if fast && retry_idx == 0 { 1 } else { backoff_secs[retry_idx] };
                                retry_idx += 1;
                                crate::diag::append_log(&format!(
                                    "[reconnect] {} attempt={}/{} wait={}s ({})",
                                    if fast { "hot_handoff" } else { "connect_retry" },
                                    retry_idx,
                                    max_tries,
                                    wait_s,
                                    err
                                ));
                                this.spectator.push(&json!({
                                    "kind": "status",
                                    "status_zh": if ever_connected {
                                        format!("网络波动，正在自动重连 ({retry_idx}/{max_tries})...")
                                    } else {
                                        format!("云端繁忙，正在重试连接 ({retry_idx}/{max_tries})...")
                                    },
                                }));
                                sleep_interruptible(wait_s, &this, &retry_now_bg);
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
                        let ch_cb = Arc::clone(&ch);
                        crate::native_hooks::set_human_turn_end_callback(Some(Arc::new(move || {
                            ch_cb.notify_human_turn_ended();
                        })));
                        g.ws_close = Some(ch);
                    }
                    let was_balance_paused = this
                        .spectator
                        .field("upstream_balance")
                        .get("paused")
                        .and_then(|v| v.as_bool())
                        == Some(true);
                    if !was_balance_paused {
                        this.spectator.push(&json!({
                            "kind": "status",
                            "status_zh": if was_reconnect { "已自动重连云端大脑" } else { "已连云端大脑" }
                        }));
                    }

                    match ws.run_rpc_loop(
                        |method, params| {
                            let res = guard_bg.handle(method, params);
                            if method == "game.mark_session" {
                                if let Ok(ref val) = res {
                                    if let Some(gid) = val
                                        .get("game_id")
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        let to_persist = {
                                            let mut g = this.inner.lock().unwrap();
                                            if let Some(ref mut act) = g.active_session {
                                                act.game_id = Some(gid.to_string());
                                                Some((
                                                    act.players.clone(),
                                                    act.scenario.clone(),
                                                    act.route.clone(),
                                                ))
                                            } else {
                                                None
                                            }
                                        };
                                        if let Some((pl, sc, rt)) = to_persist {
                                            this.persist_match_prefs(gid, &pl, &sc, &rt);
                                        }
                                    }
                                }
                            }
                            res
                        },
                        |ev| {
                            let kind = ev.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                            if kind == "fatal_error" {
                                let et = ev.get("error_type").and_then(|v| v.as_str()).unwrap_or("");
                                let em = ev.get("message").and_then(|v| v.as_str()).unwrap_or("");
                                let combined = format!("{et}: {em}");
                                if is_game_context_reset(&combined) || is_balance_retryable(&combined) {
                                    return;
                                }
                            }
                            if kind == "decision_event"
                                || (kind == "upstream_balance"
                                    && ev.get("paused").and_then(|v| v.as_bool()) == Some(false))
                            {
                                balance_retry_idx = 0;
                            }
                            this.spectator.push(ev);
                        },
                    ) {
                        Ok(()) => {
                            crate::native_hooks::set_human_turn_end_callback(None);
                            break Ok(());
                        }
                        Err(err) => {
                            crate::native_hooks::set_human_turn_end_callback(None);
                            {
                                let mut g = this.inner.lock().unwrap();
                                g.ws_close = None;
                            }
                            let user_stopped = this.inner.lock().unwrap().stop_requested;
                            let err_str = err.to_string();
                            if !user_stopped && is_game_context_reset(&err_str) {
                                // Cleanly detach Frida & close FireTuner immediately so Civ 6 can
                                // rebuild the restarted map unhindered, then auto-reattach once ready.
                                let old_gid = {
                                    let g = this.inner.lock().unwrap();
                                    g.active_session
                                        .as_ref()
                                        .and_then(|a| a.game_id.clone())
                                        .or_else(|| {
                                            this.spectator
                                                .snapshot()
                                                .get("game_id")
                                                .and_then(|v| v.as_str())
                                                .map(|s| s.trim().to_string())
                                                .filter(|s| !s.is_empty())
                                        })
                                };
                                guard_bg.close();
                                crate::diag::append_log(&format!(
                                    "[game restart] world teardown detected ({err}); waiting for new match..."
                                ));
                                this.spectator.push(&json!({
                                    "kind": "status",
                                    "status_zh": "检测到游戏重新开始或读档，正在等待新局加载完成...",
                                }));
                                match wait_for_restarted_game(
                                    &this,
                                    &orig_players_spec,
                                    &mut ws_url_str,
                                    old_gid.as_deref(),
                                ) {
                                    RestartWaitOutcome::Ready(new_selected) => {
                                        if is_observer {
                                            if let Err(oe) = this.env.set_observer_mode(true, return_human) {
                                                crate::diag::append_log(&format!("[observer] re-enable after restart failed: {oe}"));
                                            } else {
                                                thread::sleep(Duration::from_millis(350));
                                            }
                                        }
                                        if let (Some(ref mut fb_s), Ok(cur_u)) = (&mut fallback_ws_url, Url::parse(&ws_url_str)) {
                                            if let Ok(mut fb_u) = Url::parse(fb_s) {
                                                fb_u.set_query(cur_u.query());
                                                *fb_s = fb_u.to_string();
                                            }
                                        }
                                        this.spectator.reset_session_view("新局已加载完成，正在自动重新接管...");
                                        {
                                            let mut g = this.inner.lock().unwrap();
                                            if let Some(ref mut act) = g.active_session {
                                                act.game_id = None;
                                                if let Some(arr) = new_selected.as_array() {
                                                    let nums: Vec<i64> =
                                                        arr.iter().filter_map(|v| v.as_i64()).collect();
                                                    let clean = sanitize_player_ids(&nums);
                                                    if !clean.is_empty() {
                                                        act.players = clean;
                                                    }
                                                }
                                            }
                                        }
                                        this.spectator.update_control(json!({
                                            "running": true,
                                            "selected_players": new_selected,
                                        }));
                                        retry_idx = 0;
                                        ever_connected = true;
                                        continue;
                                    }
                                    RestartWaitOutcome::Stopped(status_msg) => {
                                        if let Some(msg) = status_msg {
                                            this.spectator.push(&json!({
                                                "kind": "status",
                                                "status_zh": msg,
                                            }));
                                        }
                                        break Ok(());
                                    }
                                    RestartWaitOutcome::Fatal(msg) => {
                                        break Err(crate::ws_transport::WsError::Fatal(msg));
                                    }
                                }
                            }
                            let already_balance_paused = this
                                .spectator
                                .field("upstream_balance")
                                .get("paused")
                                .and_then(|v| v.as_bool())
                                == Some(true);
                            let is_balance_err = is_balance_retryable(&err_str);
                            if !user_stopped
                                && (is_balance_err || already_balance_paused)
                                && balance_retry_idx < MAX_BALANCE_RETRIES
                            {
                                let wait_s = balance_backoff_secs
                                    [balance_retry_idx.min(balance_backoff_secs.len() - 1)];
                                balance_retry_idx += 1;
                                let first_popup = balance_retry_idx == 1 && !already_balance_paused;
                                crate::diag::append_log(&format!(
                                    "[balance retry] session loop interrupted ({err_str}); attempt={balance_retry_idx}/{MAX_BALANCE_RETRIES} wait={wait_s}s"
                                ));
                                push_client_balance_wait(&this, balance_retry_idx, wait_s, false, first_popup);
                                sleep_interruptible(wait_s, &this, &retry_now_bg);
                                if !this.inner.lock().unwrap().stop_requested {
                                    push_client_balance_wait(&this, balance_retry_idx, 0, true, false);
                                }
                                continue;
                            }
                            let can_retry = !user_stopped
                                && retry_idx < backoff_secs.len()
                                && matches!(&err, crate::ws_transport::WsError::Transport(m) if !is_non_retryable_http(m));
                            if can_retry {
                                let fast = matches!(&err, crate::ws_transport::WsError::Transport(m) if is_fast_server_reload(m));
                                let wait_s = if fast && retry_idx == 0 { 1 } else { backoff_secs[retry_idx] };
                                retry_idx += 1;
                                crate::diag::append_log(&format!(
                                    "[reconnect] {} attempt={}/{} wait={}s ({})",
                                    if fast { "hot_handoff" } else { "transport" },
                                    retry_idx,
                                    backoff_secs.len(),
                                    wait_s,
                                    err
                                ));
                                this.spectator.push(&json!({
                                    "kind": "status",
                                    "status_zh": if fast {
                                        format!("云端平滑切换中，正在无感重连 ({retry_idx}/{})...", backoff_secs.len())
                                    } else {
                                        format!("网络波动，正在自动重连 ({retry_idx}/{})...", backoff_secs.len())
                                    },
                                }));
                                sleep_interruptible(wait_s, &this, &retry_now_bg);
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
                if is_observer {
                    let _ = this.env.set_observer_mode(false, return_human);
                    crate::diag::append_log(&format!(
                        "[observer] AutoplayManager deactivated; restored seat {return_human}"
                    ));
                }
                active_bg.store(false, Ordering::SeqCst);
                {
                    let mut g = this.inner.lock().unwrap();
                    g.ws_close = None;
                    g.guard = None;
                    g.active_session = None;
                }
                this.spectator.update_control(json!({"running": false}));
                let _ = this.sync_server_state();
                this.maybe_trigger_auto_update();
            })
            .map_err(|e| format!("Failed spawning session thread: {e}"))?;

        {
            let mut g = self.inner.lock().unwrap();
            g.stop_requested = false;
            g.guard = Some(guard);
            g.session_active = session_active;
            g.active_session = Some(active_prefs);
            g.session_thread = Some(th);
        }
        Ok(json!({"ok": true}))
    }

    pub fn is_session_active(&self) -> bool {
        let g = self.inner.lock().unwrap();
        g.starting || g.session_active.load(Ordering::SeqCst)
    }

    pub fn retry_session_now(&self) -> Result<Value, String> {
        let (ws_close, active) = {
            let g = self.inner.lock().unwrap();
            let is_active = g.session_active.load(Ordering::SeqCst) || g.ws_close.is_some();
            if is_active {
                g.retry_now_flag.store(true, Ordering::SeqCst);
            }
            (g.ws_close.clone(), is_active)
        };
        if !active {
            return Err("当前没有正在进行的托管会话".to_string());
        }
        if let Some(ch) = ws_close {
            ch.request_retry_now();
        }
        let cur_bal = self.spectator.field("upstream_balance");
        if cur_bal.get("paused").and_then(|v| v.as_bool()) == Some(true) {
            let attempt = cur_bal.get("attempt").and_then(|v| v.as_u64()).unwrap_or(1);
            let mode = cur_bal.get("mode").and_then(|v| v.as_str()).unwrap_or("managed");
            let title_zh = cur_bal.get("title_zh").and_then(|v| v.as_str()).unwrap_or("");
            let message_zh = cur_bal.get("message_zh").and_then(|v| v.as_str()).unwrap_or("");
            self.spectator.push(&json!({
                "kind": "upstream_balance",
                "paused": true,
                "recovered": false,
                "popup": false,
                "retrying": true,
                "attempt": attempt,
                "retry_in_sec": 0,
                "mode": mode,
                "title_zh": title_zh,
                "message_zh": message_zh,
                "status_zh": format!("正在立即重试（第 {attempt} 次）..."),
            }));
        }
        Ok(json!({"ok": true}))
    }

    pub fn stop_session(&self) {
        let (ws_close, guard, th, was_active) = {
            let mut g = self.inner.lock().unwrap();
            g.stop_requested = true;
            g.retry_now_flag.store(false, Ordering::SeqCst);
            g.active_session = None;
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
                "upstream_balance": null,
                "status_zh": "已停止托管（已交回原版 AI）",
            }));
        }
    }
}

enum RestartWaitOutcome {
    Ready(Value),
    Stopped(Option<String>),
    Fatal(String),
}

pub fn lobby_fingerprint(players: &[Value]) -> String {
    let mut rows: Vec<(i64, String)> = players
        .iter()
        .filter(|p| {
            p.get("human").and_then(|v| v.as_bool()) == Some(false)
                && p.get("alive").and_then(|v| v.as_bool()).unwrap_or(true)
        })
        .filter_map(|p| {
            let id = p.get("id").and_then(|v| v.as_i64())?;
            if !(0..62).contains(&id) {
                return None;
            }
            let civ = p
                .get("civ")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            Some((id, civ))
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    rows.into_iter()
        .map(|(id, civ)| format!("{id}:{civ}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn extract_route_from_payload(payload: &Value, scenario: &str) -> String {
    if scenario != "standard" && scenario != "observer" {
        return "auto".to_string();
    }
    if let Some(rt) = payload
        .get("route")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return normalize_route(rt);
    }
    if let Some(vg) = payload.get("victory_goals") {
        if let Some(s) = vg.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let first = s
                .split(',')
                .next()
                .and_then(|pair| pair.split(':').nth(1))
                .unwrap_or("auto");
            return normalize_route(first);
        }
        if let Some(map) = vg.as_object() {
            if let Some(first) = map.values().find_map(|v| v.as_str()) {
                return normalize_route(first);
            }
        }
    }
    "free".to_string()
}

fn build_resume_start_payload(
    players: &[i64],
    map_mode: &str,
    scenario: &str,
    route: &str,
) -> Value {
    let scen = normalize_scenario(scenario);
    let rt = if scen != "standard" {
        "auto".to_string()
    } else {
        normalize_route(route)
    };
    let mut obj = serde_json::Map::new();
    obj.insert("players".into(), json!(players));
    obj.insert("map_mode".into(), json!(normalize_map_mode(map_mode)));
    obj.insert("route".into(), json!(rt));
    if scen != "standard" {
        obj.insert("scenario".into(), json!(scen));
    } else if rt != "free" {
        let mut vg = serde_json::Map::new();
        for &pid in players {
            vg.insert(pid.to_string(), json!(rt));
        }
        obj.insert("victory_goals".into(), Value::Object(vg));
    }
    Value::Object(obj)
}

fn is_game_context_reset(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("nativecontextchanged")
        || low.contains("world/cache teardown")
        || low.contains("game instance replaced")
        || low.contains("local human player changed")
        || low.contains("marked session only")
        || low.contains("invalid lua state")
        || low.contains("lua state 'ingame'")
        || low.contains("lua state 'gamecore_tuner'")
        || low.contains("missing lua state")
        || low.contains("firetuner connect")
        || low.contains("firetuner closed")
        || low.contains("firetuner socket")
        || low.contains("os error 10054")
        || low.contains("127.0.0.2:4318")
}

fn rebuild_ws_url_for_players(
    ws_url_str: &str,
    orig_players_spec: &str,
    game_players: &[Value],
) -> (String, Value) {
    let is_obs = Url::parse(ws_url_str)
        .ok()
        .map(|u| u.query_pairs().any(|(k, v)| k == "scenario" && v == "observer"))
        .unwrap_or(false);
    let ai_ids: Vec<i64> = game_players
        .iter()
        .filter(|p| {
            (is_obs || p.get("human").and_then(|v| v.as_bool()) == Some(false))
                && p.get("alive").and_then(|v| v.as_bool()).unwrap_or(true)
        })
        .filter_map(|p| p.get("id").and_then(|v| v.as_i64()))
        .collect();

    let orig_ids: Vec<i64> = orig_players_spec
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect();

    if orig_ids.is_empty() {
        return (ws_url_str.to_string(), json!([orig_players_spec]));
    }

    let kept: Vec<i64> = orig_ids
        .iter()
        .copied()
        .filter(|id| ai_ids.contains(id))
        .collect();
    let final_ids = if !kept.is_empty() { kept } else { ai_ids };
    if final_ids.is_empty() {
        return (ws_url_str.to_string(), json!(orig_ids));
    }

    let new_spec = final_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let new_selected = Value::Array(final_ids.iter().map(|&id| json!(id)).collect());

    if let Ok(mut parsed) = Url::parse(ws_url_str) {
        let preserved: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != "players")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            qp.append_pair("players", &new_spec);
            for (k, v) in preserved {
                qp.append_pair(&k, &v);
            }
        }
        return (parsed.to_string(), new_selected);
    }
    (ws_url_str.to_string(), new_selected)
}

fn sleep_until_stopped(ctrl: &DesktopController, total_ms: u64) -> bool {
    let mut elapsed = 0u64;
    while elapsed < total_ms {
        if ctrl.inner.lock().unwrap().stop_requested {
            return true;
        }
        let step = 200u64.min(total_ms - elapsed);
        thread::sleep(Duration::from_millis(step));
        elapsed += step;
    }
    ctrl.inner.lock().unwrap().stop_requested
}

fn wait_for_restarted_game(
    ctrl: &Arc<DesktopController>,
    orig_players_spec: &str,
    ws_url_str: &mut String,
    old_game_id: Option<&str>,
) -> RestartWaitOutcome {
    // Allow Civ 6 to complete old-world teardown before polling the new map.
    if sleep_until_stopped(ctrl, 2500) {
        return RestartWaitOutcome::Stopped(None);
    }

    let started = Instant::now();
    let deadline = started + Duration::from_secs(180);
    let old_gid_norm = old_game_id.map(str::trim).filter(|s| !s.is_empty());
    let mut saw_transition = false;
    let mut consecutive_ready: u8 = 0;

    while Instant::now() < deadline {
        if ctrl.inner.lock().unwrap().stop_requested {
            return RestartWaitOutcome::Stopped(None);
        }
        let Ok(game) = ctrl.poll_game_once(true) else {
            saw_transition = true;
            consecutive_ready = 0;
            if sleep_until_stopped(ctrl, 600) {
                return RestartWaitOutcome::Stopped(None);
            }
            continue;
        };
        let status = game.get("status").and_then(|v| v.as_str()).unwrap_or("");
        match status {
            "not_running" => {
                return RestartWaitOutcome::Stopped(Some("《文明 6》已关闭，托管已自动停止".to_string()));
            }
            "ruleset_unsupported" => {
                return RestartWaitOutcome::Fatal(
                    "新局不是「风云变幻」规则集，请开启全官方 DLC 的风云变幻单人存档后再开始托管".to_string(),
                );
            }
            "multiplayer_blocked" => {
                return RestartWaitOutcome::Fatal("检测到多人联机对局，托管已自动停止".to_string());
            }
            "ingame_ready" => {
                let cur_gid = game
                    .get("game_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if cur_gid != old_gid_norm {
                    saw_transition = true;
                }
                // Guard against stale old-world FireTuner responses during the first few seconds
                // before Civ 6 finishes tearing down the old map.
                if !saw_transition && old_gid_norm.is_some() && started.elapsed() < Duration::from_secs(15) {
                    consecutive_ready = 0;
                    if sleep_until_stopped(ctrl, 600) {
                        return RestartWaitOutcome::Stopped(None);
                    }
                    continue;
                }
                let turn = game.get("turn").and_then(|v| v.as_i64()).unwrap_or(0);
                let players = game
                    .get("players")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let has_human = players
                    .iter()
                    .any(|p| p.get("human").and_then(|v| v.as_bool()) == Some(true));
                let has_ai = players.iter().any(|p| {
                    p.get("human").and_then(|v| v.as_bool()) == Some(false)
                        && p.get("alive").and_then(|v| v.as_bool()).unwrap_or(true)
                });
                if turn >= 1 && has_human && has_ai {
                    consecutive_ready = consecutive_ready.saturating_add(1);
                    if consecutive_ready >= 2 {
                        let (new_url, new_selected) =
                            rebuild_ws_url_for_players(ws_url_str, orig_players_spec, &players);
                        *ws_url_str = new_url;
                        crate::diag::append_log(&format!(
                            "[game restart] new match ready (turn={turn}, gid={cur_gid:?}, saw_transition={saw_transition}, selected={new_selected}); auto-reconnecting"
                        ));
                        return RestartWaitOutcome::Ready(new_selected);
                    }
                    if sleep_until_stopped(ctrl, 1500) {
                        return RestartWaitOutcome::Stopped(None);
                    }
                    continue;
                }
                consecutive_ready = 0;
            }
            _ => {
                saw_transition = true;
                consecutive_ready = 0;
            }
        }
        if sleep_until_stopped(ctrl, 600) {
            return RestartWaitOutcome::Stopped(None);
        }
    }

    RestartWaitOutcome::Stopped(Some("等待新局超时（已返回主菜单），托管已自动停止".to_string()))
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
        custom_ctx: Mutex<Option<Value>>,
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
                custom_ctx: Mutex::new(None),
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
                    ctx: Some(
                        self.custom_ctx
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| {
                                json!({
                                    "is_multiplayer": false,
                                    "turn": 1,
                                    "game_id": "test-g1",
                                    "human": 0,
                                    "players": [
                                        {"id": 0, "human": true, "alive": true},
                                        {"id": 1, "human": false, "alive": true},
                                    ],
                                })
                            }),
                    ),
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
                ..ClientSettings::default()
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
                ..ClientSettings::default()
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
                ..ClientSettings::default()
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
                ..ClientSettings::default()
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

    #[test]
    fn game_restart_detection_and_player_url_rebuild() {
        assert!(is_game_context_reset(
            "RemoteRPCError: RuntimeError: NativeContextChanged: World/cache teardown at 63e160"
        ));
        assert!(is_game_context_reset("NativeContextChanged: Game instance replaced"));
        assert!(is_game_context_reset("RemoteRPCError: RuntimeError: FireTuner ERR: ERR:Invalid Lua State"));
        assert!(is_game_context_reset(
            "RemoteRPCError: RuntimeError: FireTuner connect 127.0.0.2:4318 failed: 由于目标计算机积极拒绝，无法连接。 (os error 10061)"
        ));
        assert!(is_game_context_reset("RemoteRPCError: RuntimeError: FireTuner closed"));
        assert!(is_game_context_reset(
            "RemoteRPCError: RuntimeError: FireTuner socket error: 远程主机强迫关闭了一个现有的连接。 (os error 10054)"
        ));
        assert!(!is_game_context_reset("Invalid bearer token"));

        let base = "wss://115.190.208.220/v1/session?players=2%2C3%2C1%2C4&map_mode=fog&client_version=0.0.15";
        let players_same = vec![
            json!({"id": 0, "human": true, "alive": true}),
            json!({"id": 1, "human": false, "alive": true}),
            json!({"id": 2, "human": false, "alive": true}),
            json!({"id": 3, "human": false, "alive": true}),
            json!({"id": 4, "human": false, "alive": true}),
        ];
        let (u1, sel1) = rebuild_ws_url_for_players(base, "2,3,1,4", &players_same);
        assert_eq!(sel1, json!([2, 3, 1, 4]));
        assert!(u1.contains("players=2%2C3%2C1%2C4"));
        assert!(u1.contains("map_mode=fog"));

        // Smaller reloaded save: keeps surviving selected IDs cleanly
        let players_small = vec![
            json!({"id": 0, "human": true, "alive": true}),
            json!({"id": 1, "human": false, "alive": true}),
            json!({"id": 2, "human": false, "alive": true}),
        ];
        let (u2, sel2) = rebuild_ws_url_for_players(base, "2,3,1,4", &players_small);
        assert_eq!(sel2, json!([2, 1]));
        assert!(u2.contains("players=2%2C1"));

        // Keyword players spec stays intact
        let kw_url = "wss://115.190.208.220/v1/session?players=all&map_mode=fog";
        let (u3, sel3) = rebuild_ws_url_for_players(kw_url, "all", &players_small);
        assert_eq!(u3, kw_url);
        assert_eq!(sel3, json!(["all"]));
    }

    #[test]
    fn match_prefs_restore_lobby_and_pre_update_state() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(100.0);
        *env.pids.lock().unwrap() = vec![4242];
        *env.probe_mode.lock().unwrap() = 2; // ingame_ready, game_id="test-g1", players=[0(h), 1(ai)]

        let mut init_cfg = ClientSettings {
            server_url: "https://example.org".into(),
            token: "civ6_tok".into(),
            remember_token: true,
            map_mode: "fog".into(),
            ..ClientSettings::default()
        };
        init_cfg.saved_matches.insert(
            "test-g1".into(),
            SavedMatchPrefs {
                players: vec![1],
                scenario: "tower_defense_t25".into(),
                route: "auto".into(),
                updated_at: now_unix_secs(),
            },
        );
        let ctrl = DesktopController::with_env(st.clone(), init_cfg, env.clone(), false, PUBLIC_KEY_B64);

        // Polling matching game_id exposes saved match_prefs atomically.
        ctrl.poll_game_once(false).unwrap();
        let snap = st.snapshot();
        assert_eq!(snap["match_prefs"]["key"], json!("test-g1"));
        assert_eq!(snap["match_prefs"]["players"], json!([1]));
        assert_eq!(snap["match_prefs"]["scenario"], json!("tower_defense_t25"));

        // Leaving to menu clears match_prefs.
        *env.probe_mode.lock().unwrap() = 1;
        ctrl.poll_game_once(false).unwrap();
        assert!(st.snapshot()["match_prefs"].is_null());

        // Pending lobby selection (for unmarked matches) resolves by fingerprint.
        let lobby_players = vec![
            json!({"id": 0, "human": true, "alive": true, "civ": "CIVILIZATION_CHINA"}),
            json!({"id": 1, "human": false, "alive": true, "civ": "CIVILIZATION_GREECE"}),
            json!({"id": 2, "human": false, "alive": true, "civ": "CIVILIZATION_KOREA"}),
        ];
        let fp = lobby_fingerprint(&lobby_players);
        assert_eq!(fp, "1:CIVILIZATION_GREECE,2:CIVILIZATION_KOREA");
        {
            let mut g = ctrl.inner.lock().unwrap();
            g.settings.pending_lobby = Some(PendingLobbySelection {
                lobby_fingerprint: fp.clone(),
                players: vec![2],
                scenario: "standard".into(),
                route: "culture".into(),
                expires_at: now_unix_secs() + 300,
            });
        }
        let resolved = ctrl.resolve_match_prefs(None, &lobby_players);
        assert_eq!(resolved["players"], json!([2]));
        assert_eq!(resolved["route"], json!("culture"));

        // Active session pre-update snapshot writes one-shot pending_resume.
        {
            let mut g = ctrl.inner.lock().unwrap();
            g.session_active.store(true, Ordering::SeqCst);
            g.active_session = Some(ActiveSessionPrefs {
                game_id: Some("test-g1".into()),
                players: vec![1, 2],
                scenario: "standard".into(),
                route: "science".into(),
                map_mode: "fog".into(),
            });
        }
        ctrl.save_pre_update_state(&json!({}));
        let saved = ctrl.current_settings();
        let pr = saved.pending_resume.as_ref().expect("pending_resume must be saved");
        assert_eq!(pr.game_id, "test-g1");
        assert_eq!(pr.players, vec![1, 2]);
        assert_eq!(pr.route, "science");
        assert_eq!(saved.saved_matches.get("test-g1").unwrap().players, vec![1, 2]);
    }

    #[test]
    fn auto_resume_consumes_marker_and_guards_mismatch() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(100.0);
        *env.pids.lock().unwrap() = vec![4242];
        *env.probe_mode.lock().unwrap() = 2; // game_id = "test-g1"

        let mut init_cfg = ClientSettings {
            server_url: "https://example.org".into(),
            token: "civ6_tok".into(),
            remember_token: true,
            map_mode: "fog".into(),
            ..ClientSettings::default()
        };
        init_cfg.pending_resume = Some(PendingResume {
            game_id: "different-match-id".into(),
            players: vec![1],
            scenario: "standard".into(),
            route: "auto".into(),
            map_mode: "fog".into(),
            expires_at: now_unix_secs() + 180,
        });
        let ctrl = DesktopController::with_env(st, init_cfg, env.clone(), false, PUBLIC_KEY_B64);

        // Must NOT auto-resume when game_id mismatches, and MUST clear the one-shot marker on disk.
        assert!(!ctrl.try_auto_resume_pending());
        assert!(ctrl.current_settings().pending_resume.is_none());
        assert!(!ctrl.is_session_active());
        assert!(env.saved_cfgs.lock().unwrap().last().unwrap().pending_resume.is_none());
    }

    #[test]
    fn resume_payload_and_route_roundtrip() {
        let p_std = build_resume_start_payload(&[1, 3], "fog", "standard", "science");
        assert_eq!(p_std["players"], json!([1, 3]));
        assert_eq!(p_std["victory_goals"], json!({"1": "science", "3": "science"}));
        assert!(p_std.get("scenario").is_none());
        assert_eq!(extract_route_from_payload(&p_std, "standard"), "science");

        let p_free = build_resume_start_payload(&[2], "live", "standard", "free");
        assert!(p_free.get("victory_goals").is_none());
        assert_eq!(extract_route_from_payload(&p_free, "standard"), "free");

        let p_td = build_resume_start_payload(&[1, 2], "fog", "tower_defense_now", "science");
        assert_eq!(p_td["scenario"], json!("tower_defense_now"));
        assert!(p_td.get("victory_goals").is_none());
        assert_eq!(extract_route_from_payload(&p_td, "tower_defense_now"), "auto");
    }

    #[test]
    fn force_probe_bypasses_stale_cache_while_session_active() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(100.0);
        *env.pids.lock().unwrap() = vec![4242];
        *env.probe_mode.lock().unwrap() = 2; // initially ingame_ready

        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings {
                server_url: "https://example.org".into(),
                token: "civ6_tok".into(),
                remember_token: true,
                map_mode: "fog".into(),
                ..ClientSettings::default()
            },
            env.clone(),
            false,
            PUBLIC_KEY_B64,
        );

        assert_eq!(ctrl.poll_game_once(false).unwrap()["status"], json!("ingame_ready"));

        // Simulate active hosting session when Civ 6 enters reload/loading screen (FireTuner offline).
        ctrl.inner.lock().unwrap().session_active.store(true, Ordering::SeqCst);
        *env.probe_mode.lock().unwrap() = 0;

        // Background poller (force_probe=false) respects active session and returns cached state.
        assert_eq!(ctrl.poll_game_once(false).unwrap()["status"], json!("ingame_ready"));
        // Restart waiter (force_probe=true) MUST probe FireTuner live and see `loading`.
        assert_eq!(ctrl.poll_game_once(true).unwrap()["status"], json!("loading"));
    }

    #[test]
    fn mandatory_latest_update_blocks_start_and_auto_update_falls_back_cleanly() {
        use crate::updater::canonical_manifest_bytes;
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        use ed25519_dalek::{Signer, SigningKey};
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let sk = SigningKey::from_bytes(&[77u8; 32]);
        let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
        let mut mf = json!({
            "version": "9.9.9",
            "min_required_version": "9.9.9",
            "url": "/v1/releases/missing-9.9.9.exe",
            "sha256": "a".repeat(64),
            "size": 1024,
            "release_notes_zh": "内测强制更新",
        });
        let sig = sk.sign(&canonical_manifest_bytes(&mf).unwrap());
        mf["signature"] = json!(B64.encode(sig.to_bytes()));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mf_srv = mf.clone();
        let srv = thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut s, _)) = listener.accept() else { break; };
                let mut br = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                let _ = br.read_line(&mut first);
                let path = first.split_whitespace().nth(1).unwrap_or("");
                loop {
                    let mut line = String::new();
                    if br.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let (status, body) = match path {
                    "/v1/bootstrap" => ("200 OK", json!({"config": {"default_map_mode": "fog", "min_client_version": "9.9.9"}}).to_string()),
                    "/v1/update/manifest.json" => ("200 OK", mf_srv.to_string()),
                    "/v1/me" => ("200 OK", json!({"account": {"label": "tester", "budget_usd": 5.0, "spent_usd": 0.0}}).to_string()),
                    _ => ("404 Not Found", "Not Found".to_string()),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let st = SpectatorState::new(Some(HashMap::new()), false);
        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings {
                server_url: format!("http://127.0.0.1:{port}"),
                token: "civ6_tok".into(),
                remember_token: true,
                map_mode: "fog".into(),
                ..ClientSettings::default()
            },
            FakeEnv::new(100.0),
            false,
            &pub_b64,
        );

        // 1. Auto-update disabled by default (safe for tests).
        ctrl.sync_server_state().unwrap();
        assert!(!ctrl.maybe_trigger_auto_update());

        // 2. Starting session while outdated is politely blocked.
        let err = ctrl.start_session(&json!({"players": [1]})).unwrap_err();
        assert!(err.contains("v9.9.9"), "unexpected err: {err}");
        assert!(err.contains("立即自动更新"), "unexpected err: {err}");

        // 3. When auto-update is enabled, it triggers ONCE; on 404 download failure it cleanly falls
        //    back to auto_state="failed" and does NOT retry in a loop for the same version.
        ctrl.enable_auto_update();
        assert!(ctrl.maybe_trigger_auto_update());
        // Wait for background auto-update thread to hit 404 and settle into "failed".
        for _ in 0..60 {
            if st.snapshot()["update"]["auto_state"] == json!("failed") {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(st.snapshot()["update"]["auto_state"], json!("failed"));
        assert!(st.snapshot()["update"]["auto_error"].is_string());
        assert!(!ctrl.maybe_trigger_auto_update(), "must not infinite-loop same failed version");

        // 4. Subsequent sync preserves failed state for same version.
        let _ = ctrl.sync_bootstrap_and_update();
        assert_eq!(st.snapshot()["update"]["auto_state"], json!("failed"));

        // Drain server thread cleanly (ignore remaining accepts).
        drop(srv);
    }

    #[test]
    fn observer_mode_normalization_restart_player0_and_nil_safe_turn_guard() {
        assert_eq!(normalize_scenario("observer"), "observer");
        assert_eq!(normalize_scenario("autoplay"), "observer");
        assert_eq!(
            extract_route_from_payload(&json!({"route": "auto"}), "observer"),
            "auto"
        );
        // Nil-safe ui_turn_lua when human seat is PlayerTypes.OBSERVER (1000)
        let turn_lua = crate::local_queries::ui_turn_lua(12, 1000);
        assert!(turn_lua.contains("not Players[1000]"), "got: {turn_lua}");

        // Restarting in observer mode preserves Player 0 in the controlled list
        let players = vec![
            json!({"id": 0, "human": true, "alive": true}),
            json!({"id": 1, "human": false, "alive": true}),
            json!({"id": 2, "human": false, "alive": true}),
        ];
        let (new_url, new_sel) = rebuild_ws_url_for_players(
            "wss://example.org/v1/session?players=0,1,2&scenario=observer",
            "0,1,2",
            &players,
        );
        assert!(new_url.contains("players=0%2C1%2C2") || new_url.contains("players=0,1,2"));
        assert_eq!(new_sel, json!([0, 1, 2]));
    }

    #[test]
    fn update_download_progress_exposed_and_cleared_on_state_transition() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(1000.0);
        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings::default(),
            env,
            false,
            PUBLIC_KEY_B64,
        );

        ctrl.set_update_auto_state("downloading", None);
        ctrl.set_update_download_progress(DownloadProgress {
            downloaded: 18_000_000,
            total: 36_000_000,
            speed_bps: 1_900_000,
        });
        let snap = st.snapshot();
        assert_eq!(snap["update"]["auto_state"], json!("downloading"));
        assert_eq!(snap["update"]["progress"]["pct"], json!(50));
        assert_eq!(snap["update"]["progress"]["downloaded"], json!(18_000_000));
        assert_eq!(snap["update"]["progress"]["total"], json!(36_000_000));
        assert_eq!(snap["update"]["progress"]["speed_bps"], json!(1_900_000));

        ctrl.set_update_auto_state("failed", Some("network timeout"));
        let snap2 = st.snapshot();
        assert_eq!(snap2["update"]["auto_state"], json!("failed"));
        assert_eq!(snap2["update"]["progress"], Value::Null);
    }

    #[test]
    fn observer_mode_preserves_origin_human_and_high_difficulty_no_ai_bonus() {
        let st = SpectatorState::new(Some(HashMap::new()), false);
        let env = FakeEnv::new(100.0);
        *env.pids.lock().unwrap() = vec![4242];
        *env.probe_mode.lock().unwrap() = 2;
        *env.custom_ctx.lock().unwrap() = Some(json!({
            "is_multiplayer": false,
            "turn": 1,
            "game_id": "deity-match",
            "human": 0,
            "autoplay_active": false,
            "difficulty": "DIFFICULTY_DEITY",
            "origin_human_id": 0,
            "players": [
                {"id": 0, "human": true, "alive": true},
                {"id": 1, "human": false, "alive": true},
                {"id": 2, "human": false, "alive": true},
            ],
        }));

        let ctrl = DesktopController::with_env(
            st.clone(),
            ClientSettings::default(),
            env.clone(),
            false,
            PUBLIC_KEY_B64,
        );

        let info = ctrl.poll_game_once(false).unwrap();
        assert_eq!(info["difficulty"], json!("DIFFICULTY_DEITY"));
        assert_eq!(info["origin_human_id"], json!(0));
        assert_eq!(info["players"][0]["no_ai_bonus"], json!(true));
        assert_eq!(info["players"][1]["no_ai_bonus"], json!(false));

        // Simulate AutoplayManager taking over: local human becomes 1000, seat 0 human=false,
        // and even if Lua omits origin_human_id, controller preserves seat 0 and Deity difficulty.
        *env.custom_ctx.lock().unwrap() = Some(json!({
            "is_multiplayer": false,
            "turn": 5,
            "game_id": "deity-match",
            "human": 1000,
            "autoplay_active": true,
            "difficulty": "DIFFICULTY_DEITY",
            "players": [
                {"id": 0, "human": false, "alive": true},
                {"id": 1, "human": false, "alive": true},
                {"id": 2, "human": false, "alive": true},
            ],
        }));
        let info_obs = ctrl.poll_game_once(true).unwrap();
        assert_eq!(info_obs["origin_human_id"], json!(0));
        assert_eq!(info_obs["difficulty"], json!("DIFFICULTY_DEITY"));
        assert_eq!(info_obs["players"][0]["no_ai_bonus"], json!(true));
        assert_eq!(info_obs["players"][1]["no_ai_bonus"], json!(false));

        // Live scoreboard pushed during observer mode preserves no_ai_bonus on seat 0.
        st.push(&json!({
            "kind": "scoreboard",
            "turn": 5,
            "players": [
                {"id": 0, "is_human": false, "is_external_ai": false, "score": 30},
                {"id": 1, "is_human": false, "is_external_ai": true, "score": 65},
            ],
        }));
        let snap = st.snapshot();
        assert_eq!(snap["players"][0]["no_ai_bonus"], json!(true));
        assert_eq!(snap["players"][1]["no_ai_bonus"], json!(false));

        // Switching to a Prince match clears high-difficulty flag so no_ai_bonus is false.
        *env.custom_ctx.lock().unwrap() = Some(json!({
            "is_multiplayer": false,
            "turn": 1,
            "game_id": "prince-match",
            "human": 0,
            "autoplay_active": false,
            "difficulty": "DIFFICULTY_PRINCE",
            "origin_human_id": 0,
            "players": [
                {"id": 0, "human": true, "alive": true},
                {"id": 1, "human": false, "alive": true},
            ],
        }));
        let info_prince = ctrl.poll_game_once(true).unwrap();
        assert_eq!(info_prince["difficulty"], json!("DIFFICULTY_PRINCE"));
        assert_eq!(info_prince["players"][0]["no_ai_bonus"], json!(false));
        assert_eq!(info_prince["players"][1]["no_ai_bonus"], json!(false));
    }
}
