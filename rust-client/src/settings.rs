//! Persistent local settings stored in `%LOCALAPPDATA%\h2o-civ6-ai\settings.json`.
//!
//! Uses Windows DPAPI (`CryptProtectData`/`CryptUnprotectData`) with the EXACT same
//! prefix (`dpapi:`) and entropy (`h2o-civ6-ai-client-dpapi-v1`) as the Python client,
//! so existing users' saved invite tokens migrate seamlessly without re-entering.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use crate::DEFAULT_SERVER_URL;

pub const DPAPI_PREFIX: &str = "dpapi:";
pub const DPAPI_ENTROPY: &[u8] = b"h2o-civ6-ai-client-dpapi-v1";
pub const MAX_SAVED_MATCHES: usize = 32;

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn normalize_scenario(raw: &str) -> String {
    match raw.trim() {
        "tower_defense_t25" => "tower_defense_t25".to_string(),
        "tower_defense_now" => "tower_defense_now".to_string(),
        "tower_defense" => "tower_defense_t25".to_string(),
        "observer" | "autoplay" | "watch" | "spectate" => "observer".to_string(),
        _ => "standard".to_string(),
    }
}

pub fn normalize_route(raw: &str) -> String {
    match raw.trim() {
        "auto" | "free" | "science" | "culture" | "religion" | "domination" | "diplomatic" => {
            raw.trim().to_string()
        }
        _ => "auto".to_string(),
    }
}

pub fn normalize_map_mode(raw: &str) -> String {
    match raw.trim() {
        "fog" | "live" | "terrain" | "none" => raw.trim().to_string(),
        _ => "fog".to_string(),
    }
}

