//! Signed read-only probe pack: lets the server ship new snapshot Lua probes and Civ 6 build
//! profiles without a client release.
//!
//! Trust model: a pack is accepted only when it carries a valid Ed25519 signature from the same
//! offline release key that signs client updates, so it can never grant the server more power
//! than the auto-updater already has. On top of that:
//! - only read-only probes (`lua_ops/*.lua` except the shared `serialization.lua`) and build
//!   profiles (`hooks/profiles/*.json`) can be replaced; executors, guards, the RPC firewall and
//!   hook JS stay compiled into the exe;
//! - a pack names the exact client version range it was built against, so a newer exe never runs
//!   older probes than its own built-in ones;
//! - `pack_version` only moves forward (rollback is refused, also across restarts);
//! - the cached copy is DPAPI-protected like the invite code, and any failure falls back to the
//!   built-in vault.

use crate::native_hooks::{is_safe_profile, STEAM_BUILDS};
use crate::settings::{dpapi_protect, dpapi_unprotect, settings_dir};
use crate::updater::{verify_ed25519_json, version_lt};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

pub const PACK_KIND: &str = "civ6-probe-pack";
const MAX_PACK_FILES: usize = 64;
const MAX_PACK_TEXT_BYTES: usize = 4 * 1024 * 1024;
const CACHE_FILE: &str = "probe_pack.bin";
const FLOOR_FILE: &str = "probe_pack.floor";
/// Shared by executors, so it must only ever change together with the exe.
const NEVER_PACKED: &[&str] = &["lua_ops/serialization.lua"];

#[derive(Debug, Clone)]
pub struct VerifiedPack {
    pub pack_version: u64,
    pub current_steam_build: Option<String>,
    pub files: BTreeMap<String, String>,
}

struct Active {
    pack_version: u64,
    current_steam_build: Option<&'static str>,
    files: HashMap<String, &'static [u8]>,
}

static ACTIVE: RwLock<Option<Active>> = RwLock::new(None);
static STATE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Where the cached pack and rollback floor live; defaults to the settings directory.
pub fn set_state_dir(dir: PathBuf) {
    let _ = STATE_DIR.set(dir);
}

pub fn state_dir() -> PathBuf {
    STATE_DIR.get().cloned().unwrap_or_else(settings_dir)
}

