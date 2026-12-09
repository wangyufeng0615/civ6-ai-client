//! Ed25519-signed & SHA-256 verified Windows auto-updater.
//!
//! 100% compatible with the Python server's `manifest.json` signature format
//! (`sort_keys=True, separators=(",", ":"), ensure_ascii=False`).

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use url::Url;

use crate::{DEFAULT_SERVER_URL, VERSION};

pub const PUBLIC_KEY_B64: &str = "iWTCEyI35V4Y7sVJWcJIygvEaPXrxPO10e7IzE+Z3D8=";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// PowerShell script invoked hidden (`CREATE_NO_WINDOW`) to atomically swap the running `.exe`
/// after the process exits, with `.bak` rollback on error.
pub const PS_SWAP_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$target = $env:CIV6_UPD_TARGET
$staged = $env:CIV6_UPD_STAGED
$waitPid = [int]$env:CIV6_UPD_PID
$waitPpid = if ($env:CIV6_UPD_PPID) { [int]$env:CIV6_UPD_PPID } else { 0 }
$bak = "$target.bak"
for ($i = 0; $i -lt 120; $i++) {
    $alive = (Get-Process -Id $waitPid -ErrorAction SilentlyContinue)
    if (-not $alive -and $waitPpid -gt 0) {
        $alive = (Get-Process -Id $waitPpid -ErrorAction SilentlyContinue)
    }
    if (-not $alive) { break }
    Start-Sleep -Milliseconds 250
}
Start-Sleep -Milliseconds 350
$swapped = $false
for ($try = 0; $try -lt 20; $try++) {
    try {
        if (Test-Path -LiteralPath $bak) { Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue }
        if (Test-Path -LiteralPath $target) { Move-Item -LiteralPath $target -Destination $bak -Force }
        Move-Item -LiteralPath $staged -Destination $target -Force
        $swapped = $true
        break
    } catch {
        if (-not (Test-Path -LiteralPath $target) -and (Test-Path -LiteralPath $bak)) {
            Move-Item -LiteralPath $bak -Destination $target -Force -ErrorAction SilentlyContinue
        }
        Start-Sleep -Milliseconds 300
    }
}
if ($swapped) {
    Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
    Start-Process -FilePath $target
}
"#;

pub fn parse_semver(ver: &str) -> Vec<u64> {
    let core = ver.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next().unwrap_or("");
    let mut parts: Vec<u64> = core
        .split('.')
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect();
    while parts.len() < 3 {
        parts.push(0);
    }
    parts
}

pub fn version_lt(a: &str, b: &str) -> bool {
    parse_semver(a) < parse_semver(b)
}

/// Recursively convert JSON Value maps to sorted-key `BTreeMap` and serialize compact UTF-8
/// matching Python `json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn canonical_manifest_bytes(manifest: &Value) -> Result<Vec<u8>, String> {
    let obj = manifest
        .as_object()
        .ok_or_else(|| "Manifest must be a JSON object".to_string())?;
    let mut filtered = Map::new();
    for (k, v) in obj {
        if k != "signature" {
            filtered.insert(k.clone(), canonicalize_value(v));
        }
    }
    let sorted = canonicalize_value(&Value::Object(filtered));
    serde_json::to_vec(&sorted).map_err(|e| format!("canonicalize failed: {e}"))
}

fn canonicalize_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut btree = BTreeMap::new();
            for (k, val) in map {
                btree.insert(k.clone(), canonicalize_value(val));
            }
            let mut out = Map::new();
            for (k, val) in btree {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        _ => v.clone(),
    }
}

pub fn verify_manifest_signature(
    manifest: &Value,
    public_key_b64: &str,
) -> Result<(), String> {
    verify_ed25519_json(manifest, public_key_b64, "Update manifest")
}