pub fn sanitize_player_ids(ids: &[i64]) -> Vec<i64> {
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if id >= 0 && id < 62 && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedMatchPrefs {
    #[serde(default)]
    pub players: Vec<i64>,
    #[serde(default = "default_scenario")]
    pub scenario: String,
    #[serde(default = "default_route")]
    pub route: String,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingResume {
    pub game_id: String,
    #[serde(default)]
    pub players: Vec<i64>,
    #[serde(default = "default_scenario")]
    pub scenario: String,
    #[serde(default = "default_route")]
    pub route: String,
    #[serde(default = "default_map_mode")]
    pub map_mode: String,
    #[serde(default)]
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingLobbySelection {
    pub lobby_fingerprint: String,
    #[serde(default)]
    pub players: Vec<i64>,
    #[serde(default = "default_scenario")]
    pub scenario: String,
    #[serde(default = "default_route")]
    pub route: String,
    #[serde(default)]
    pub expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientSettings {
    #[serde(default = "default_server_url")]
    pub server_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_remember_token")]
    pub remember_token: bool,
    #[serde(default = "default_map_mode")]
    pub map_mode: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub saved_matches: HashMap<String, SavedMatchPrefs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_resume: Option<PendingResume>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_lobby: Option<PendingLobbySelection>,
}

fn default_server_url() -> String {
    DEFAULT_SERVER_URL.to_string()
}

fn default_remember_token() -> bool {
    true
}

fn default_map_mode() -> String {
    "fog".to_string()
}

fn default_scenario() -> String {
    "standard".to_string()
}

fn default_route() -> String {
    "auto".to_string()
}

impl Default for ClientSettings {
    fn default() -> Self {
        Self {
            server_url: default_server_url(),
            token: String::new(),
            remember_token: true,
            map_mode: default_map_mode(),
            saved_matches: HashMap::new(),
            pending_resume: None,
            pending_lobby: None,
        }
    }
}

pub fn prune_saved_matches(map: &mut HashMap<String, SavedMatchPrefs>) {
    if map.len() <= MAX_SAVED_MATCHES {
        return;
    }
    let mut keys: Vec<(String, u64)> = map
        .iter()
        .map(|(k, v)| (k.clone(), v.updated_at))
        .collect();
    keys.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (old_k, _) in keys.into_iter().skip(MAX_SAVED_MATCHES) {
        map.remove(&old_k);
    }
}

pub fn settings_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("h2o-civ6-ai");
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.trim().is_empty() {
            return PathBuf::from(profile).join(".h2o-civ6-ai");
        }
    }
    PathBuf::from(".h2o-civ6-ai")
}

pub fn settings_path() -> PathBuf {
    settings_dir().join("settings.json")
}

pub fn dpapi_protect(plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    let mut raw = plaintext.as_bytes().to_vec();
    let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            ptr::null(),
            &entropy_blob,
            ptr::null_mut(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err("Win32 CryptProtectData failed".to_string());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let encoded = format!("{DPAPI_PREFIX}{}", B64.encode(slice));
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    Ok(encoded)
}

pub fn dpapi_unprotect(stored: &str) -> Result<String, String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    let Some(b64) = stored.strip_prefix(DPAPI_PREFIX) else {
        return Ok(stored.to_string());
    };
    let mut raw = B64
        .decode(b64.as_bytes())
        .map_err(|e| format!("Invalid DPAPI base64: {e}"))?;
    let mut entropy_bytes = DPAPI_ENTROPY.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_mut_ptr(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            ptr::null_mut(),
            &entropy_blob,
            ptr::null_mut(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err("Win32 CryptUnprotectData failed".to_string());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let plain = String::from_utf8(slice.to_vec()).map_err(|e| format!("DPAPI UTF-8 error: {e}"))?;
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    Ok(plain)
}

pub fn load_settings(path: Option<&Path>) -> ClientSettings {
    let target = path.map(PathBuf::from).unwrap_or_else(settings_path);
    let mut cfg = ClientSettings::default();
    if !target.is_file() {
        return cfg;
    }
    let raw = match fs::read_to_string(&target) {
        Ok(s) => s,
        Err(_) => return cfg,
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return cfg,
    };
    let Some(obj) = parsed.as_object() else {
        return cfg;
    };

    if let Some(s) = obj.get("server_url").and_then(|v| v.as_str()) {
        let trimmed = s.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            cfg.server_url = trimmed.to_string();
        }
    }
    if let Some(b) = obj.get("remember_token").and_then(|v| v.as_bool()) {
        cfg.remember_token = b;
    }
    if let Some(m) = obj.get("map_mode").and_then(|v| v.as_str()) {
        if matches!(m, "fog" | "live" | "terrain" | "none") {
            cfg.map_mode = m.to_string();
        }
    }

    let stored_tok = obj
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut needs_migration = false;
    if stored_tok.starts_with(DPAPI_PREFIX) {
        match dpapi_unprotect(&stored_tok) {
            Ok(plain) => cfg.token = plain,
            Err(_) => cfg.token = String::new(),
        }
    } else if !stored_tok.is_empty() {
        cfg.token = stored_tok;
        needs_migration = cfg.remember_token;
    }

    if let Some(matches_val) = obj.get("saved_matches") {
        if let Ok(raw_map) = serde_json::from_value::<HashMap<String, SavedMatchPrefs>>(matches_val.clone()) {
            for (gid, mut pref) in raw_map {
                let key = gid.trim().to_string();
                pref.players = sanitize_player_ids(&pref.players);
                if key.is_empty() || pref.players.is_empty() {
                    continue;
                }
                pref.scenario = normalize_scenario(&pref.scenario);
                pref.route = normalize_route(&pref.route);
                cfg.saved_matches.insert(key, pref);
            }
            prune_saved_matches(&mut cfg.saved_matches);
        }
    }

    let now = now_unix_secs();
    if let Some(pr_val) = obj.get("pending_resume") {
        if let Ok(mut pr) = serde_json::from_value::<PendingResume>(pr_val.clone()) {
            pr.game_id = pr.game_id.trim().to_string();
            pr.players = sanitize_player_ids(&pr.players);
            pr.scenario = normalize_scenario(&pr.scenario);
            pr.route = normalize_route(&pr.route);
            pr.map_mode = normalize_map_mode(&pr.map_mode);
            if !pr.game_id.is_empty() && !pr.players.is_empty() && pr.expires_at >= now {
                cfg.pending_resume = Some(pr);
            }
        }
    }

    if let Some(pl_val) = obj.get("pending_lobby") {
        if let Ok(mut pl) = serde_json::from_value::<PendingLobbySelection>(pl_val.clone()) {
            pl.lobby_fingerprint = pl.lobby_fingerprint.trim().to_string();
            pl.players = sanitize_player_ids(&pl.players);
            pl.scenario = normalize_scenario(&pl.scenario);
            pl.route = normalize_route(&pl.route);
            if !pl.lobby_fingerprint.is_empty() && !pl.players.is_empty() && pl.expires_at >= now {
                cfg.pending_lobby = Some(pl);
            }
        }
    }

    if needs_migration {
        let _ = save_settings(&cfg, Some(&target));
    }
    cfg
}

pub fn save_settings(cfg: &ClientSettings, path: Option<&Path>) -> Result<PathBuf, String> {
    let target = path.map(PathBuf::from).unwrap_or_else(settings_path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create settings dir failed: {e}"))?;
    }
    let mut server_url = cfg.server_url.trim().trim_end_matches('/').to_string();
    if server_url.is_empty() {
        server_url = DEFAULT_SERVER_URL.to_string();
    }
    let map_mode = normalize_map_mode(&cfg.map_mode);
    let disk_token = if cfg.remember_token && !cfg.token.trim().is_empty() {
        dpapi_protect(cfg.token.trim())?
    } else {
        String::new()
    };

    let mut clean_matches: HashMap<String, SavedMatchPrefs> = HashMap::new();
    for (gid, pref) in &cfg.saved_matches {
        let key = gid.trim().to_string();
        let players = sanitize_player_ids(&pref.players);
        if key.is_empty() || players.is_empty() {
            continue;
        }
        clean_matches.insert(
            key,
            SavedMatchPrefs {
                players,
                scenario: normalize_scenario(&pref.scenario),
                route: normalize_route(&pref.route),
                updated_at: pref.updated_at,
            },
        );
    }
    prune_saved_matches(&mut clean_matches);

    let mut payload = serde_json::Map::new();
    payload.insert("server_url".into(), serde_json::json!(server_url));
    payload.insert("token".into(), serde_json::json!(disk_token));
    payload.insert("remember_token".into(), serde_json::json!(cfg.remember_token));
    payload.insert("map_mode".into(), serde_json::json!(map_mode));
    if !clean_matches.is_empty() {
        payload.insert("saved_matches".into(), serde_json::json!(clean_matches));
    }
    if let Some(pr) = &cfg.pending_resume {
        let players = sanitize_player_ids(&pr.players);
        if !pr.game_id.trim().is_empty() && !players.is_empty() {
            payload.insert(
                "pending_resume".into(),
                serde_json::json!(PendingResume {
                    game_id: pr.game_id.trim().to_string(),
                    players,
                    scenario: normalize_scenario(&pr.scenario),
                    route: normalize_route(&pr.route),
                    map_mode: normalize_map_mode(&pr.map_mode),
                    expires_at: pr.expires_at,
                }),
            );
        }
    }
    if let Some(pl) = &cfg.pending_lobby {
        let players = sanitize_player_ids(&pl.players);
        if !pl.lobby_fingerprint.trim().is_empty() && !players.is_empty() {
            payload.insert(
                "pending_lobby".into(),
                serde_json::json!(PendingLobbySelection {
                    lobby_fingerprint: pl.lobby_fingerprint.trim().to_string(),
                    players,
                    scenario: normalize_scenario(&pl.scenario),
                    route: normalize_route(&pl.route),
                    expires_at: pl.expires_at,
                }),
            );
        }
    }

    let text = serde_json::to_string_pretty(&serde_json::Value::Object(payload))
        .map_err(|e| format!("serialize failed: {e}"))?;
    let tmp = target.with_extension("json.tmp");
    fs::write(&tmp, text.as_bytes()).map_err(|e| format!("write settings tmp failed: {e}"))?;
    // On Windows fs::rename replaces existing only via MoveFileEx or remove+rename; try rename then fallback remove+rename
    if fs::rename(&tmp, &target).is_err() {
        let _ = fs::remove_file(&target);
        fs::rename(&tmp, &target).map_err(|e| format!("atomic rename settings failed: {e}"))?;
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_and_legacy_plaintext_migration() {
        let dir = std::env::temp_dir().join(format!("civ6_settings_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");

        let cfg = ClientSettings {
            server_url: "https://example.org/".into(),
            token: "civ6_my_secret_invite".into(),
            remember_token: true,
            map_mode: "live".into(),
            ..ClientSettings::default()
        };
        save_settings(&cfg, Some(&p)).unwrap();
        let disk = fs::read_to_string(&p).unwrap();
        assert!(!disk.contains("civ6_my_secret_invite"), "plaintext token must not appear on disk");
        assert!(disk.contains("dpapi:"), "token must be DPAPI encrypted");

        let loaded = load_settings(Some(&p));
        assert_eq!(loaded.token, "civ6_my_secret_invite");
        assert_eq!(loaded.server_url, "https://example.org");
        assert_eq!(loaded.map_mode, "live");

        // Legacy plaintext migration
        fs::write(
            &p,
            r#"{"server_url":"https://example.org","token":"civ6_legacy_plain","remember_token":true}"#,
        )
        .unwrap();
        let migrated = load_settings(Some(&p));
        assert_eq!(migrated.token, "civ6_legacy_plain");
        let after = fs::read_to_string(&p).unwrap();
        assert!(!after.contains("civ6_legacy_plain"));
        assert!(after.contains("dpapi:"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn match_prefs_pending_resume_roundtrip_and_expiry() {
        let dir = std::env::temp_dir().join(format!("civ6_prefs_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");

        let now = now_unix_secs();
        let mut cfg = ClientSettings {
            server_url: "https://example.org".into(),
            token: "civ6_tok".into(),
            remember_token: true,
            map_mode: "fog".into(),
            ..ClientSettings::default()
        };
        for i in 0..(MAX_SAVED_MATCHES + 4) {
            cfg.saved_matches.insert(
                format!("CivAI_match_{i}"),
                SavedMatchPrefs {
                    players: vec![1, 3, 1, 99],
                    scenario: "tower_defense_t25".into(),
                    route: "science".into(),
                    updated_at: 1000 + i as u64,
                },
            );
        }
        cfg.pending_resume = Some(PendingResume {
            game_id: "CivAI_match_35".into(),
            players: vec![2, 4],
            scenario: "standard".into(),
            route: "culture".into(),
            map_mode: "fog".into(),
            expires_at: now + 180,
        });
        cfg.pending_lobby = Some(PendingLobbySelection {
            lobby_fingerprint: "1:CIVILIZATION_GREECE,2:CIVILIZATION_KOREA".into(),
            players: vec![2],
            scenario: "standard".into(),
            route: "free".into(),
            expires_at: now.saturating_sub(10), // already expired
        });

        save_settings(&cfg, Some(&p)).unwrap();
        let loaded = load_settings(Some(&p));
        assert_eq!(loaded.saved_matches.len(), MAX_SAVED_MATCHES);
        assert!(!loaded.saved_matches.contains_key("CivAI_match_0"));
        let latest = loaded.saved_matches.get("CivAI_match_35").unwrap();
        assert_eq!(latest.players, vec![1, 3]);
        assert_eq!(latest.scenario, "tower_defense_t25");
        assert_eq!(latest.route, "science");

        let pr = loaded.pending_resume.as_ref().unwrap();
        assert_eq!(pr.game_id, "CivAI_match_35");
        assert_eq!(pr.players, vec![2, 4]);
        assert_eq!(pr.route, "culture");
        assert!(loaded.pending_lobby.is_none(), "expired pending_lobby must be dropped on load");

        let _ = fs::remove_dir_all(&dir);
    }
}
