//! Localhost-only Chinese spectator state store + hardened HTTP server (`127.0.0.1:<port>`).
//!
//! Preserves 100% API, ETag/304, rotating CSP nonce, DNS-rebinding Host validation,
//! Sec-Fetch-Site/Origin/Referer checks, 415 Content-Type check, and X-Civ6-CSRF parity.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};
use url::Url;

use crate::asset_loader::read_asset_bytes;
use crate::civ6_locator::{load_or_build_zh_dict, ui_action_zh_defaults};
use crate::{APP_NAME_ZH, VERSION};

fn token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(?:CIVILIZATION|LEADER|TECH|CIVIC|UNIT|BUILDING|DISTRICT|PROJECT|GOVERNMENT|POLICY|GOVERNOR|IMPROVEMENT|BELIEF|RESOURCE|ERA|GREAT_PERSON_INDIVIDUAL|GREATWORK|VICTORY|WMD|DIPLOACTION|DIPLOMATIC_DELEGATION|RESIDENT_EMBASSY|DECLARE_FRIEND|RENEW_ALLIANCE|DENOUNCE|SURPRISE_WAR|FORMAL_WAR|HOLY_WAR|LIBERATION_WAR|RECONQUEST_WAR|PROTECTORATE_WAR|TERRITORIAL_WAR|COLONIAL_WAR)_[A-Z0-9_]+\b|\bLOC_[A-Z0-9_]+\b",
        )
        .unwrap()
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn build_local_csp(nonce: &str) -> String {
    format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    )
}

fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let raw = if_none_match.trim();
    if raw.is_empty() {
        return false;
    }
    if raw == "*" {
        return true;
    }
    let target = etag.trim();
    for part in raw.split(',') {
        let mut cand = part.trim();
        if let Some(stripped) = cand.strip_prefix("W/") {
            cand = stripped.trim();
        }
        if cand == target {
            return true;
        }
    }
    false
}