/// Verify the release-key Ed25519 signature over the canonical JSON of `doc` (minus `signature`).
/// Shared by update manifests and probe packs; `what` names the document in error messages.
pub fn verify_ed25519_json(doc: &Value, public_key_b64: &str, what: &str) -> Result<(), String> {
    let sig_b64 = doc
        .get("signature")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{what} missing Ed25519 signature"))?;
    let pub_raw = B64
        .decode(public_key_b64.as_bytes())
        .map_err(|e| format!("Invalid Ed25519 public key base64: {e}"))?;
    let pub_arr: [u8; 32] = pub_raw
        .try_into()
        .map_err(|_| "Ed25519 public key must be 32 bytes".to_string())?;
    let vk = VerifyingKey::from_bytes(&pub_arr)
        .map_err(|e| format!("Invalid Ed25519 public key: {e}"))?;

    let sig_raw = B64
        .decode(sig_b64.as_bytes())
        .map_err(|e| format!("Invalid Ed25519 signature base64: {e}"))?;
    let sig_arr: [u8; 64] = sig_raw
        .try_into()
        .map_err(|_| "Ed25519 signature must be 64 bytes".to_string())?;
    let sig = Signature::from_bytes(&sig_arr);

    let msg = canonical_manifest_bytes(doc)?;
    vk.verify_strict(&msg, &sig)
        .map_err(|_| format!("{what} Ed25519 signature verification failed"))
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost" | "::1")
}

pub fn validate_download_url(raw_url: &str, server_url: &str) -> Result<String, String> {
    let resolved = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.to_string()
    } else if raw_url.starts_with('/') {
        format!("{}{}", server_url.trim_end_matches('/'), raw_url)
    } else {
        return Err(format!("Unsupported download URL: {raw_url}"));
    };
    let parsed = Url::parse(&resolved).map_err(|e| format!("Invalid download URL: {e}"))?;
    match parsed.scheme() {
        "https" => Ok(resolved),
        "http" if parsed.host_str().map(is_loopback_host).unwrap_or(false) => Ok(resolved),
        _ => Err("拒绝非 HTTPS 下载地址（仅允许 HTTPS）".to_string()),
    }
}

pub fn http_agent(timeout_secs: u64) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(timeout_secs.min(15)))
        .timeout_read(Duration::from_secs(timeout_secs))
        .timeout_write(Duration::from_secs(15))
        .user_agent(&format!("civ6-ai-client/{VERSION}"));
    if let Ok(tls) = native_tls::TlsConnector::new() {
        builder = builder.tls_connector(std::sync::Arc::new(tls));
    }
    builder.build()
}

pub fn fetch_json(url: &str, headers: &[(&str, &str)], timeout_secs: u64) -> Result<Value, String> {
    let agent = http_agent(timeout_secs);
    let mut req = agent.get(url);
    for &(k, v) in headers {
        req = req.set(k, v);
    }
    match req.call() {
        Ok(resp) => resp
            .into_json::<Value>()
            .map_err(|e| format!("JSON parse error from {url}: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {code}: {body}"))
        }
        Err(e) => Err(format!("HTTP request failed: {e}")),
    }
}

pub fn post_json(
    url: &str,
    headers: &[(&str, &str)],
    body: &Value,
    timeout_secs: u64,
) -> Result<Value, String> {
    let agent = http_agent(timeout_secs);
    let mut req = agent.post(url);
    for &(k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_json(body.clone()) {
        Ok(resp) => resp
            .into_json::<Value>()
            .map_err(|e| format!("JSON parse error from {url}: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {code}: {text}"))
        }
        Err(e) => Err(format!("HTTP request failed: {e}")),
    }
}

pub fn normalize_http_base(url_str: &str) -> Result<String, String> {
    let trimmed = url_str.trim().trim_end_matches('/');
    let base = if trimmed.is_empty() {
        DEFAULT_SERVER_URL
    } else {
        trimmed
    };
    let parsed = Url::parse(base).map_err(|e| format!("Invalid server_url: {e}"))?;
    match parsed.scheme() {
        "https" => Ok(base.to_string()),
        "http" if parsed.host_str().map(is_loopback_host).unwrap_or(false) => Ok(base.to_string()),
        _ => Err("仅允许 HTTPS 服务器地址（本地调试除外）".to_string()),
    }
}