fn safe_stem(name: &str, ext: &str) -> bool {
    name.strip_suffix(ext).is_some_and(|stem| {
        !stem.is_empty()
            && stem.len() <= 64
            && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

pub fn is_packable(path: &str) -> bool {
    if NEVER_PACKED.contains(&path) {
        return false;
    }
    path.strip_prefix("lua_ops/").is_some_and(|n| safe_stem(n, ".lua"))
        || path.strip_prefix("hooks/profiles/").is_some_and(|n| safe_stem(n, ".json"))
}

fn is_build_id(s: &str) -> bool {
    s.strip_prefix("steam-")
        .is_some_and(|d| !d.is_empty() && d.len() <= 16 && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Full validation: signature, version range, file allowlist, per-file sha256 and profile shape.
pub fn verify_pack(pack: &Value, client_version: &str, public_key_b64: &str) -> Result<VerifiedPack, String> {
    let obj = pack.as_object().ok_or("Probe pack must be a JSON object")?;
    if obj.get("kind").and_then(|v| v.as_str()) != Some(PACK_KIND) {
        return Err("Not a probe pack".to_string());
    }
    let pack_version = obj
        .get("pack_version")
        .and_then(|v| v.as_u64())
        .filter(|v| *v > 0)
        .ok_or("Probe pack missing pack_version")?;
    let min_cv = obj.get("min_client_version").and_then(|v| v.as_str()).ok_or("Probe pack missing min_client_version")?;
    let max_cv = obj.get("max_client_version").and_then(|v| v.as_str()).ok_or("Probe pack missing max_client_version")?;
    verify_ed25519_json(pack, public_key_b64, "Probe pack")?;
    if version_lt(client_version, min_cv) || version_lt(max_cv, client_version) {
        return Err(format!(
            "Probe pack v{pack_version} targets clients {min_cv}..={max_cv}, not {client_version}"
        ));
    }

    let files_obj = obj
        .get("files")
        .and_then(|v| v.as_object())
        .filter(|m| !m.is_empty() && m.len() <= MAX_PACK_FILES)
        .ok_or("Probe pack files must be a non-empty object")?;
    let mut files = BTreeMap::new();
    let mut total = 0usize;
    for (path, entry) in files_obj {
        if !is_packable(path) {
            return Err(format!("Probe pack may not replace {path:?}"));
        }
        let text = entry.get("text").and_then(|v| v.as_str()).ok_or_else(|| format!("{path}: missing text"))?;
        let want = entry.get("sha256").and_then(|v| v.as_str()).ok_or_else(|| format!("{path}: missing sha256"))?;
        if hex::encode(Sha256::digest(text.as_bytes())) != want.to_ascii_lowercase() {
            return Err(format!("{path}: sha256 mismatch"));
        }
        total += text.len();
        if total > MAX_PACK_TEXT_BYTES {
            return Err("Probe pack too large".to_string());
        }
        if let Some(name) = path.strip_prefix("hooks/profiles/") {
            let prof: Value = serde_json::from_str(text).map_err(|e| format!("{path}: invalid JSON: {e}"))?;
            let build = name.trim_end_matches(".json");
            if !is_build_id(build) || prof.get("id").and_then(|v| v.as_str()) != Some(build) || !is_safe_profile(&prof) {
                return Err(format!("{path}: invalid build profile"));
            }
        }
        files.insert(path.clone(), text.to_string());
    }

    let current_steam_build = match obj.get("current_steam_build") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let b = v.as_str().filter(|s| is_build_id(s)).ok_or("Invalid current_steam_build")?;
            let in_pack = files.contains_key(&format!("hooks/profiles/{b}.json"));
            if !in_pack && !STEAM_BUILDS.contains(&b) {
                return Err(format!("current_steam_build {b} has no profile"));
            }
            Some(b.to_string())
        }
    };
    Ok(VerifiedPack { pack_version, current_steam_build, files })
}

fn activate(v: &VerifiedPack) {
    // Leaked on purpose: assets are handed out as `&'static`, and a process only ever sees a
    // handful of packs (each one strictly newer than the last).
    let files = v
        .files
        .iter()
        .map(|(k, t)| (k.clone(), &*Box::leak(t.clone().into_bytes().into_boxed_slice())))
        .collect();
    let current_steam_build = v.current_steam_build.as_ref().map(|s| &*Box::leak(s.clone().into_boxed_str()));
    *ACTIVE.write().unwrap() = Some(Active { pack_version: v.pack_version, current_steam_build, files });
}

pub fn overlay_bytes(path: &str) -> Option<&'static [u8]> {
    ACTIVE.read().unwrap().as_ref().and_then(|a| a.files.get(path).copied())
}

/// 0 when only the built-in probes are in use.
pub fn active_version() -> u64 {
    ACTIVE.read().unwrap().as_ref().map(|a| a.pack_version).unwrap_or(0)
}

pub fn current_build_override() -> Option<&'static str> {
    ACTIVE.read().unwrap().as_ref().and_then(|a| a.current_steam_build)
}

pub fn has_profile(build: &str) -> bool {
    overlay_bytes(&format!("hooks/profiles/{build}.json")).is_some()
}

fn read_floor(dir: &Path) -> u64 {
    fs::read_to_string(dir.join(FLOOR_FILE))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

#[derive(Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed(u64),
    Unchanged(u64),
}

/// Verify, enforce the rollback floor, persist and activate a pack fetched from the server.
pub fn install(pack: &Value, client_version: &str, public_key_b64: &str, dir: &Path) -> Result<InstallOutcome, String> {
    let v = verify_pack(pack, client_version, public_key_b64)?;
    let active = active_version();
    let floor = read_floor(dir).max(active);
    if v.pack_version < floor {
        return Err(format!("Refusing probe pack rollback: v{} < v{floor}", v.pack_version));
    }
    if v.pack_version == active {
        return Ok(InstallOutcome::Unchanged(active));
    }
    if let Err(e) = persist(dir, pack, v.pack_version) {
        // Still use it for this run; the next start simply falls back to the built-in vault.
        crate::diag::append_log(&format!("[probe pack] cache write failed: {e}"));
    }
    activate(&v);
    Ok(InstallOutcome::Installed(v.pack_version))
}

fn persist(dir: &Path, pack: &Value, pack_version: u64) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let sealed = dpapi_protect(&pack.to_string())?;
    let tmp = dir.join(format!("{CACHE_FILE}.tmp"));
    fs::write(&tmp, sealed).map_err(|e| e.to_string())?;
    fs::rename(&tmp, dir.join(CACHE_FILE)).map_err(|e| e.to_string())?;
    let floor = read_floor(dir).max(pack_version);
    fs::write(dir.join(FLOOR_FILE), floor.to_string()).map_err(|e| e.to_string())
}