fn random_urlsafe(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(&buf)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Returns `true` iff `difficulty` is strictly above Prince (`DIFFICULTY_PRINCE`),
/// i.e. King / Emperor / Immortal / Deity where Civ 6 grants AI-only bonuses.
pub fn is_high_difficulty(difficulty: Option<&str>) -> bool {
    let Some(raw) = difficulty.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    matches!(
        raw.to_ascii_uppercase().as_str(),
        "DIFFICULTY_KING" | "DIFFICULTY_EMPEROR" | "DIFFICULTY_IMMORTAL" | "DIFFICULTY_DEITY"
    )
}

/// Returns `true` iff `player_id` is the original human seat in a game above Prince difficulty,
/// where Civ 6's engine permanently denies AI yield & starting-unit bonuses even in Observer mode.
pub fn seat_has_no_ai_bonus(
    player_id: Option<i64>,
    origin_human_id: Option<i64>,
    difficulty: Option<&str>,
) -> bool {
    match (player_id, origin_human_id) {
        (Some(pid), Some(ohid)) if pid == ohid => is_high_difficulty(difficulty),
        _ => false,
    }
}

struct SpectatorInner {
    rev: u64,
    cached_rev: u64,
    cached_json: Vec<u8>,
    zh_map: HashMap<String, String>,
    balance_popup_seq: u64,
    balance_recovered_seq: u64,
    state: Map<String, Value>,
}

impl SpectatorInner {
    fn bump_rev(&mut self) {
        self.rev += 1;
        self.state.insert("rev".into(), json!(self.rev));
    }

    fn tr_str(&self, raw: Option<&str>) -> String {
        let Some(s) = raw else { return String::new() };
        if s.is_empty() {
            return String::new();
        }
        if let Some(v) = self.zh_map.get(s) {
            return v.clone();
        }
        if let Some(alt) = s.strip_prefix("CIVILIZATION_") {
            if let Some(v) = self.zh_map.get(alt) {
                return v.clone();
            }
        }
        token_regex()
            .replace_all(s, |caps: &regex::Captures| {
                let m = &caps[0];
                self.zh_map
                    .get(m)
                    .cloned()
                    .unwrap_or_else(|| m.to_string())
            })
            .into_owned()
    }
}

#[derive(Clone)]
pub struct SpectatorState {
    inner: Arc<Mutex<SpectatorInner>>,
}

impl SpectatorState {
    pub fn new(zh_map: Option<HashMap<String, String>>, async_zh_load: bool) -> Self {
        let (initial_map, start_async) = match zh_map {
            Some(m) => (m, false),
            None if async_zh_load => (ui_action_zh_defaults(), true),
            None => (load_or_build_zh_dict(None, None), false),
        };
        let initial_val = json!({
            "rev": 1,
            "app_name": APP_NAME_ZH,
            "app_version": VERSION,
            "server_url": "",
            "token_configured": false,
            "remember_token": true,
            "map_mode": "fog",
            "account": null,
            "bootstrap": null,
            "update": {"available": false, "required": false, "current_version": VERSION, "latest_version": VERSION},
            "game": {"status": "not_running", "turn": null, "game_id": null, "players": []},
            "difficulty": null,
            "origin_human_id": null,
            "match_prefs": null,
            "running": false,
            "selected_players": [],
            "game_id": null,
            "turn": null,
            "status_zh": "等待连接",
            "mode_zh": "薄客户端",
            "used_usd": 0.0,
            "cap_usd": null,
            "players": [],
            "scoreboard_history": [],
            "events": [],
            "plans": [],
            "deep_thinking": {},
            "quick_thinking": {},
            "s1_stats": {"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}},
            "victory": null,
            "budget_fallback": null,
            "upstream_balance": null,
            "fatal_error": null,
        });
        let st = Self {
            inner: Arc::new(Mutex::new(SpectatorInner {
                rev: 1,
                cached_rev: 0,
                cached_json: Vec::new(),
                zh_map: initial_map,
                balance_popup_seq: 0,
                balance_recovered_seq: 0,
                state: initial_val.as_object().unwrap().clone(),
            })),
        };
        if start_async {
            let cloned = st.clone();
            thread::Builder::new()
                .name("civ6-zh-dict".into())
                .spawn(move || {
                    let loaded = load_or_build_zh_dict(None, None);
                    cloned.replace_zh_map(loaded);
                })
                .ok();
        }
        st
    }

    pub fn replace_zh_map(&self, loaded: HashMap<String, String>) {
        let mut g = self.inner.lock().unwrap();
        g.zh_map = loaded;
        if let Some(game_obj) = g.state.get("game").and_then(|v| v.as_object()).cloned() {
            if let Some(players) = game_obj.get("players").and_then(|v| v.as_array()) {
                let mut retranslated = Vec::with_capacity(players.len());
                for p in players {
                    if let Some(mut row) = p.as_object().cloned() {
                        let civ = row.get("civ").and_then(|v| v.as_str());
                        let leader = row.get("leader").and_then(|v| v.as_str());
                        let id_s = row.get("id").map(|v| v.to_string()).unwrap_or_default();
                        let civ_zh = g.tr_str(civ);
                        let leader_zh = g.tr_str(leader);
                        row.insert(
                            "civ_zh".into(),
                            json!(if civ_zh.is_empty() { format!("文明 {id_s}") } else { civ_zh }),
                        );
                        row.insert("leader_zh".into(), json!(leader_zh));
                        retranslated.push(Value::Object(row));
                    }
                }
                let mut updated = game_obj;
                updated.insert("players".into(), Value::Array(retranslated));
                g.state.insert("game".into(), Value::Object(updated));
            }
        }
        g.bump_rev();
        g.cached_json.clear();
    }

    pub fn tr(&self, raw: Option<&str>) -> String {
        self.inner.lock().unwrap().tr_str(raw)
    }

    pub fn update_control_map(&self, fields: Map<String, Value>) {
        let mut g = self.inner.lock().unwrap();
        let mut changed = false;

        let game_in = fields.get("game").and_then(|v| v.as_object());
        let eff_difficulty: Option<String> = fields
            .get("difficulty")
            .or_else(|| game_in.and_then(|o| o.get("difficulty")))
            .map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            })
            .unwrap_or_else(|| {
                g.state
                    .get("difficulty")
                    .or_else(|| g.state.get("game").and_then(|v| v.get("difficulty")))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            });
        let eff_origin_human_id: Option<i64> = fields
            .get("origin_human_id")
            .or_else(|| game_in.and_then(|o| o.get("origin_human_id")))
            .map(|v| v.as_i64().filter(|&id| (0..62).contains(&id)))
            .unwrap_or_else(|| {
                g.state
                    .get("origin_human_id")
                    .or_else(|| g.state.get("game").and_then(|v| v.get("origin_human_id")))
                    .and_then(|v| v.as_i64())
                    .filter(|&id| (0..62).contains(&id))
            })
            .or_else(|| {
                game_in.and_then(|o| {
                    o.get("human")
                        .and_then(|v| v.as_i64())
                        .filter(|&id| (0..62).contains(&id))
                        .or_else(|| {
                            o.get("players")
                                .and_then(|v| v.as_array())
                                .and_then(|arr| {
                                    arr.iter().find_map(|p| {
                                        (p.get("human").and_then(|v| v.as_bool()) == Some(true))
                                            .then(|| p.get("id").and_then(|v| v.as_i64()))
                                            .flatten()
                                            .filter(|&id| (0..62).contains(&id))
                                    })
                                })
                        })
                })
            });

        if !fields.contains_key("difficulty") {
            if let Some(d_val) = game_in.and_then(|o| o.get("difficulty")) {
                if g.state.get("difficulty") != Some(d_val) {
                    g.state.insert("difficulty".into(), d_val.clone());
                    changed = true;
                }
            }
        }
        if !fields.contains_key("origin_human_id") {
            if let Some(oh_val) = game_in.and_then(|o| o.get("origin_human_id")) {
                if g.state.get("origin_human_id") != Some(oh_val) {
                    g.state.insert("origin_human_id".into(), oh_val.clone());
                    changed = true;
                }
            }
        }

        for (k, v) in fields {
            let new_val = if k == "game" {
                if let Some(mut obj) = v.as_object().cloned() {
                    let mut translated = Vec::new();
                    if let Some(players) = obj.get("players").and_then(|x| x.as_array()) {
                        for p in players {
                            if let Some(mut row) = p.as_object().cloned() {
                                if !row.contains_key("civ_zh") {
                                    let civ = row.get("civ").and_then(|x| x.as_str());
                                    let id_s = row.get("id").map(|x| x.to_string()).unwrap_or_default();
                                    let civ_zh = g.tr_str(civ);
                                    row.insert(
                                        "civ_zh".into(),
                                        json!(if civ_zh.is_empty() { format!("文明 {id_s}") } else { civ_zh }),
                                    );
                                }
                                if !row.contains_key("leader_zh") {
                                    let leader = row.get("leader").and_then(|x| x.as_str());
                                    row.insert("leader_zh".into(), json!(g.tr_str(leader)));
                                }
                                let pid = row.get("id").and_then(|x| x.as_i64());
                                let no_ai_bonus = seat_has_no_ai_bonus(
                                    pid,
                                    eff_origin_human_id,
                                    eff_difficulty.as_deref(),
                                );
                                row.insert("no_ai_bonus".into(), json!(no_ai_bonus));
                                translated.push(Value::Object(row));
                            }
                        }
                    }
                    obj.insert("players".into(), Value::Array(translated));
                    Value::Object(obj)
                } else {
                    v
                }
            } else {
                v
            };
            if g.state.get(&k) != Some(&new_val) {
                g.state.insert(k, new_val);
                changed = true;
            }
        }
        if changed {
            g.bump_rev();
        }
    }

    pub fn update_control(&self, fields: Value) {
        if let Some(obj) = fields.as_object() {
            self.update_control_map(obj.clone());
        }
    }

    pub fn reset_session_view(&self, status_zh: &str) {
        let mut g = self.inner.lock().unwrap();
        g.state.insert("turn".into(), Value::Null);
        g.state.insert("used_usd".into(), json!(0.0));
        g.state.insert("cap_usd".into(), Value::Null);
        g.state.insert("players".into(), json!([]));
        g.state.insert("scoreboard_history".into(), json!([]));
        g.state.insert("events".into(), json!([]));
        g.state.insert("plans".into(), json!([]));
        g.state.insert("deep_thinking".into(), json!({}));
        g.state.insert("quick_thinking".into(), json!({}));
        g.state.insert(
            "s1_stats".into(),
            json!({"waves": 0, "actions": 0, "total_latency_ms": 0, "categories": {}}),
        );
        g.state.insert("victory".into(), Value::Null);
        g.state.insert("budget_fallback".into(), Value::Null);
        g.state.insert("upstream_balance".into(), Value::Null);
        g.state.insert("fatal_error".into(), Value::Null);
        g.state.insert("status_zh".into(), json!(status_zh));
        g.bump_rev();
    }

    pub fn push(&self, event: &Value) -> Value {
        let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let mut g = self.inner.lock().unwrap();

        if let Some(gid) = event.get("game_id") {
            g.state.insert("game_id".into(), gid.clone());
        }
        if let Some(t) = event.get("turn").and_then(|v| v.as_i64()) {
            g.state.insert("turn".into(), json!(t));
        }
        if let Some(u) = event.get("used_usd").and_then(|v| v.as_f64()) {
            let rounded = (u * 10000.0).round() / 10000.0;
            g.state.insert("used_usd".into(), json!(rounded));
        }
        if let Some(c) = event.get("cap_usd") {
            g.state.insert("cap_usd".into(), c.clone());
        }
        if let Some(m) = event.get("mode_zh").and_then(|v| v.as_str()) {
            g.state.insert("mode_zh".into(), json!(m));
        }
        if let Some(s) = event.get("status_zh").and_then(|v| v.as_str()) {
            g.state.insert("status_zh".into(), json!(s));
        }

        match kind {
            "scoreboard" => {
                let eff_diff: Option<String> = event
                    .get("difficulty")
                    .and_then(|v| v.as_str())
                    .or_else(|| g.state.get("difficulty").and_then(|v| v.as_str()))
                    .or_else(|| {
                        g.state
                            .get("game")
                            .and_then(|v| v.get("difficulty"))
                            .and_then(|v| v.as_str())
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let eff_ohid: Option<i64> = event
                    .get("origin_human_id")
                    .and_then(|v| v.as_i64())
                    .or_else(|| g.state.get("origin_human_id").and_then(|v| v.as_i64()))
                    .or_else(|| {
                        g.state
                            .get("game")
                            .and_then(|v| v.get("origin_human_id"))
                            .and_then(|v| v.as_i64())
                    })
                    .filter(|&id| (0..62).contains(&id));
                let mut rows = Vec::new();
                if let Some(players) = event.get("players").and_then(|v| v.as_array()) {
                    for p in players {
                        let mut pills: Vec<String> = Vec::new();
                        if let Some(vp) = p.get("victory_progress").and_then(|v| v.as_object()) {
                            let sci_stage = vp
                                .get("science_stage")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            if sci_stage != 0 {
                                let ly = vp.get("science_ly").and_then(|v| v.as_f64());
                                let need = vp.get("science_need").and_then(|v| v.as_i64()).unwrap_or(0);
                                let ly_txt = if let Some(ly_v) = ly {
                                    if need != 0 {
                                        if (ly_v - ly_v.round()).abs() < 1e-9 {
                                            format!(" · {}/{}光年", ly_v as i64, need)
                                        } else {
                                            format!(" · {ly_v}/{need}光年")
                                        }
                                    } else {
                                        String::new()
                                    }
                                } else {
                                    String::new()
                                };
                                pills.push(format!("航天 {sci_stage}/4{ly_txt}"));
                            } else if let Some(sp) = vp.get("spaceports").and_then(|v| v.as_i64()) {
                                if sp != 0 {
                                    pills.push(format!("宇航中心 {sp}"));
                                }
                            }
                            if let (Some(t), Some(cn)) = (vp.get("tourism"), vp.get("culture_need")) {
                                if !t.is_null() && cn.as_i64().unwrap_or(0) != 0 {
                                    pills.push(format!("游客 {t}/{cn}"));
                                }
                            }
                            if let Some(dvp) = vp.get("dip_vp").and_then(|v| v.as_i64()) {
                                if dvp != 0 {
                                    pills.push(format!("外交 {dvp}/20"));
                                }
                            }
                            if let Some(rc) = vp.get("rel_conv").and_then(|v| v.as_i64()) {
                                if rc != 0 {
                                    let rn = vp
                                        .get("rel_need")
                                        .map(|v| v.to_string())
                                        .unwrap_or_else(|| "?".into());
                                    pills.push(format!("宗教 {rc}/{rn}"));
                                }
                            }
                        }
                        let id_val = p.get("id").cloned().unwrap_or(Value::Null);
                        let pid = id_val.as_i64();
                        let no_ai_bonus = p
                            .get("no_ai_bonus")
                            .and_then(|v| v.as_bool())
                            .unwrap_or_else(|| {
                                seat_has_no_ai_bonus(pid, eff_ohid, eff_diff.as_deref())
                            });
                        let civ_zh_raw = g.tr_str(p.get("civ").and_then(|v| v.as_str()));
                        let civ_zh = if civ_zh_raw.is_empty() {
                            format!("文明 {id_val}")
                        } else {
                            civ_zh_raw
                        };
                        let leader_zh = g.tr_str(p.get("leader").and_then(|v| v.as_str()));
                        let role_zh = if p.get("is_human").and_then(|v| v.as_bool()).unwrap_or(false) {
                            "玩家自己"
                        } else if p
                            .get("is_external_ai")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            "外部 AI"
                        } else {
                            "原版 AI"
                        };
                        rows.push(json!({
                            "id": id_val,
                            "civ_zh": civ_zh,
                            "leader_zh": leader_zh,
                            "role_zh": role_zh,
                            "is_external_ai": p.get("is_external_ai").and_then(|v| v.as_bool()).unwrap_or(false),
                            "no_ai_bonus": no_ai_bonus,
                            "victory_goal": p.get("victory_goal").cloned().unwrap_or(Value::Null),
                            "score": p.get("score").cloned().unwrap_or(Value::Null),
                            "cities": p.get("cities").cloned().unwrap_or(Value::Null),
                            "science": p.get("science").cloned().unwrap_or(Value::Null),
                            "culture": p.get("culture").cloned().unwrap_or(Value::Null),
                            "faith": p.get("faith").cloned().unwrap_or(Value::Null),
                            "military": p.get("military").cloned().unwrap_or(Value::Null),
                            "victory_progress": p.get("victory_progress").cloned().unwrap_or(Value::Null),
                            "victory_pills": pills,
                        }));
                    }
                }
                g.state.insert("players".into(), Value::Array(rows.clone()));
                let t_val = event
                    .get("turn")
                    .and_then(|v| v.as_i64())
                    .or_else(|| g.state.get("turn").and_then(|v| v.as_i64()));
                if let Some(tv) = t_val {
                    let snap_players: Vec<Value> = rows
                        .iter()
                        .map(|r| {
                            json!({
                                "id": r["id"],
                                "civ_zh": r["civ_zh"],
                                "role_zh": r["role_zh"],
                                "score": r["score"],
                                "science": r["science"],
                                "culture": r["culture"],
                                "military": r["military"],
                            })
                        })
                        .collect();
                    let snap_row = json!({"turn": tv, "players": snap_players});
                    let hist = g
                        .state
                        .entry("scoreboard_history".to_string())
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                        .unwrap();
                    if hist.last().and_then(|x| x.get("turn")).and_then(|x| x.as_i64()) == Some(tv) {
                        *hist.last_mut().unwrap() = snap_row;
                    } else {
                        hist.push(snap_row);
                    }
                    if hist.len() > 120 {
                        let drain_n = hist.len() - 120;
                        hist.drain(0..drain_n);
                    }
                }
            }
            "decision_event" => {
                let mut text = g.tr_str(event.get("summary").and_then(|v| v.as_str()));
                if let Some(items) = event.get("items").and_then(|v| v.as_array()) {
                    for item in items {
                        let t = g.tr_str(item.as_str());
                        if !t.is_empty() && !text.contains(&t) {
                            if text.is_empty() {
                                text = t;
                            } else {
                                text = format!("{text} · {t}");
                            }
                        }
                    }
                }
                let mut steps_zh = Vec::new();
                let mut cat_counts: Vec<String> = Vec::new();
                if let Some(steps) = event.get("steps").and_then(|v| v.as_array()) {
                    for s in steps {
                        if let Some(so) = s.as_object() {
                            let cat = so
                                .get("category")
                                .and_then(|v| v.as_str())
                                .unwrap_or("govern")
                                .to_string();
                            cat_counts.push(cat.clone());
                            let detail_raw = so.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                            steps_zh.push(json!({
                                "category": cat,
                                "cat_zh": so.get("cat_zh").and_then(|v| v.as_str()).unwrap_or("操作"),
                                "detail": g.tr_str(Some(detail_raw)),
                                "status": so.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                                "status_zh": so.get("status_zh").and_then(|v| v.as_str()).unwrap_or("已处理"),
                            }));
                        }
                    }
                }
                let lat = event.get("latency_ms").and_then(|v| v.as_i64()).unwrap_or(0);
                let act_n = event
                    .get("actions_executed")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(steps_zh.len() as i64);

                let civ_zh_tr = g.tr_str(event.get("civ").and_then(|v| v.as_str()));
                let civ_zh = if !civ_zh_tr.is_empty() {
                    civ_zh_tr
                } else {
                    event
                        .get("civ_zh")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| {
                            format!(
                                "文明 {}",
                                event.get("player_id").map(|v| v.to_string()).unwrap_or_default()
                            )
                        })
                };
                let leader_tr = g.tr_str(event.get("leader").and_then(|v| v.as_str()));
                let leader_zh = if !leader_tr.is_empty() {
                    leader_tr
                } else {
                    event
                        .get("leader_zh")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                let summary_zh = if text.is_empty() {
                    "完成本回合决策".to_string()
                } else {
                    text
                };
                let plan_hl = g.tr_str(event.get("plan_headline").and_then(|v| v.as_str()));
                let ev_turn = event
                    .get("turn")
                    .cloned()
                    .unwrap_or_else(|| g.state.get("turn").cloned().unwrap_or(Value::Null));

                if let Some(s1) = g.state.get_mut("s1_stats").and_then(|v| v.as_object_mut()) {
                    let w = s1.get("waves").and_then(|v| v.as_i64()).unwrap_or(0) + 1;
                    let a = s1.get("actions").and_then(|v| v.as_i64()).unwrap_or(0) + act_n;
                    let l = s1.get("total_latency_ms").and_then(|v| v.as_i64()).unwrap_or(0) + lat;
                    s1.insert("waves".into(), json!(w));
                    s1.insert("actions".into(), json!(a));
                    s1.insert("total_latency_ms".into(), json!(l));
                    if let Some(cats) = s1.get_mut("categories").and_then(|v| v.as_object_mut()) {
                        for cat in cat_counts {
                            let cur = cats.get(&cat).and_then(|v| v.as_i64()).unwrap_or(0);
                            cats.insert(cat, json!(cur + 1));
                        }
                    }
                }
                let ev_entry = json!({
                    "turn": ev_turn,
                    "player_id": event.get("player_id").cloned().unwrap_or(Value::Null),
                    "civ_zh": civ_zh,
                    "leader_zh": leader_zh,
                    "wave": event.get("wave").cloned().unwrap_or(Value::Null),
                    "latency_ms": lat,
                    "slots_evaluated": event.get("slots_evaluated").cloned().unwrap_or(Value::Null),
                    "slots_skipped": event.get("slots_skipped").cloned().unwrap_or(Value::Null),
                    "actions_executed": act_n,
                    "end_turn_confidence": event.get("end_turn_confidence").cloned().unwrap_or(Value::Null),
                    "steps": steps_zh,
                    "plan_headline": plan_hl,
                    "end_turn": event.get("end_turn").and_then(|v| v.as_bool()).unwrap_or(false),
                    "text_zh": summary_zh,
                    "at_ms": now_ms(),
                });
                let evs = g
                    .state
                    .entry("events".to_string())
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .unwrap();
                evs.push(ev_entry);
                if evs.len() > 300 {
                    let dn = evs.len() - 300;
                    evs.drain(0..dn);
                }
                if g.state
                    .get("upstream_balance")
                    .and_then(|v| v.get("paused"))
                    .and_then(|v| v.as_bool())
                    == Some(true)
                {
                    g.balance_recovered_seq += 1;
                    let rseq = g.balance_recovered_seq;
                    let pseq = g.balance_popup_seq;
                    g.state.insert(
                        "upstream_balance".into(),
                        json!({
                            "paused": false,
                            "recovered": true,
                            "popup_seq": pseq,
                            "recovered_seq": rseq,
                            "message_zh": "云端 AI 账户余额已恢复，托管已自动继续！",
                        }),
                    );
                }
                if event.get("end_turn").and_then(|v| v.as_bool()).unwrap_or(false) {
                    if let Some(pid) = event.get("player_id").and_then(|v| v.as_i64()) {
                        if let Some(obj) = g.state.get_mut("quick_thinking").and_then(|v| v.as_object_mut()) {
                            obj.remove(&pid.to_string());
                        }
                    }
                }
                g.bump_rev();
                return json!({"ok": true, "translated": {"summary_zh": summary_zh, "steps_zh": steps_zh}});
            }
            "thinking" => {
                // System 1 (quick_start/quick_end) & System 2 (deep_start/deep_end) lifecycle markers.
                if let Some(pid) = event.get("player_id").and_then(|v| v.as_i64()) {
                    let phase = event.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                    let turn = event.get("turn").cloned().unwrap_or(Value::Null);
                    if phase == "deep_start" || phase == "deep_end" {
                        let map = g
                            .state
                            .entry("deep_thinking".to_string())
                            .or_insert_with(|| json!({}));
                        if let Some(obj) = map.as_object_mut() {
                            if phase == "deep_start" {
                                obj.insert(pid.to_string(), json!({"turn": turn, "since_ms": now_ms()}));
                            } else {
                                obj.remove(&pid.to_string());
                            }
                        }
                    } else if phase == "quick_start" || phase == "quick_end" {
                        let map = g
                            .state
                            .entry("quick_thinking".to_string())
                            .or_insert_with(|| json!({}));
                        if let Some(obj) = map.as_object_mut() {
                            if phase == "quick_start" {
                                obj.insert(pid.to_string(), json!({"turn": turn, "since_ms": now_ms()}));
                            } else {
                                obj.remove(&pid.to_string());
                            }
                        }
                    }
                }
            }
            "plan_update" => {
                if let Some(pid) = event.get("player_id").and_then(|v| v.as_i64()) {
                    if let Some(obj) = g.state.get_mut("deep_thinking").and_then(|v| v.as_object_mut()) {
                        obj.remove(&pid.to_string());
                    }
                }
                let civ_tr = g.tr_str(event.get("civ").and_then(|v| v.as_str()));
                let civ_zh = if !civ_tr.is_empty() {
                    civ_tr
                } else {
                    event
                        .get("civ_zh")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| {
                            format!(
                                "文明 {}",
                                event.get("player_id").map(|v| v.to_string()).unwrap_or_default()
                            )
                        })
                };
                let leader_tr = g.tr_str(event.get("leader").and_then(|v| v.as_str()));
                let leader_zh = if !leader_tr.is_empty() {
                    leader_tr
                } else {
                    event
                        .get("leader_zh")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                let gr = event.get("gold_reserve").and_then(|v| v.as_object()).map(|o| {
                    let mut m = o.clone();
                    if let Some(r) = m.get("reason").and_then(|v| v.as_str()).map(String::from) {
                        m.insert("reason".into(), json!(g.tr_str(Some(&r))));
                    }
                    Value::Object(m)
                });
                let wp = event.get("war_prep").and_then(|v| v.as_object()).map(|o| {
                    let mut m = o.clone();
                    if let Some(n) = m.get("note").and_then(|v| v.as_str()).map(String::from) {
                        m.insert("note".into(), json!(g.tr_str(Some(&n))));
                    }
                    Value::Object(m)
                });
                let prios: Vec<String> = event
                    .get("priorities")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .take(6)
                            .map(|x| g.tr_str(x.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                let inner_mono_raw = event
                    .get("inner_monologue_zh")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| event.get("strategy").and_then(|v| v.as_str()));
                let tr_plan = json!({
                    "headline_zh": g.tr_str(event.get("headline_zh").and_then(|v| v.as_str())),
                    "inner_monologue_zh": g.tr_str(inner_mono_raw),
                    "victory_path": g.tr_str(event.get("victory_path").and_then(|v| v.as_str())),
                    "diplomatic_stance": g.tr_str(event.get("diplomatic_stance").and_then(|v| v.as_str())),
                    "strategy": g.tr_str(event.get("strategy").and_then(|v| v.as_str())),
                    "assessment": g.tr_str(event.get("assessment").and_then(|v| v.as_str())),
                    "research_plan": g.tr_str(event.get("research_plan").and_then(|v| v.as_str())),
                    "civic_plan": g.tr_str(event.get("civic_plan").and_then(|v| v.as_str())),
                    "spending_plan": g.tr_str(event.get("spending_plan").and_then(|v| v.as_str())),
                    "diplomacy_plan": g.tr_str(event.get("diplomacy_plan").and_then(|v| v.as_str())),
                    "priorities": prios,
                    "gold_reserve": gr,
                    "war_prep": wp,
                });
                let mut full_plan = tr_plan.as_object().unwrap().clone();
                let p_turn = event
                    .get("turn")
                    .cloned()
                    .unwrap_or_else(|| g.state.get("turn").cloned().unwrap_or(Value::Null));
                full_plan.insert("turn".into(), p_turn);
                full_plan.insert(
                    "player_id".into(),
                    event.get("player_id").cloned().unwrap_or(Value::Null),
                );
                full_plan.insert("civ_zh".into(), json!(civ_zh));
                full_plan.insert("leader_zh".into(), json!(leader_zh));
                full_plan.insert(
                    "review_after_turns".into(),
                    event
                        .get("review_after_turns")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                let plans = g
                    .state
                    .entry("plans".to_string())
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .unwrap();
                plans.push(Value::Object(full_plan));
                if plans.len() > 100 {
                    let dn = plans.len() - 100;
                    plans.drain(0..dn);
                }
                g.bump_rev();
                return json!({"ok": true, "translated": tr_plan});
            }
            "victory" => {
                let mut v = event
                    .get("victory")
                    .and_then(|x| x.as_object())
                    .cloned()
                    .unwrap_or_default();
                let vt = v
                    .get("victory_type")
                    .and_then(|x| x.as_str())
                    .or_else(|| v.get("victory_name").and_then(|x| x.as_str()));
                let v_zh = g.tr_str(vt);
                v.insert("victory_zh".into(), json!(v_zh));
                let mut winners = Vec::new();
                if let Some(ws) = v.get("winners").and_then(|x| x.as_array()) {
                    for w in ws {
                        if let Some(mut wo) = w.as_object().cloned() {
                            let cz = g.tr_str(wo.get("civilization").and_then(|x| x.as_str()));
                            let lz = g.tr_str(wo.get("leader").and_then(|x| x.as_str()));
                            wo.insert("civ_zh".into(), json!(cz));
                            wo.insert("leader_zh".into(), json!(lz));
                            winners.push(Value::Object(wo));
                        }
                    }
                }
                v.insert("winners".into(), Value::Array(winners));
                let turn_s = v.get("turn").map(|x| x.to_string()).unwrap_or_default();
                let label = if v_zh.is_empty() { "胜利" } else { v_zh.as_str() };
                g.state.insert("victory".into(), Value::Object(v));
                g.state
                    .insert("status_zh".into(), json!(format!("第 {turn_s} 回合 · {label}")));
            }
            "budget_reached" => {
                let msg = event
                    .get("message_zh")
                    .and_then(|v| v.as_str())
                    .unwrap_or("已触发预算软上限，外部 AI 已平滑移交原版 AI 接续。");
                g.state.insert("budget_fallback".into(), json!(msg));
                g.state
                    .insert("status_zh".into(), json!("预算封顶（已交回原版 AI）"));
            }
            "upstream_balance" => {
                let paused = event.get("paused").and_then(|v| v.as_bool()).unwrap_or(true);
                if paused {
                    let prev_paused = g
                        .state
                        .get("upstream_balance")
                        .and_then(|v| v.get("paused"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let want_popup = event.get("popup").and_then(|v| v.as_bool()).unwrap_or(!prev_paused);
                    if want_popup || !prev_paused {
                        g.balance_popup_seq += 1;
                    }
                    let pseq = g.balance_popup_seq;
                    let rseq = g.balance_recovered_seq;
                    let mode = event.get("mode").and_then(|v| v.as_str()).unwrap_or("managed");
                    let default_title = if mode == "byok" {
                        "自带 API 账户余额不足"
                    } else {
                        "云端 AI 余额暂时不足"
                    };
                    let default_msg = if mode == "byok" {
                        "你自带的大模型 API 账户余额不足，当前托管已暂停等待。充值后客户端会自动继续当前托管，无需关闭游戏。"
                    } else {
                        "云端 AI 服务账户余额暂时不足，群主处理中，会尽快处理。当前托管已暂停并会自动重试，充值恢复后将自动继续，无需关闭游戏。"
                    };
                    let title_zh = event
                        .get("title_zh")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_title);
                    let message_zh = event
                        .get("message_zh")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(default_msg);
                    let attempt = event.get("attempt").and_then(|v| v.as_u64()).unwrap_or(1);
                    let retry_in_sec = event.get("retry_in_sec").and_then(|v| v.as_u64()).unwrap_or(0);
                    let retrying = event.get("retrying").and_then(|v| v.as_bool()).unwrap_or(false);
                    let next_retry_at_ms = event
                        .get("next_retry_at_ms")
                        .and_then(|v| v.as_u64())
                        .or_else(|| {
                            if !retrying && retry_in_sec > 0 {
                                Some(now_ms().saturating_add(retry_in_sec * 1000))
                            } else {
                                None
                            }
                        });
                    crate::diag::append_log(&format!(
                        "[upstream_balance] paused attempt={attempt} retry_in={retry_in_sec}s retrying={retrying} mode={mode}"
                    ));
                    g.state.insert("fatal_error".into(), Value::Null);
                    g.state.insert(
                        "upstream_balance".into(),
                        json!({
                            "paused": true,
                            "recovered": false,
                            "popup_seq": pseq,
                            "recovered_seq": rseq,
                            "retrying": retrying,
                            "attempt": attempt,
                            "retry_in_sec": retry_in_sec,
                            "next_retry_at_ms": next_retry_at_ms,
                            "provider": event.get("provider").and_then(|v| v.as_str()).unwrap_or(""),
                            "mode": mode,
                            "title_zh": title_zh,
                            "message_zh": message_zh,
                        }),
                    );
                } else {
                    let was_paused = g
                        .state
                        .get("upstream_balance")
                        .and_then(|v| v.get("paused"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if was_paused || event.get("recovered").and_then(|v| v.as_bool()).unwrap_or(false) {
                        g.balance_recovered_seq += 1;
                    }
                    let pseq = g.balance_popup_seq;
                    let rseq = g.balance_recovered_seq;
                    let msg = event
                        .get("message_zh")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("云端 AI 账户余额已恢复，托管已自动继续！");
                    crate::diag::append_log("[upstream_balance] recovered; resuming takeover");
                    g.state.insert(
                        "upstream_balance".into(),
                        json!({
                            "paused": false,
                            "recovered": true,
                            "popup_seq": pseq,
                            "recovered_seq": rseq,
                            "message_zh": msg,
                        }),
                    );
                }
            }
            "fatal_error" => {
                let etype = event
                    .get("error_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("ServerError");
                let emsg = event.get("message").and_then(|v| v.as_str()).unwrap_or("");
                let full = if emsg.is_empty() {
                    etype.to_string()
                } else {
                    format!("{etype}: {emsg}")
                };
                crate::diag::append_log(&format!("[fatal_error] {full}"));
                g.state
                    .insert("fatal_error".into(), json!(crate::diag::friendly_error(&full)));
                g.state
                    .insert("status_zh".into(), json!("云端异常（已中止）"));
            }
            _ => {}
        }

        g.bump_rev();
        json!({"ok": true})
    }

    pub fn serialized_snapshot(&self) -> (u64, Vec<u8>) {
        let mut g = self.inner.lock().unwrap();
        if g.cached_rev != g.rev || g.cached_json.is_empty() {
            let rev = g.rev;
            g.state.insert("rev".into(), json!(rev));
            g.cached_json = serde_json::to_vec(&Value::Object(g.state.clone())).unwrap();
            g.cached_rev = rev;
        }
        (g.rev, g.cached_json.clone())
    }

    /// Clone one top-level field without serializing the whole state (events, plans, history).
    pub fn field(&self, key: &str) -> Value {
        self.inner.lock().unwrap().state.get(key).cloned().unwrap_or(Value::Null)
    }

    pub fn snapshot(&self) -> Value {
        let (_, raw) = self.serialized_snapshot();
        serde_json::from_slice(&raw).unwrap()
    }
}

pub type ActionHandler = Arc<dyn Fn(&str, Value) -> Result<Value, String> + Send + Sync>;

pub struct SpectatorHttpServer {
    pub port: u16,
    pub csrf_token: String,
    stop: Arc<AtomicBool>,
    server: Arc<Server>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SpectatorHttpServer {
    pub fn start(
        host: &str,
        port: u16,
        state: SpectatorState,
        action_handler: Option<ActionHandler>,
    ) -> Result<Self, String> {
        let server = match Server::http(format!("{host}:{port}")) {
            Ok(s) => s,
            Err(e) => {
                if port == 0 {
                    return Err(format!("Failed binding spectator server: {e}"));
                }
                Server::http(format!("{host}:0"))
                    .map_err(|e2| format!("Failed binding fallback spectator port: {e2}"))?
            }
        };
        let actual_port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or_else(|| "Spectator server missing bound port".to_string())?;
        let csrf_token = random_urlsafe(24);
        let stop = Arc::new(AtomicBool::new(false));
        let server_arc = Arc::new(server);

        let srv_bg = Arc::clone(&server_arc);
        let stop_bg = Arc::clone(&stop);
        let csrf_bg = csrf_token.clone();

        let handle = thread::Builder::new()
            .name("civ6-spectator-http".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match srv_bg.recv_timeout(Duration::from_millis(200)) {
                        Ok(Some(req)) => {
                            let st_c = state.clone();
                            let csrf_c = csrf_bg.clone();
                            let handler_c = action_handler.clone();
                            // Handle each request in a short worker thread so slow actions (launch/update) never block polling
                            thread::spawn(move || {
                                handle_http_request(req, actual_port, &csrf_c, &st_c, handler_c.as_ref());
                            });
                        }
                        Ok(None) => continue,
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed spawning spectator HTTP thread: {e}"))?;

        Ok(Self {
            port: actual_port,
            csrf_token,
            stop,
            server: server_arc,
            thread: Some(handle),
        })
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.server.unblock();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SpectatorHttpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn req_header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn security_headers(csp: Option<&str>) -> Vec<Header> {
    let mut out = vec![
        Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap(),
        Header::from_bytes("X-Frame-Options", "DENY").unwrap(),
        Header::from_bytes("Referrer-Policy", "no-referrer").unwrap(),
        Header::from_bytes(
            "Permissions-Policy",
            "camera=(), microphone=(), geolocation=()",
        )
        .unwrap(),
        Header::from_bytes("Cache-Control", "no-store").unwrap(),
    ];
    if let Some(c) = csp {
        out.push(Header::from_bytes("Content-Security-Policy", c).unwrap());
    }
    out
}

fn respond_json(req: Request, status: u16, body_val: &Value, extra: Vec<Header>) {
    let bytes = serde_json::to_vec(body_val).unwrap();
    let mut resp = Response::from_data(bytes).with_status_code(StatusCode(status));
    resp.add_header(Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap());
    for h in security_headers(None) {
        resp.add_header(h);
    }
    for h in extra {
        resp.add_header(h);
    }
    let _ = req.respond(resp);
}

fn validate_request(req: &Request, port: u16, csrf_token: &str, is_post: bool) -> Option<(u16, &'static str)> {
    let mut allowed_hosts: HashSet<String> = [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
    .into_iter()
    .collect();
    if port == 80 {
        allowed_hosts.insert("127.0.0.1".into());
        allowed_hosts.insert("localhost".into());
        allowed_hosts.insert("[::1]".into());
    }
    let host_hdr = req_header(req, "Host").unwrap_or("").trim().to_ascii_lowercase();
    if !allowed_hosts.contains(&host_hdr) {
        return Some((403, "Invalid Host header"));
    }

    let sfs = req_header(req, "Sec-Fetch-Site")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !sfs.is_empty() && sfs != "same-origin" && sfs != "none" {
        return Some((403, "Cross-site request blocked"));
    }

    let mut allowed_origins: HashSet<String> = [
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        format!("http://[::1]:{port}"),
    ]
    .into_iter()
    .collect();
    if port == 80 {
        allowed_origins.insert("http://127.0.0.1".into());
        allowed_origins.insert("http://localhost".into());
        allowed_origins.insert("http://[::1]".into());
    }
    let origin = req_header(req, "Origin")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !origin.is_empty() {
        if !allowed_origins.contains(&origin) {
            return Some((403, "Invalid Origin header"));
        }
    } else if is_post {
        if let Some(referer) = req_header(req, "Referer").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let ref_origin = Url::parse(referer)
                .ok()
                .map(|u| u.origin().ascii_serialization().to_ascii_lowercase())
                .unwrap_or_default();
            if !allowed_origins.contains(&ref_origin) {
                return Some((403, "Invalid Referer header"));
            }
        }
    }

    if is_post {
        let ctype = req_header(req, "Content-Type")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if ctype != "application/json" {
            return Some((415, "Content-Type must be application/json"));
        }
        let presented = req_header(req, "X-Civ6-CSRF").unwrap_or("").trim();
        if presented.is_empty() || !constant_time_eq(presented.as_bytes(), csrf_token.as_bytes()) {
            return Some((403, "Invalid or missing X-Civ6-CSRF token"));
        }
    }
    None
}

fn handle_http_request(
    mut req: Request,
    port: u16,
    csrf_token: &str,
    state: &SpectatorState,
    action_handler: Option<&ActionHandler>,
) {
    let method = req.method().clone();
    let is_post = method == Method::Post;
    if method != Method::Get && method != Method::Post {
        respond_json(req, 405, &json!({"ok": false, "error": "Method Not Allowed"}), vec![]);
        return;
    }
    if let Some((code, msg)) = validate_request(&req, port, csrf_token, is_post) {
        respond_json(req, code, &json!({"ok": false, "error": msg}), vec![]);
        return;
    }

    let raw_url = req.url().to_string();
    let (path, query) = raw_url.split_once('?').unwrap_or((raw_url.as_str(), ""));

    if !is_post {
        if path == "/" || path == "/index.html" {
            let tpl = match read_asset_bytes("spectator_ui.html") {
                Ok(b) => b,
                Err(e) => {
                    respond_json(req, 500, &json!({"ok": false, "error": e}), vec![]);
                    return;
                }
            };
            let nonce = random_urlsafe(16);
            let html = String::from_utf8_lossy(tpl)
                .replace("__CSP_NONCE__", &nonce)
                .replace("__LOCAL_CSRF__", csrf_token);
            let csp = build_local_csp(&nonce);
            let mut resp = Response::from_string(html).with_status_code(StatusCode(200));
            resp.add_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap());
            for h in security_headers(Some(&csp)) {
                resp.add_header(h);
            }
            let _ = req.respond(resp);
            return;
        }

        if path == "/api/state" {
            let mut since_rev: Option<u64> = None;
            for pair in query.split('&').filter(|p| !p.is_empty()) {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "since_rev" {
                        match v.trim().parse::<i64>() {
                            Ok(n) if n >= 0 => since_rev = Some(n as u64),
                            _ => {
                                respond_json(
                                    req,
                                    400,
                                    &json!({"ok": false, "error": "Invalid since_rev"}),
                                    vec![],
                                );
                                return;
                            }
                        }
                    }
                }
            }
            let (rev, raw_body) = state.serialized_snapshot();
            let etag = format!("\"rev-{rev}\"");
            let inm = req_header(&req, "If-None-Match").unwrap_or("");
            if etag_matches(inm, &etag) || since_rev == Some(rev) {
                let mut resp = Response::empty(StatusCode(304));
                for h in security_headers(None) {
                    resp.add_header(h);
                }
                resp.add_header(Header::from_bytes("ETag", etag.as_str()).unwrap());
                let _ = req.respond(resp);
                return;
            }
            let mut resp = Response::from_data(raw_body).with_status_code(StatusCode(200));
            resp.add_header(
                Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap(),
            );
            for h in security_headers(None) {
                resp.add_header(h);
            }
            resp.add_header(Header::from_bytes("ETag", etag.as_str()).unwrap());
            let _ = req.respond(resp);
            return;
        }

        respond_json(req, 404, &json!({"ok": false, "error": "Not Found"}), vec![]);
        return;
    }

    // POST /api/...
    let Some(handler) = action_handler else {
        respond_json(req, 404, &json!({"ok": false, "error": "Unknown route"}), vec![]);
        return;
    };
    if !path.starts_with("/api/") {
        respond_json(req, 404, &json!({"ok": false, "error": "Unknown route"}), vec![]);
        return;
    }

    let clen = req.body_length().unwrap_or(0);
    if clen > 65536 {
        respond_json(req, 413, &json!({"ok": false, "error": "Payload too large"}), vec![]);
        return;
    }
    let mut buf = Vec::new();
    let mut limited = req.as_reader().take(65537);
    if limited.read_to_end(&mut buf).is_err() {
        respond_json(
            req,
            400,
            &json!({"ok": false, "error": "Incomplete request body"}),
            vec![],
        );
        return;
    }
    if buf.len() > 65536 {
        respond_json(req, 413, &json!({"ok": false, "error": "Payload too large"}), vec![]);
        return;
    }
    let payload: Value = if buf.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&buf) {
            Ok(v) if v.is_object() => v,
            _ => {
                respond_json(
                    req,
                    400,
                    &json!({"ok": false, "error": "Request body must be a JSON object"}),
                    vec![],
                );
                return;
            }
        }
    };

    match handler(path, payload) {
        Ok(res) => respond_json(req, 200, &res, vec![]),
        Err(e) => {
            crate::diag::append_log(&format!("[action error] {path}: {e}"));
            respond_json(
                req,
                400,
                &json!({"ok": false, "error": crate::diag::friendly_error(&e)}),
                vec![],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpStream;

    #[test]
    fn spectator_security_headers_csrf_dns_rebinding_304_and_translation() {
        let mut zm = HashMap::new();
        zm.insert("CIVILIZATION_AUSTRALIA".into(), "澳大利亚".into());
        zm.insert("LEADER_JOHN_CURTIN".into(), "约翰·科廷".into());
        zm.insert("TECH_ROCKETRY".into(), "火箭".into());
        zm.insert("DISTRICT_SPACEPORT".into(), "宇航中心".into());
        zm.insert("VICTORY_TECHNOLOGY".into(), "科技胜利".into());
        let st = SpectatorState::new(Some(zm), false);

        let handler: ActionHandler = Arc::new(|path, body| Ok(json!({"ok": true, "path": path, "echo": body})));
        let mut srv = SpectatorHttpServer::start("127.0.0.1", 0, st.clone(), Some(handler)).unwrap();
        let base = format!("http://127.0.0.1:{}", srv.port);
        let csrf = srv.csrf_token.clone();
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(3)).build();

        // 1. HTML rotating CSP nonce + CSRF meta + headers
        let r1 = agent.get(&format!("{base}/")).call().unwrap();
        let csp1 = r1.header("Content-Security-Policy").unwrap().to_string();
        assert_eq!(r1.header("X-Frame-Options"), Some("DENY"));
        assert_eq!(r1.header("Referrer-Policy"), Some("no-referrer"));
        assert_eq!(r1.header("Cache-Control"), Some("no-store"));
        let h1 = r1.into_string().unwrap();

        let r2 = agent.get(&format!("{base}/")).call().unwrap();
        let csp2 = r2.header("Content-Security-Policy").unwrap().to_string();
        let h2 = r2.into_string().unwrap();
        assert_ne!(csp1, csp2);
        assert!(!h1.contains("__CSP_NONCE__"));
        assert!(!h1.contains("__LOCAL_CSRF__"));
        assert!(h1.contains(&format!("content=\"{csrf}\"")));
        assert_ne!(h1, h2);

        // 2. DNS rebinding rejected (raw TCP with Host: evil.example)
        let mut raw = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
        raw.write_all(
            format!("GET /api/state HTTP/1.1\r\nHost: evil.example:{}\r\nConnection: close\r\n\r\n", srv.port)
                .as_bytes(),
        )
        .unwrap();
        let mut resp_s = String::new();
        raw.read_to_string(&mut resp_s).unwrap();
        assert!(resp_s.starts_with("HTTP/1.1 403"));

        // 3. Cross-site Origin, Sec-Fetch-Site, wrong Content-Type (415), missing/bad CSRF (403)
        assert_eq!(
            agent.get(&format!("{base}/api/state")).set("Origin", "https://evil.example").call().unwrap_err().into_response().unwrap().status(),
            403
        );
        assert_eq!(
            agent.get(&format!("{base}/api/state")).set("Sec-Fetch-Site", "cross-site").call().unwrap_err().into_response().unwrap().status(),
            403
        );
        assert_eq!(
            agent.post(&format!("{base}/api/test")).set("Content-Type", "text/plain").set("X-Civ6-CSRF", &csrf).send_string("{}").unwrap_err().into_response().unwrap().status(),
            415
        );
        assert_eq!(
            agent.post(&format!("{base}/api/test")).set("Content-Type", "application/json").send_string("{}").unwrap_err().into_response().unwrap().status(),
            403
        );

        // 4. ETag & 304 + update_control dedup + invalid since_rev 400
        let s1 = agent.get(&format!("{base}/api/state")).call().unwrap();
        let etag1 = s1.header("ETag").unwrap().to_string();
        let d1: Value = s1.into_json().unwrap();
        let rev1 = d1["rev"].as_u64().unwrap();
        assert_eq!(etag1, format!("\"rev-{rev1}\""));

        // Identical update_control must NOT bump rev
        st.update_control(json!({"game": {"status": "not_running", "turn": null, "game_id": null, "players": []}}));
        let r304 = agent.get(&format!("{base}/api/state")).set("If-None-Match", &etag1).call().unwrap();
        assert_eq!(r304.status(), 304);
        let r304_qs = agent.get(&format!("{base}/api/state?since_rev={rev1}")).call().unwrap();
        assert_eq!(r304_qs.status(), 304);
        assert_eq!(
            agent.get(&format!("{base}/api/state?since_rev=-1")).call().unwrap_err().into_response().unwrap().status(),
            400
        );

        // 5. Push scoreboard, decision_event, plan_update, victory, fatal_error
        st.push(&json!({
            "kind": "scoreboard",
            "turn": 97,
            "players": [
                {"id": 0, "civ": "CIVILIZATION_AUSTRALIA", "is_human": true, "score": 42},
                {"id": 1, "civ": "CIVILIZATION_AUSTRALIA", "leader": "LEADER_JOHN_CURTIN", "is_external_ai": true, "score": 900, "victory_progress": {"science_stage": 1, "dip_vp": 3}}
            ]
        }));
        let res_ev = st.push(&json!({
            "kind": "decision_event",
            "turn": 97,
            "civ": "CIVILIZATION_AUSTRALIA",
            "summary": "解锁 TECH_ROCKETRY 并开工 DISTRICT_SPACEPORT",
            "steps": [{"category": "build", "cat_zh": "城市建设", "detail": "建造 DISTRICT_SPACEPORT", "status": "verified", "status_zh": "已生效"}],
            "latency_ms": 640,
            "actions_executed": 1,
        }));
        assert!(res_ev["translated"]["steps_zh"][0]["detail"].as_str().unwrap().contains("宇航中心"));
        let snap = st.snapshot();
        assert_eq!(snap["players"][0]["role_zh"], "玩家自己");
        assert_eq!(snap["players"][1]["civ_zh"], "澳大利亚");
        assert!(snap["events"][0]["text_zh"].as_str().unwrap().contains("火箭"));
        assert!(!snap["events"][0]["text_zh"].as_str().unwrap().contains("TECH_ROCKETRY"));
        assert_eq!(snap["s1_stats"]["waves"], 1);
        assert!(snap["events"][0]["at_ms"].as_u64().unwrap() > 0);

        st.push(&json!({"kind": "thinking", "player_id": 1, "turn": 97, "phase": "deep_start"}));
        assert!(st.snapshot()["deep_thinking"]["1"]["since_ms"].as_u64().unwrap() > 0);
        st.push(&json!({"kind": "thinking", "player_id": 1, "turn": 97, "phase": "deep_end"}));
        assert!(st.snapshot()["deep_thinking"].get("1").is_none());
        st.push(&json!({"kind": "thinking", "player_id": 2, "turn": 97, "phase": "quick_start"}));
        assert!(st.snapshot()["quick_thinking"]["2"]["since_ms"].as_u64().unwrap() > 0);
        st.push(&json!({"kind": "thinking", "player_id": 2, "turn": 97, "phase": "quick_end"}));
        assert!(st.snapshot()["quick_thinking"].get("2").is_none());
        st.push(&json!({"kind": "thinking", "player_id": 1, "turn": 97, "phase": "deep_start"}));
        st.push(&json!({"kind": "plan_update", "player_id": 1, "turn": 97, "civ": "CIVILIZATION_AUSTRALIA", "headline_zh": "x"}));
        assert!(st.snapshot()["deep_thinking"].get("1").is_none());

        st.push(&json!({"kind": "fatal_error", "error_type": "RuntimeError", "message": "boom"}));
        let snap2 = st.snapshot();
        assert_eq!(snap2["fatal_error"], "RuntimeError: boom");
        assert_eq!(snap2["status_zh"], "云端异常（已中止）");

        // 6. Upstream balance paused (popup once), countdown update (no duplicate popup), and recovery
        st.push(&json!({
            "kind": "upstream_balance",
            "paused": true,
            "popup": true,
            "attempt": 1,
            "retry_in_sec": 15,
            "mode": "managed",
            "status_zh": "余额不足（群主处理中），15 秒后自动重试（第 1 次）...",
        }));
        let b1 = st.snapshot();
        assert_eq!(b1["upstream_balance"]["paused"], json!(true));
        assert_eq!(b1["upstream_balance"]["popup_seq"], json!(1));
        assert!(b1["fatal_error"].is_null());
        assert!(b1["upstream_balance"]["message_zh"].as_str().unwrap().contains("群主处理中"));

        st.push(&json!({
            "kind": "upstream_balance",
            "paused": true,
            "popup": false,
            "attempt": 2,
            "retry_in_sec": 20,
            "mode": "managed",
        }));
        let b2 = st.snapshot();
        assert_eq!(b2["upstream_balance"]["popup_seq"], json!(1));
        assert_eq!(b2["upstream_balance"]["attempt"], json!(2));

        st.push(&json!({
            "kind": "upstream_balance",
            "paused": false,
            "recovered": true,
            "message_zh": "云端 AI 账户余额已恢复，托管已自动继续！",
        }));
        let b3 = st.snapshot();
        assert_eq!(b3["upstream_balance"]["paused"], json!(false));
        assert_eq!(b3["upstream_balance"]["recovered"], json!(true));
        assert_eq!(b3["upstream_balance"]["recovered_seq"], json!(1));

        srv.shutdown();
    }

    #[test]
    fn high_difficulty_and_observer_no_ai_bonus_propagation() {
        assert!(!is_high_difficulty(None));
        assert!(!is_high_difficulty(Some("")));
        assert!(!is_high_difficulty(Some("UNKNOWN")));
        assert!(!is_high_difficulty(Some("DIFFICULTY_SETTLER")));
        assert!(!is_high_difficulty(Some("DIFFICULTY_CHIEFTAIN")));
        assert!(!is_high_difficulty(Some("DIFFICULTY_WARLORD")));
        assert!(!is_high_difficulty(Some("DIFFICULTY_PRINCE")));
        assert!(is_high_difficulty(Some("DIFFICULTY_KING")));
        assert!(is_high_difficulty(Some("DIFFICULTY_EMPEROR")));
        assert!(is_high_difficulty(Some("DIFFICULTY_IMMORTAL")));
        assert!(is_high_difficulty(Some("DIFFICULTY_DEITY")));
        assert!(is_high_difficulty(Some(" difficulty_deity ")));

        let st = SpectatorState::new(Some(HashMap::new()), false);

        // Deity lobby: seat 0 is original human -> no_ai_bonus = true; seat 1 -> false.
        st.update_control(json!({
            "game": {
                "status": "ingame_ready",
                "turn": 1,
                "game_id": "deity-obs-1",
                "difficulty": "DIFFICULTY_DEITY",
                "origin_human_id": 0,
                "players": [
                    {"id": 0, "human": true, "alive": true, "civ": "CIVILIZATION_INDONESIA"},
                    {"id": 1, "human": false, "alive": true, "civ": "CIVILIZATION_CHINA"},
                ],
            }
        }));
        let snap1 = st.snapshot();
        assert_eq!(snap1["difficulty"], json!("DIFFICULTY_DEITY"));
        assert_eq!(snap1["origin_human_id"], json!(0));
        assert_eq!(snap1["game"]["players"][0]["no_ai_bonus"], json!(true));
        assert_eq!(snap1["game"]["players"][1]["no_ai_bonus"], json!(false));

        // After reset_session_view + observer mode (is_human flipped to false), scoreboard keeps no_ai_bonus on seat 0.
        st.reset_session_view("看海运行中");
        st.push(&json!({
            "kind": "scoreboard",
            "turn": 25,
            "players": [
                {"id": 0, "civ": "CIVILIZATION_INDONESIA", "is_human": false, "is_external_ai": false, "score": 80},
                {"id": 1, "civ": "CIVILIZATION_CHINA", "is_human": false, "is_external_ai": true, "score": 210},
            ]
        }));
        let snap2 = st.snapshot();
        assert_eq!(snap2["players"][0]["no_ai_bonus"], json!(true));
        assert_eq!(snap2["players"][0]["role_zh"], json!("原版 AI"));
        assert_eq!(snap2["players"][1]["no_ai_bonus"], json!(false));
        assert_eq!(snap2["players"][1]["role_zh"], json!("外部 AI"));

        // Prince difficulty: all seats are fair -> no_ai_bonus = false everywhere.
        st.update_control(json!({
            "game": {
                "status": "ingame_ready",
                "turn": 1,
                "game_id": "prince-obs-1",
                "difficulty": "DIFFICULTY_PRINCE",
                "origin_human_id": 0,
                "players": [
                    {"id": 0, "human": true, "alive": true},
                    {"id": 1, "human": false, "alive": true},
                ],
            }
        }));
        st.push(&json!({
            "kind": "scoreboard",
            "turn": 10,
            "players": [
                {"id": 0, "is_human": false, "is_external_ai": true, "score": 90},
                {"id": 1, "is_human": false, "is_external_ai": false, "score": 92},
            ]
        }));
        let snap3 = st.snapshot();
        assert_eq!(snap3["game"]["players"][0]["no_ai_bonus"], json!(false));
        assert_eq!(snap3["players"][0]["no_ai_bonus"], json!(false));
        assert_eq!(snap3["players"][1]["no_ai_bonus"], json!(false));
    }
}