pub fn check_for_update(
    server_url: &str,
    current_version: &str,
    min_client_version: Option<&str>,
    public_key_b64: &str,
) -> Result<Value, String> {
    let base = server_url.trim_end_matches('/');
    let url = format!("{base}/v1/update/manifest.json");
    let manifest = fetch_json(&url, &[], 12)?;
    evaluate_update_manifest(&manifest, current_version, min_client_version, public_key_b64)
}

pub fn evaluate_update_manifest(
    manifest: &Value,
    current_version: &str,
    min_client_version: Option<&str>,
    public_key_b64: &str,
) -> Result<Value, String> {
    let base_required = min_client_version
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .map(|m| version_lt(current_version, m))
        .unwrap_or(false);

    let has_version = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if manifest.get("available").and_then(|v| v.as_bool()) == Some(false) || !has_version {
        return Ok(serde_json::json!({
            "available": false,
            "required": base_required,
            "current_version": current_version,
            "latest_version": current_version,
            "min_required_version": min_client_version.unwrap_or("0.0.0"),
            "release_notes_zh": "",
            "manifest": Value::Null,
        }));
    }

    verify_manifest_signature(manifest, public_key_b64)?;
    let latest = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or(current_version);
    let mf_min = manifest
        .get("min_required_version")
        .and_then(|v| v.as_str())
        .unwrap_or("0.0.0");
    let eff_min = match min_client_version.filter(|s| !s.trim().is_empty()) {
        Some(bmin) if version_lt(mf_min, bmin) => bmin,
        _ => mf_min,
    };
    let available = version_lt(current_version, latest);
    let required = base_required || version_lt(current_version, eff_min);
    Ok(serde_json::json!({
        "available": available,
        "required": required,
        "current_version": current_version,
        "latest_version": latest,
        "min_required_version": eff_min,
        "release_notes_zh": manifest.get("release_notes_zh").and_then(|v| v.as_str()).unwrap_or(""),
        "manifest": manifest,
    }))
}

