//! Persistent local settings stored in `%LOCALAPPDATA%\h2o-civ6-ai\settings.json`.
//!
//! Uses Windows DPAPI (`CryptProtectData`/`CryptUnprotectData`) with the EXACT same
//! prefix (`dpapi:`) and entropy (`h2o-civ6-ai-client-dpapi-v1`) as the Python client,
//! so existing users' saved invite tokens migrate seamlessly without re-entering.

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use crate::DEFAULT_SERVER_URL;

pub const DPAPI_PREFIX: &str = "dpapi:";
pub const DPAPI_ENTROPY: &[u8] = b"h2o-civ6-ai-client-dpapi-v1";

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

impl Default for ClientSettings {
    fn default() -> Self {
        Self {
            server_url: default_server_url(),
            token: String::new(),
            remember_token: true,
            map_mode: default_map_mode(),
        }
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
    let map_mode = if matches!(cfg.map_mode.as_str(), "fog" | "live" | "terrain" | "none") {
        cfg.map_mode.clone()
    } else {
        "fog".to_string()
    };
    let disk_token = if cfg.remember_token && !cfg.token.trim().is_empty() {
        dpapi_protect(cfg.token.trim())?
    } else {
        String::new()
    };

    let payload = serde_json::json!({
        "server_url": server_url,
        "token": disk_token,
        "remember_token": cfg.remember_token,
        "map_mode": map_mode,
    });
    let text = serde_json::to_string_pretty(&payload).map_err(|e| format!("serialize failed: {e}"))?;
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
}
