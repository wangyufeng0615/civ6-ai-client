//! In-memory AES-256-GCM protected asset vault.
//!
//! All 15 runtime assets (`hooks/*.js`, `hooks/profiles/*.json`, `lua_ops/*.lua`,
//! `spectator_ui.html`) are compacted, zlib-compressed, and AES-256-GCM sealed at
//! compile time by `build.rs`. Zero plaintext hooks or Lua scripts ever touch disk.

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use flate2::read::ZlibDecoder;
use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;

pub const VAULT_AAD: &[u8] = b"h2o-civ6-ai-vault-v1";

mod vault_data {
    include!(concat!(env!("OUT_DIR"), "/vault_data.rs"));
}

pub mod app_icon {
    include!(concat!(env!("OUT_DIR"), "/app_icon_rgba.rs"));
}

static DECRYPTED_ASSETS: OnceLock<HashMap<String, Vec<u8>>> = OnceLock::new();

pub fn normalize_rel(rel_path: &str) -> Result<String, String> {
    let norm = rel_path.replace('\\', "/");
    let norm = norm.trim_start_matches('/').to_string();
    if norm.is_empty() || norm.split('/').any(|seg| seg == "..") {
        return Err(format!("Invalid asset path: {rel_path:?}"));
    }
    Ok(norm)
}

pub fn unpack_vault_bytes(
    k1: &[u8],
    k2: &[u8],
    m1: &[u8],
    m2: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<HashMap<String, Vec<u8>>, String> {
    if k1.len() + k2.len() != 32 || m1.len() + m2.len() != 32 || nonce.len() != 12 {
        return Err("Invalid vault key/nonce dimensions".to_string());
    }
    let mut key = [0u8; 32];
    for i in 0..16 {
        key[i] = k1[i] ^ m1[i];
        key[16 + i] = k2[i] ^ m2[i];
    }
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| format!("AES init failed: {e}"))?;
    let compressed = cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: VAULT_AAD,
            },
        )
        .map_err(|_| "AES-GCM authentication failed (tampered vault)".to_string())?;

    let mut dec = ZlibDecoder::new(compressed.as_slice());
    let mut raw = Vec::new();
    dec.read_to_end(&mut raw)
        .map_err(|e| format!("Zlib decompression failed: {e}"))?;
    if raw.len() < 4 {
        return Err("Corrupt protected asset payload".to_string());
    }
    let count = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    let mut pos = 4usize;
    let mut out = HashMap::with_capacity(count);
    for _ in 0..count {
        if pos + 2 > raw.len() {
            return Err("Truncated asset name length".to_string());
        }
        let nlen = u16::from_be_bytes([raw[pos], raw[pos + 1]]) as usize;
        pos += 2;
        if pos + nlen + 4 > raw.len() {
            return Err("Truncated asset entry".to_string());
        }
        let name = String::from_utf8(raw[pos..pos + nlen].to_vec())
            .map_err(|e| format!("Invalid UTF-8 asset name: {e}"))?;
        pos += nlen;
        let dlen = u32::from_be_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        pos += 4;
        if pos + dlen > raw.len() {
            return Err("Truncated asset payload".to_string());
        }
        out.insert(name, raw[pos..pos + dlen].to_vec());
        pos += dlen;
    }
    if pos != raw.len() {
        return Err("Trailing bytes in protected asset payload".to_string());
    }
    Ok(out)
}

fn load_map() -> &'static HashMap<String, Vec<u8>> {
    DECRYPTED_ASSETS.get_or_init(|| {
        unpack_vault_bytes(
            &vault_data::VAULT_A,
            &vault_data::VAULT_B,
            &vault_data::VAULT_C,
            &vault_data::VAULT_D,
            &vault_data::VAULT_N,
            vault_data::VAULT_P,
        )
        .expect("Failed to decrypt built-in protected asset vault")
    })
}

pub fn read_asset_bytes(rel_path: &str) -> Result<&'static [u8], String> {
    let norm = normalize_rel(rel_path)?;
    // A verified probe pack (see `asset_pack`) may replace read-only probes and build profiles.
    if let Some(bytes) = crate::asset_pack::overlay_bytes(&norm) {
        return Ok(bytes);
    }
    load_map()
        .get(&norm)
        .map(|v| v.as_slice())
        .ok_or_else(|| format!("Missing protected asset: {norm}"))
}

pub fn read_asset_text(rel_path: &str) -> Result<&'static str, String> {
    let bytes = read_asset_bytes(rel_path)?;
    std::str::from_utf8(bytes).map_err(|e| format!("Asset {rel_path} not UTF-8: {e}"))
}

pub fn list_asset_names() -> Vec<String> {
    let mut keys: Vec<String> = load_map().keys().cloned().collect();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_decrypts_all_15_assets_and_detects_tampering() {
        let names = list_asset_names();
        assert!(names.len() >= 15, "expected >=15 assets, got {}", names.len());
        assert!(read_asset_text("spectator_ui.html").unwrap().contains("<!doctype html>"));
        assert!(read_asset_text("hooks/native_control.js").unwrap().contains("rpc.exports"));
        assert!(read_asset_text("lua_ops/serialization.lua").unwrap().contains("CivAIEncode"));
        assert!(read_asset_text("hooks/profiles/steam-26595377.json").unwrap().contains("steam-26595377"));
        assert!(read_asset_text("hooks/profiles/steam-26407122.json").unwrap().contains("steam-26407122"));

        // Tampered ciphertext must fail AES-GCM tag verification
        let mut tampered = vault_data::VAULT_P.to_vec();
        tampered[0] ^= 0xFF;
        let err = unpack_vault_bytes(
            &vault_data::VAULT_A,
            &vault_data::VAULT_B,
            &vault_data::VAULT_C,
            &vault_data::VAULT_D,
            &vault_data::VAULT_N,
            &tampered,
        );
        assert!(err.is_err());

        // Traversal path rejected
        assert!(read_asset_bytes("../secret.txt").is_err());
    }
}