/// Startup: re-activate the cached pack if it still verifies and targets this exe.
pub fn load_cached(client_version: &str, public_key_b64: &str, dir: &Path) -> Option<u64> {
    let sealed = fs::read_to_string(dir.join(CACHE_FILE)).ok()?;
    let res = (|| -> Result<u64, String> {
        let pack: Value = serde_json::from_str(&dpapi_unprotect(&sealed)?).map_err(|e| e.to_string())?;
        let v = verify_pack(&pack, client_version, public_key_b64)?;
        if v.pack_version < read_floor(dir) {
            return Err(format!("cached pack v{} is below the rollback floor", v.pack_version));
        }
        activate(&v);
        Ok(v.pack_version)
    })();
    match res {
        Ok(v) => Some(v),
        Err(e) => {
            crate::diag::append_log(&format!("[probe pack] ignoring cached pack: {e}"));
            None
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_for_tests() {
    *ACTIVE.write().unwrap() = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::canonical_manifest_bytes;
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;
    use std::sync::Mutex;

    // ACTIVE is process-global; serialize the tests that touch it.
    static LOCK: Mutex<()> = Mutex::new(());

    fn key() -> (SigningKey, String) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pk = B64.encode(sk.verifying_key().to_bytes());
        (sk, pk)
    }

    fn file(text: &str) -> Value {
        json!({"text": text, "sha256": hex::encode(Sha256::digest(text.as_bytes()))})
    }

    fn signed(sk: &SigningKey, mut pack: Value) -> Value {
        let sig = sk.sign(&canonical_manifest_bytes(&pack).unwrap());
        pack["signature"] = json!(B64.encode(sig.to_bytes()));
        pack
    }

    // Tests use a probe name nothing else reads, so parallel tests never see the overlay.
    const TEST_PROBE: &str = "lua_ops/zz_pack_test_probe.lua";

    fn pack(sk: &SigningKey, ver: u64, body: &str) -> Value {
        signed(
            sk,
            json!({
                "kind": PACK_KIND,
                "pack_version": ver,
                "min_client_version": "0.0.27",
                "max_client_version": "0.0.27",
                "files": {TEST_PROBE: file(body)},
            }),
        )
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("civ6-pack-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn verifies_signature_range_allowlist_and_hashes() {
        let (sk, pk) = key();
        let good = pack(&sk, 5, "return 1");
        assert_eq!(verify_pack(&good, "0.0.27", &pk).unwrap().pack_version, 5);

        // Tampered content breaks the signature.
        let mut bad = good.clone();
        bad["files"][TEST_PROBE] = file("os.execute('x')");
        assert!(verify_pack(&bad, "0.0.27", &pk).unwrap_err().contains("signature"));

        // Signed by another key.
        let other = SigningKey::from_bytes(&[9u8; 32]);
        assert!(verify_pack(&pack(&other, 5, "return 1"), "0.0.27", &pk).is_err());

        // Out of the client version range (both directions).
        assert!(verify_pack(&good, "0.0.26", &pk).is_err());
        assert!(verify_pack(&good, "0.0.28", &pk).is_err());

        // Executors, shared helpers, hook JS and the UI are never replaceable, even when signed.
        for path in ["lua_ops/serialization.lua", "hooks/native_control.js", "spectator_ui.html", "lua_ops/../x.lua"] {
            let p = signed(&sk, json!({
                "kind": PACK_KIND, "pack_version": 6, "min_client_version": "0.0.27", "max_client_version": "0.0.27",
                "files": {path: file("x")},
            }));
            assert!(verify_pack(&p, "0.0.27", &pk).is_err(), "{path} must be rejected");
        }

        // sha256 must match even when the signature is valid.
        let p = signed(&sk, json!({
            "kind": PACK_KIND, "pack_version": 6, "min_client_version": "0.0.27", "max_client_version": "0.0.27",
            "files": {"lua_ops/snapshot.lua": {"text": "a", "sha256": "00"}},
        }));
        assert!(verify_pack(&p, "0.0.27", &pk).unwrap_err().contains("sha256"));

        // A signed profile still has to be pure hex where it is spliced into hook source.
        let evil = json!({"id": "steam-1", "image_size": 1, "check_bytes": {"0x10000": "00');x();('"}}).to_string();
        let p = signed(&sk, json!({
            "kind": PACK_KIND, "pack_version": 6, "min_client_version": "0.0.27", "max_client_version": "0.0.27",
            "files": {"hooks/profiles/steam-1.json": file(&evil)}, "current_steam_build": "steam-1",
        }));
        assert!(verify_pack(&p, "0.0.27", &pk).is_err());

        // An update manifest signed with the same key is not a pack.
        let mf = signed(&sk, json!({"version": "0.0.27", "url": "/v1/releases/x.exe"}));
        assert!(verify_pack(&mf, "0.0.27", &pk).is_err());
    }

    #[test]
    fn install_overlays_assets_refuses_rollback_and_survives_restart() {
        let _g = LOCK.lock().unwrap();
        reset_for_tests();
        let (sk, pk) = key();
        let dir = tmpdir("install");

        let read = || crate::asset_loader::read_asset_text(TEST_PROBE).ok();
        assert_eq!(read(), None);

        assert_eq!(install(&pack(&sk, 10, "return 'v10'"), "0.0.27", &pk, &dir).unwrap(), InstallOutcome::Installed(10));
        assert_eq!(read(), Some("return 'v10'"));
        // Files the pack does not carry still come from the vault.
        assert!(crate::asset_loader::read_asset_text("lua_ops/serialization.lua").unwrap().contains("CivAIEncode"));

        assert_eq!(install(&pack(&sk, 10, "return 'v10'"), "0.0.27", &pk, &dir).unwrap(), InstallOutcome::Unchanged(10));
        assert!(install(&pack(&sk, 9, "return 'v9'"), "0.0.27", &pk, &dir).unwrap_err().contains("rollback"));
        assert_eq!(read(), Some("return 'v10'"));

        // Restart: cache is reloaded; the floor still blocks older packs.
        reset_for_tests();
        assert_eq!(load_cached("0.0.27", &pk, &dir), Some(10));
        assert_eq!(read(), Some("return 'v10'"));
        reset_for_tests();
        assert!(install(&pack(&sk, 9, "return 'v9'"), "0.0.27", &pk, &dir).is_err());

        // A newer exe ignores a cached pack built for an older one and uses its built-in probes.
        reset_for_tests();
        assert_eq!(load_cached("0.0.28", &pk, &dir), None);
        assert_eq!(read(), None);

        // A corrupted cache falls back to the vault instead of failing.
        fs::write(dir.join(CACHE_FILE), "garbage").unwrap();
        assert_eq!(load_cached("0.0.27", &pk, &dir), None);
        assert_eq!(read(), None);

        reset_for_tests();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_can_ship_a_new_build_profile_and_make_it_current() {
        let _g = LOCK.lock().unwrap();
        reset_for_tests();
        let (sk, pk) = key();
        let dir = tmpdir("profile");
        let prof = json!({
            "id": "steam-99999999", "module": "GameCore_XP2_FinalRelease.dll", "image_size": 12976128,
            "address_map": {"0x3c0e59": "0x3c0719"}, "check_bytes": {"0x3c0e59": "4889"}
        })
        .to_string();
        let p = signed(&sk, json!({
            "kind": PACK_KIND, "pack_version": 20, "min_client_version": "0.0.27", "max_client_version": "0.0.27",
            "files": {"hooks/profiles/steam-99999999.json": file(&prof)}, "current_steam_build": "steam-99999999",
        }));
        assert_eq!(verify_pack(&p, "0.0.27", &pk).unwrap().current_steam_build.as_deref(), Some("steam-99999999"));
        // Switching the current build is global state other tests read, so only check the
        // profile lookup here and leave current_steam_build() alone.
        let mut no_switch = p.clone();
        no_switch.as_object_mut().unwrap().remove("current_steam_build");
        no_switch.as_object_mut().unwrap().remove("signature");
        let no_switch = signed(&sk, no_switch);
        install(&no_switch, "0.0.27", &pk, &dir).unwrap();
        assert!(crate::native_hooks::is_verified_build("steam-99999999"));
        assert_eq!(crate::native_hooks::resolve_build_profile("steam-99999999").unwrap()["image_size"], 12976128);
        reset_for_tests();
        assert!(!crate::native_hooks::is_verified_build("steam-99999999"));
        assert!(crate::native_hooks::resolve_build_profile("steam-99999999").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Cross-language check of a pack produced by `scripts/build_probe_pack.py` with the real
    /// release key: `CIV6_PROBE_PACK_FILE=dist/release/probe_pack.json cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn real_pack_from_build_script_verifies_with_embedded_key() {
        let path = std::env::var("CIV6_PROBE_PACK_FILE").expect("set CIV6_PROBE_PACK_FILE");
        let pack: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let v = verify_pack(&pack, crate::VERSION, crate::updater::PUBLIC_KEY_B64).unwrap();
        assert!(v.files.contains_key("lua_ops/ingame_snapshot.lua"));
        for (path, text) in &v.files {
            if let Ok(builtin) = crate::asset_loader::read_asset_text(path) {
                assert!(!builtin.is_empty() && !text.is_empty(), "{path}");
            }
        }
    }
}