fn verify_staged_file(staged: &Path, expected_size: u64, expected_sha_lower: &str) -> Result<(), String> {
    let mut file = File::open(staged).map_err(|e| format!("open staged file failed: {e}"))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("read staged file failed: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    if expected_size > 0 && total != expected_size {
        return Err(format!(
            "Downloaded size mismatch: expected {expected_size}, got {total}"
        ));
    }
    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != expected_sha_lower {
        return Err("Downloaded file SHA-256 verification failed".to_string());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: u64,
}

fn download_url_resumable(
    dl_url: &str,
    staged: &Path,
    expected_size: u64,
    expected_sha_lower: &str,
    on_progress: Option<&(dyn Fn(DownloadProgress) + Send + Sync)>,
) -> Result<(), String> {
    if let Some(parent) = staged.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    let emit = |downloaded: u64, total: u64, speed_bps: u64| {
        if let Some(cb) = on_progress {
            cb(DownloadProgress {
                downloaded,
                total,
                speed_bps,
            });
        }
    };
    let max_attempts = 4usize;
    let mut last_err = String::new();
    for attempt in 0..max_attempts {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(attempt as u64));
        }
        let existing_len = fs::metadata(staged).map(|m| m.len()).unwrap_or(0);
        if expected_size > 0 && existing_len == expected_size {
            if verify_staged_file(staged, expected_size, expected_sha_lower).is_ok() {
                emit(expected_size, expected_size, 0);
                return Ok(());
            }
            let _ = fs::remove_file(staged);
        } else if expected_size > 0 && existing_len > expected_size {
            let _ = fs::remove_file(staged);
        }
        let offset = fs::metadata(staged).map(|m| m.len()).unwrap_or(0);
        emit(offset, expected_size, 0);
        let agent = http_agent(60);
        let mut req = agent.get(dl_url);
        if offset > 0 {
            req = req.set("Range", &format!("bytes={offset}-"));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(404, _)) => {
                return Err(format!("HTTP 404 from {dl_url}"));
            }
            Err(ureq::Error::Status(416, _)) => {
                let _ = fs::remove_file(staged);
                last_err = format!("HTTP 416 Range Not Satisfiable from {dl_url}");
                continue;
            }
            Err(e) => {
                last_err = format!("Download failed (attempt {}/{max_attempts}): {e}", attempt + 1);
                continue;
            }
        };
        let status = resp.status();
        let append_mode = offset > 0 && status == 206;
        let mut file = if append_mode {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(staged)
                .map_err(|e| format!("open staged append failed: {e}"))?
        } else {
            File::create(staged).map_err(|e| format!("create staged file failed: {e}"))?
        };
        let mut total = if append_mode { offset } else { 0 };
        let mut reader = resp.into_reader();
        let mut buf = [0u8; 65536];
        let mut stream_err: Option<String> = None;
        let mut last_report = Instant::now();
        let mut window_bytes: u64 = 0;
        let mut smoothed_bps: f64 = 0.0;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n as u64;
                    window_bytes += n as u64;
                    if expected_size > 0 && total > expected_size {
                        stream_err = Some("Downloaded file exceeds manifest size".to_string());
                        break;
                    }
                    if let Err(e) = file.write_all(&buf[..n]) {
                        stream_err = Some(format!("write staged file failed: {e}"));
                        break;
                    }
                    let elapsed = last_report.elapsed();
                    let finished = expected_size > 0 && total == expected_size;
                    if finished || elapsed >= Duration::from_millis(200) {
                        let dt = elapsed.as_secs_f64();
                        if dt > 0.001 && window_bytes > 0 {
                            let inst = window_bytes as f64 / dt;
                            smoothed_bps = if smoothed_bps <= 0.0 {
                                inst
                            } else {
                                smoothed_bps * 0.6 + inst * 0.4
                            };
                        }
                        emit(total, expected_size, smoothed_bps.max(0.0).round() as u64);
                        window_bytes = 0;
                        last_report = Instant::now();
                    }
                }
                Err(e) => {
                    stream_err = Some(format!("read stream failed: {e}"));
                    break;
                }
            }
        }
        if window_bytes > 0 {
            let dt = last_report.elapsed().as_secs_f64();
            if dt > 0.001 {
                let inst = window_bytes as f64 / dt;
                smoothed_bps = if smoothed_bps <= 0.0 {
                    inst
                } else {
                    smoothed_bps * 0.6 + inst * 0.4
                };
            }
            emit(total, expected_size, smoothed_bps.max(0.0).round() as u64);
        }
        let _ = file.flush();
        drop(file);
        if let Some(se) = stream_err {
            if se.contains("exceeds manifest size") {
                let _ = fs::remove_file(staged);
            }
            last_err = se;
            continue;
        }
        if expected_size > 0 && total < expected_size {
            last_err = format!("Partial download ({total}/{expected_size} bytes); retrying");
            continue;
        }
        match verify_staged_file(staged, expected_size, expected_sha_lower) {
            Ok(()) => {
                emit(total, expected_size.max(total), smoothed_bps.max(0.0).round() as u64);
                return Ok(());
            }
            Err(ve) => {
                let _ = fs::remove_file(staged);
                return Err(ve);
            }
        }
    }
    Err(if last_err.is_empty() {
        format!("Download failed from {dl_url}")
    } else {
        last_err
    })
}

pub fn download_verified_update(
    manifest: &Value,
    dest_exe: &Path,
    server_url: &str,
    public_key_b64: &str,
) -> Result<PathBuf, String> {
    download_verified_update_with_mirror(manifest, dest_exe, server_url, None, public_key_b64)
}

pub fn download_verified_update_with_mirror(
    manifest: &Value,
    dest_exe: &Path,
    server_url: &str,
    mirror_base_url: Option<&str>,
    public_key_b64: &str,
) -> Result<PathBuf, String> {
    download_verified_update_with_progress(
        manifest,
        dest_exe,
        server_url,
        mirror_base_url,
        public_key_b64,
        None,
    )
}

pub fn download_verified_update_with_progress(
    manifest: &Value,
    dest_exe: &Path,
    server_url: &str,
    mirror_base_url: Option<&str>,
    public_key_b64: &str,
    on_progress: Option<&(dyn Fn(DownloadProgress) + Send + Sync)>,
) -> Result<PathBuf, String> {
    verify_manifest_signature(manifest, public_key_b64)?;
    let raw_url = manifest
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Manifest missing url".to_string())?;
    let expected_sha = manifest
        .get("sha256")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Manifest missing sha256".to_string())?
        .to_ascii_lowercase();
    let expected_size = manifest
        .get("size")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "Manifest missing size".to_string())?;
    let primary_url = validate_download_url(raw_url, server_url)?;

    // Prefer the high-bandwidth primary release host first, then any Ed25519-signed `mirrors`,
    // and finally the WS relay mirror (derived from `/v1/releases/...` whether `url` is relative or absolute).
    let mut candidates: Vec<String> = vec![primary_url.clone()];
    if let Some(mirrors) = manifest.get("mirrors").and_then(|v| v.as_array()) {
        for m_val in mirrors {
            if let Some(m_raw) = m_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if let Ok(m_url) = validate_download_url(m_raw, server_url) {
                    if !candidates.contains(&m_url) {
                        candidates.push(m_url);
                    }
                }
            }
        }
    }
    let release_rel_path: Option<String> = if raw_url.starts_with("/v1/releases/") {
        Some(raw_url.to_string())
    } else {
        Url::parse(&primary_url)
            .ok()
            .map(|u| u.path().to_string())
            .filter(|p| p.starts_with("/v1/releases/") && p.len() > "/v1/releases/".len())
    };
    if let Some(ref rel_path) = release_rel_path {
        if let Some(m) = mirror_base_url.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(m_url) = validate_download_url(rel_path, m) {
                if !candidates.contains(&m_url) {
                    candidates.push(m_url);
                }
            }
        }
    }

    let staged = PathBuf::from(format!("{}.new", dest_exe.display()));
    let _ = fs::remove_file(&staged);
    let mut last_err = String::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if idx > 0 {
            let _ = fs::remove_file(&staged);
        }
        match download_url_resumable(cand, &staged, expected_size, &expected_sha, on_progress) {
            Ok(()) => return Ok(staged),
            Err(e) => {
                crate::diag::append_log(&format!("[updater] download from {cand} failed: {e}"));
                last_err = e;
            }
        }
    }
    let _ = fs::remove_file(&staged);
    Err(last_err)
}

pub fn stream_and_verify_to_file<R: Read>(
    reader: &mut R,
    staged: &Path,
    expected_size: u64,
    expected_sha_lower: &str,
) -> Result<(), String> {
    if let Some(parent) = staged.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }
    let mut file = File::create(staged).map_err(|e| format!("create staged file failed: {e}"))?;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = [0u8; 65536];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read stream failed: {e}"))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if expected_size > 0 && total > expected_size {
            return Err("Downloaded file exceeds manifest size".to_string());
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|e| format!("write staged file failed: {e}"))?;
    }
    file.flush().map_err(|e| format!("flush failed: {e}"))?;
    drop(file);

    if expected_size > 0 && total != expected_size {
        return Err(format!(
            "Downloaded size mismatch: expected {expected_size}, got {total}"
        ));
    }
    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != expected_sha_lower {
        return Err("Downloaded file SHA-256 verification failed".to_string());
    }
    Ok(())
}

pub fn spawn_swap_helper(target_exe: &Path, staged_exe: &Path) -> Result<(), String> {
    let pid = std::process::id().to_string();
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            PS_SWAP_SCRIPT,
        ])
        .env("CIV6_UPD_TARGET", target_exe)
        .env("CIV6_UPD_STAGED", staged_exe)
        .env("CIV6_UPD_PID", &pid)
        .env("CIV6_UPD_PPID", "")
        .creation_flags(flags)
        .spawn()
        .map_err(|e| format!("spawn updater helper failed: {e}"))?;
    Ok(())
}

pub fn apply_update_and_restart(
    manifest: &Value,
    server_url: &str,
    public_key_b64: &str,
    current_version: &str,
) -> Result<PathBuf, String> {
    apply_update_and_restart_with_mirror(manifest, server_url, None, public_key_b64, current_version)
}

pub fn apply_update_and_restart_with_mirror(
    manifest: &Value,
    server_url: &str,
    mirror_base_url: Option<&str>,
    public_key_b64: &str,
    current_version: &str,
) -> Result<PathBuf, String> {
    let new_ver = manifest
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !version_lt(current_version, new_ver) {
        return Err(format!(
            "拒绝降级或重复覆盖：目标版本 {new_ver} 不高于当前版本 {current_version}"
        ));
    }
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot resolve current exe: {e}"))?;
    let base = if server_url.trim().is_empty() {
        DEFAULT_SERVER_URL
    } else {
        server_url
    };
    let staged = download_verified_update_with_mirror(
        manifest,
        &current_exe,
        base,
        mirror_base_url,
        public_key_b64,
    )?;
    spawn_swap_helper(&current_exe, &staged)?;
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand::RngCore;

    fn sign_manifest(mut mf: Value, sk: &SigningKey) -> Value {
        let msg = canonical_manifest_bytes(&mf).unwrap();
        let sig = sk.sign(&msg);
        mf.as_object_mut()
            .unwrap()
            .insert("signature".into(), Value::String(B64.encode(sig.to_bytes())));
        mf
    }

    #[test]
    fn ed25519_signature_tamper_https_downgrade_and_sha256_checks() {
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let sk = SigningKey::from_bytes(&secret);
        let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
        let payload = b"MZ-FAKE-RUST-CLIENT-0.3.0";
        let sha = hex::encode(Sha256::digest(payload));

        let mf = sign_manifest(
            serde_json::json!({
                "version": "0.3.0",
                "min_required_version": "0.2.0",
                "url": "/v1/releases/app-0.3.0.exe",
                "sha256": sha,
                "size": payload.len(),
                "release_notes_zh": "新增功能",
            }),
            &sk,
        );
        verify_manifest_signature(&mf, &pub_b64).unwrap();

        // Tamper rejected
        let mut bad = mf.clone();
        bad["sha256"] = Value::String("0".repeat(64));
        assert!(verify_manifest_signature(&bad, &pub_b64).is_err());

        // Evaluate available vs required
        let eval = evaluate_update_manifest(&mf, "0.2.0", None, &pub_b64).unwrap();
        assert_eq!(eval["available"], Value::Bool(true));
        assert_eq!(eval["required"], Value::Bool(false));
        assert_eq!(eval["latest_version"], Value::String("0.3.0".into()));

        // HTTP remote downgrade rejected
        let bad_http = sign_manifest(
            serde_json::json!({
                "version": "0.0.2",
                "min_required_version": "0.0.1",
                "url": "http://evil.example/app.exe",
                "sha256": "a".repeat(64),
                "size": 100,
                "release_notes_zh": "x",
            }),
            &sk,
        );
        let dir = std::env::temp_dir().join(format!("civ6_upd_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("app.exe");
        let err = download_verified_update(&bad_http, &dest, "https://civ6.wangyufeng.org", &pub_b64)
            .unwrap_err();
        assert!(err.contains("HTTPS"));

        // Version downgrade rejected
        let downgrade = serde_json::json!({"version": "0.0.0"});
        let derr = apply_update_and_restart(&downgrade, "https://civ6.wangyufeng.org", &pub_b64, "0.0.1")
            .unwrap_err();
        assert!(derr.contains("降级"));

        // Stream SHA-256 verification ok & fail
        let staged = dir.join("app.exe.new");
        let mut cursor = std::io::Cursor::new(payload.as_slice());
        stream_and_verify_to_file(&mut cursor, &staged, payload.len() as u64, &sha).unwrap();
        assert_eq!(fs::read(&staged).unwrap(), payload);

        let mut bad_cursor = std::io::Cursor::new(b"X".repeat(payload.len()));
        assert!(stream_and_verify_to_file(&mut bad_cursor, &staged, payload.len() as u64, &sha).is_err());

        // Flags check: CREATE_NO_WINDOW set, DETACHED_PROCESS NOT set
        assert_ne!(CREATE_NO_WINDOW & 0x0800_0000, 0);
        assert_eq!((CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP) & 0x0000_0008, 0);
        assert!(PS_SWAP_SCRIPT.contains("CIV6_UPD_PPID"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumable_download_prefers_primary_reports_progress_and_recovers_mid_stream() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let sk = SigningKey::from_bytes(&secret);
        let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
        let payload: Vec<u8> = (0..120_000).map(|i| (i % 251) as u8).collect();
        let sha = hex::encode(Sha256::digest(&payload));
        let mf = sign_manifest(
            serde_json::json!({
                "version": "0.3.1",
                "min_required_version": "0.2.0",
                "url": "/v1/releases/app-0.3.1.exe",
                "sha256": sha,
                "size": payload.len(),
                "release_notes_zh": "range resume",
            }),
            &sk,
        );

        // Mirror should NOT be hit when primary succeeds.
        let mirror_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mirror_port = mirror_l.local_addr().unwrap().port();
        mirror_l.set_nonblocking(true).unwrap();

        let primary_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let primary_port = primary_l.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_s = Arc::clone(&hits);
        let payload_s = payload.clone();
        let primary_t = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = primary_l.accept().unwrap();
                let mut br = BufReader::new(s.try_clone().unwrap());
                let mut range_start: usize = 0;
                loop {
                    let mut line = String::new();
                    if br.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(rest) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        if let Some(num) = rest.trim().strip_suffix('-') {
                            range_start = num.parse().unwrap_or(0);
                        }
                    }
                }
                let hit = hits_s.fetch_add(1, Ordering::SeqCst);
                if hit == 0 {
                    // Claim full length but drop TCP after 40_000 bytes
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_s.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(&payload_s[..40_000]);
                } else {
                    assert_eq!(range_start, 40_000, "client must resume from exact byte offset");
                    let rem = &payload_s[range_start..];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {range_start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload_s.len() - 1,
                        payload_s.len(),
                        rem.len()
                    );
                    let _ = s.write_all(hdr.as_bytes());
                    let _ = s.write_all(rem);
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("civ6_upd_resume_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("app.exe");
        let events: Arc<Mutex<Vec<DownloadProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let staged = download_verified_update_with_progress(
            &mf,
            &dest,
            &format!("http://127.0.0.1:{primary_port}"),
            Some(&format!("http://127.0.0.1:{mirror_port}")),
            &pub_b64,
            Some(&move |p| {
                events_cb.lock().unwrap().push(p);
            }),
        )
        .unwrap();
        assert_eq!(fs::read(&staged).unwrap(), payload);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(
            mirror_l.accept().is_err(),
            "mirror must not be contacted when primary succeeds"
        );
        let evs = events.lock().unwrap();
        assert!(evs.len() >= 2, "expected progress callbacks, got {}", evs.len());
        assert_eq!(evs.last().unwrap().downloaded, payload.len() as u64);
        assert_eq!(evs.last().unwrap().total, payload.len() as u64);
        for w in evs.windows(2) {
            assert!(w[1].downloaded >= w[0].downloaded, "progress must be monotonic");
        }
        primary_t.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_falls_back_to_mirror_when_primary_returns_404() {
        use std::net::TcpListener;

        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let sk = SigningKey::from_bytes(&secret);
        let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
        let payload = b"FALLBACK-MIRROR-OK-PAYLOAD".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        let mf = sign_manifest(
            serde_json::json!({
                "version": "0.3.2",
                "min_required_version": "0.2.0",
                "url": "/v1/releases/app-0.3.2.exe",
                "sha256": sha,
                "size": payload.len(),
                "release_notes_zh": "mirror fallback",
            }),
            &sk,
        );

        let primary_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let primary_port = primary_l.local_addr().unwrap().port();
        let primary_t = std::thread::spawn(move || {
            if let Ok((mut s, _)) = primary_l.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found");
            }
        });

        let mirror_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mirror_port = mirror_l.local_addr().unwrap().port();
        let payload_m = payload.clone();
        let mirror_t = std::thread::spawn(move || {
            if let Ok((mut s, _)) = mirror_l.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_m.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&payload_m);
            }
        });

        let dir = std::env::temp_dir().join(format!("civ6_upd_fallback_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("app.exe");
        let staged = download_verified_update_with_mirror(
            &mf,
            &dest,
            &format!("http://127.0.0.1:{primary_port}"),
            Some(&format!("http://127.0.0.1:{mirror_port}")),
            &pub_b64,
        )
        .unwrap();
        assert_eq!(fs::read(&staged).unwrap(), payload);
        primary_t.join().unwrap();
        mirror_t.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_falls_back_from_absolute_primary_to_signed_mirror_and_relay() {
        use std::net::TcpListener;

        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let sk = SigningKey::from_bytes(&secret);
        let pub_b64 = B64.encode(sk.verifying_key().to_bytes());
        let payload = b"ABS-URL-MIRROR-FALLBACK-OK".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));

        let primary_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let primary_port = primary_l.local_addr().unwrap().port();
        let primary_t = std::thread::spawn(move || {
            if let Ok((mut s, _)) = primary_l.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found");
            }
        });

        let signed_m_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let signed_m_port = signed_m_l.local_addr().unwrap().port();
        let signed_m_t = std::thread::spawn(move || {
            if let Ok((mut s, _)) = signed_m_l.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found");
            }
        });

        let relay_l = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_port = relay_l.local_addr().unwrap().port();
        let payload_r = payload.clone();
        let relay_t = std::thread::spawn(move || {
            if let Ok((mut s, _)) = relay_l.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_r.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(&payload_r);
            }
        });

        // Primary is an absolute URL pointing at /v1/releases/...; signed `mirrors` fails 404;
        // fallback must still extract `/v1/releases/app-0.3.3.exe` onto `mirror_base_url`.
        let mf = sign_manifest(
            serde_json::json!({
                "version": "0.3.3",
                "min_required_version": "0.2.0",
                "url": format!("http://127.0.0.1:{primary_port}/v1/releases/app-0.3.3.exe"),
                "mirrors": [format!("http://127.0.0.1:{signed_m_port}/v1/releases/app-0.3.3.exe")],
                "sha256": sha,
                "size": payload.len(),
                "release_notes_zh": "abs url fallback",
            }),
            &sk,
        );

        let dir = std::env::temp_dir().join(format!("civ6_upd_abs_fb_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("app.exe");
        let staged = download_verified_update_with_mirror(
            &mf,
            &dest,
            &format!("http://127.0.0.1:{primary_port}"),
            Some(&format!("http://127.0.0.1:{relay_port}")),
            &pub_b64,
        )
        .unwrap();
        assert_eq!(fs::read(&staged).unwrap(), payload);
        primary_t.join().unwrap();
        signed_m_t.join().unwrap();
        relay_t.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
