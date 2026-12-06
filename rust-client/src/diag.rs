//! Player-facing diagnostics: persistent `client.log`, Chinese error explanations,
//! panic/fatal message boxes, and the "复制诊断信息" report.
//!
//! The report never contains the invite token, API keys or the contents of `settings.json`.

use crate::civ6_locator::{
    find_civ6_exe, find_civ6_pids, find_civ6_root, sha256_file, TunerOption, GAMECORE_REL,
};
use crate::native_hooks::{current_steam_build, resolve_build_profile};
use crate::settings::settings_dir;
use crate::{APP_NAME_ZH, VERSION};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use serde_json::{json, Value};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const KEEP_LOG_BYTES: usize = 256 * 1024;

pub fn log_path() -> PathBuf {
    settings_dir().join("client.log")
}

fn utc_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant), UTC.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Append one timestamped line to `%LOCALAPPDATA%\h2o-civ6-ai\client.log` (rotates at 2 MB, keeps last 256 KB).
pub fn append_log(line: &str) {
    let dir = settings_dir();
    let _ = fs::create_dir_all(&dir);
    let log_file = log_path();
    if let Ok(meta) = fs::metadata(&log_file) {
        if meta.len() > MAX_LOG_BYTES {
            if let Ok(bytes) = fs::read(&log_file) {
                let start = bytes.len().saturating_sub(KEEP_LOG_BYTES);
                let _ = fs::write(&log_file, &bytes[start..]);
            }
        }
    }
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&log_file) {
        let _ = writeln!(fh, "[{}] {line}", utc_stamp());
    }
}

/// Last `max_lines` lines of `client.log` (empty string when the log does not exist yet).
pub fn tail_log(max_lines: usize) -> String {
    let Ok(bytes) = fs::read(log_path()) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Whether `low` contains an HTTP status code as a standalone number (e.g. "HTTP 403:" / "403 Forbidden").
fn has_status(low: &str, code: &str) -> bool {
    low.match_indices(code).any(|(i, _)| {
        let before = low[..i].chars().next_back();
        let after = low[i + code.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
            && (low.contains("http") || low.contains("websocket"))
    })
}

/// Explain a raw (often English) error in plain Chinese with what the player should do next.
/// Unknown errors are returned unchanged; known ones keep the raw text after "原始信息：" for troubleshooting.
pub fn friendly_error(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains("原始信息：") {
        return raw.to_string();
    }
    let low = raw.to_ascii_lowercase();
    let any = |keys: &[&str]| keys.iter().any(|k| low.contains(k));

    let hint: Option<&str> = if any(&["invalid ai target list for native.arm"]) {
        Some("游戏刚切入看海观战模式，原人类席位还没切换完毕。等一秒再点一次开始托管即可。")
    } else if any(&["token quota exhausted", "quota exhausted"]) {
        Some("邀请码的额度已经用完了。请在内测群里联系管理员续额度。")
    } else if any(&[
        "upstreambalanceerror",
        "insufficient balance",
        "insufficient_balance",
        "insufficient credits",
        "insufficient_credits",
        "credit_balance_exhausted",
        "billing_hard_limit_reached",
        "insufficient_quota",
        "out of credits",
        "credit balance is too low",
        "exceeded your current quota",
        "余额不足",
    ]) || has_status(&low, "402")
    {
        Some("云端 AI 服务余额暂时不足，群主处理中，会尽快处理。当前托管会自动重试，充值恢复后将自动继续。")
    } else if any(&["token expired"]) {
        Some("邀请码已过期。请在内测群里联系管理员换一个新码。")
    } else if any(&["token disabled"]) {
        Some("邀请码已被停用。请在内测群里联系管理员。")
    } else if any(&["concurrent session limit"]) || has_status(&low, "429") {
        Some("这个邀请码已经有一局正在托管。同一个邀请码同时只能跑一局：请先停掉另一局，或者等 1 分钟让云端释放后再试。")
    } else if any(&["invalid bearer token", "missing authorization"]) || has_status(&low, "401") {
        Some("邀请码无效。请检查是否复制完整（前后不要带空格），或者重新粘贴后点保存。")
    } else if has_status(&low, "403") {
        Some("邀请码当前不可用（可能额度用完、已过期或被停用）。请在内测群里联系管理员。")
    } else if any(&["byok mode is disabled"]) {
        Some("服务器暂未开放自带 API Key 模式，请改用邀请码。")
    } else if any(&["minimum client version", "最低客户端版本"]) || has_status(&low, "426") {
        Some("客户端版本太旧了。请点右上角「检查更新」升级到最新版后再开始。")
    } else if any(&["maximum concurrent session capacity"]) {
        Some("云端同时在跑的对局已经满了。请过几分钟再点开始。")
    } else if any(&["draining for update"]) || has_status(&low, "503") {
        Some("云端正在更新，请稍等一分钟再试（正在进行的对局会自动重连，不受影响）。")
    } else if any(&[
        "unsupported gamecore dll",
        "unsupported civilizationvi.exe",
        "unsupported steam civ 6 build",
        "hash does not match verified profile",
    ]) {
        Some("你的《文明6》版本暂不支持。目前只支持：Steam 正版、已更新到最新版本、拥有「风云变幻」DLC，并以 DirectX 11 模式运行。Epic、WeGame、Xbox/XGP 版本以及 Steam 测试分支暂不支持。")
    } else if any(&["未找到本地 steam《文明6》"]) {
        Some("没找到 Steam 版《文明6》。目前只支持 Steam 正版；如果装在非常规位置，可以在 Steam 里校验一次游戏文件后重试。")
    } else if any(&["firetuner", "tuner connect", "127.0.0.2:4318"]) {
        Some("连不上游戏的调试接口（FireTuner）。请关掉《文明 6》，再用客户端里的「一键启动」打开游戏，客户端会自动打开 FireTuner 开关。")
    } else if any(&["frida", "access is denied", "拒绝访问", "unable to inject", "failed to attach"]) {
        Some("连接游戏进程失败，最常见的原因是杀毒软件（360、火绒、电脑管家、Windows 安全中心）拦截了。请把本客户端加入信任/白名单后重启客户端；如果游戏是用管理员身份启动的，客户端也需要右键「以管理员身份运行」。")
    } else if any(&["ismultiplayer", "multiplayer", "联机"]) {
        Some("检测到当前是联机对局。外接 AI 只支持单人游戏，请进入单人存档后再开始。")
    } else if any(&["webview2"]) {
        Some("缺少系统组件 Microsoft Edge WebView2。请到微软官网下载安装「WebView2 Runtime」后重新打开客户端。")
    } else if any(&[
        "dns resolve",
        "timed out",
        "timeout",
        "connection refused",
        "connection reset",
        "tls handshake failed",
        "http request failed",
        "os error 10060",
        "os error 10061",
        "os error 10054",
        "os error 11001",
    ]) {
        Some("连不上云端服务器。请检查网络；如果开了加速器或代理，试试关掉或换个节点后再试。")
    } else {
        None
    };
    match hint {
        Some(h) => format!("{h}（原始信息：{raw}）"),
        None => raw.to_string(),
    }
}

#[cfg(windows)]
pub fn show_error_box(title: &str, msg: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND};
    let w = |s: &str| OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, m) = (w(title), w(msg));
    unsafe {
        MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
    }
}

#[cfg(not(windows))]
pub fn show_error_box(_title: &str, _msg: &str) {}

/// Non-blocking informational message box (runs on its own thread so startup continues).
#[cfg(windows)]
pub fn show_info_box(title: &str, msg: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND};
    let w = |s: &str| OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, m) = (w(title), w(msg));
    let _ = std::thread::Builder::new().name("info-box".into()).spawn(move || unsafe {
        MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND);
    });
}

#[cfg(not(windows))]
pub fn show_info_box(_title: &str, _msg: &str) {}

/// A startup failure the player must see: log it and show a native message box (the app is windowless otherwise).
pub fn report_fatal(raw: &str) {
    append_log(&format!("[fatal] {raw}"));
    let msg = format!(
        "{}\n\n如需求助，请把下面这个日志文件发到内测群：\n{}",
        friendly_error(raw),
        log_path().display()
    );
    show_error_box(&format!("{APP_NAME_ZH} 启动失败"), &msg);
}

/// Route Rust panics into `client.log` and a message box instead of a silent disappearance.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        append_log(&format!("[panic] thread={thread} at {loc}: {payload}"));
        // Release builds use panic = "abort": a panic on ANY thread ends the process, so always
        // tell the player instead of vanishing silently.
        show_error_box(
            &format!("{APP_NAME_ZH} 意外退出"),
            &format!(
                "客户端遇到内部错误，需要重新打开。\n\n如需求助，请把下面这个日志文件发到内测群：\n{}",
                log_path().display()
            ),
        );
    }));
}

fn windows_version() -> String {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_LOCAL_MACHINE;
        use winreg::RegKey;
        if let Ok(k) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") {
            let mut name: String = k.get_value("ProductName").unwrap_or_default();
            let disp: String = k.get_value("DisplayVersion").unwrap_or_default();
            let build: String = k.get_value("CurrentBuild").unwrap_or_default();
            // Windows 11 still reports "Windows 10" in ProductName; the build number is authoritative.
            if build.parse::<u32>().unwrap_or(0) >= 22000 {
                name = name.replace("Windows 10", "Windows 11");
            }
            return format!("{name} {disp} (build {build})").trim().to_string();
        }
    }
    "unknown".to_string()
}

fn webview2_version() -> String {
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        use winreg::RegKey;
        const GUID: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
        let paths = [
            (HKEY_LOCAL_MACHINE, format!(r"SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{GUID}")),
            (HKEY_LOCAL_MACHINE, format!(r"SOFTWARE\Microsoft\EdgeUpdate\Clients\{GUID}")),
            (HKEY_CURRENT_USER, format!(r"Software\Microsoft\EdgeUpdate\Clients\{GUID}")),
        ];
        for (hive, path) in paths {
            if let Ok(k) = RegKey::predef(hive).open_subkey(&path) {
                let v: String = k.get_value("pv").unwrap_or_default();
                if !v.is_empty() && v != "0.0.0.0" {
                    return v;
                }
            }
        }
        return "未检测到".to_string();
    }
    #[allow(unreachable_code)]
    "n/a".to_string()
}

/// Local game install facts for the report: path, DX11/XP2 binaries present, and whether hashes match the supported build.
pub fn game_install_lines() -> Vec<String> {
    let mut out = Vec::new();
    let Some(exe) = find_civ6_exe() else {
        out.push("游戏：未找到 Steam 版 CivilizationVI.exe".to_string());
        return out;
    };
    out.push(format!("游戏路径：{}", exe.display()));
    let gamecore = find_civ6_root().and_then(|r| {
        [
            r.join(r"DLC\Expansion2\Binaries\Win64\GameCore_XP2_FinalRelease.dll"),
            r.join(GAMECORE_REL),
        ]
        .into_iter()
        .find(|p| p.is_file())
    });
    let xp2 = find_civ6_root()
        .map(|r| r.join("DLC").join("Expansion2").is_dir())
        .unwrap_or(false);
    out.push(format!("风云变幻 DLC 目录：{}", if xp2 { "有" } else { "未找到" }));
    let build = current_steam_build();
    let profile = resolve_build_profile(build);
    let exe_check = match (sha256_file(&exe), &profile) {
        (Ok((sha, _)), Ok(p)) => {
            if p.get("executable_sha256").and_then(|v| v.as_str()) == Some(sha.as_str()) {
                "匹配".to_string()
            } else {
                format!("不匹配（sha256 {}…）", &sha[..12.min(sha.len())])
            }
        }
        (Err(e), _) => format!("读取失败：{e}"),
        (_, Err(e)) => format!("无校验配置：{e}"),
    };
    out.push(format!("CivilizationVI.exe 校验（{build}）：{exe_check}"));
    let gc_check = match (gamecore.as_ref().map(|p| sha256_file(p)), &profile) {
        (None, _) => "未找到 GameCore_XP2_FinalRelease.dll（可能没有风云变幻 DLC）".to_string(),
        (Some(Ok((sha, size))), Ok(p)) => {
            if p.get("sha256").and_then(|v| v.as_str()) == Some(sha.as_str())
                && p.get("file_size").and_then(|v| v.as_u64()) == Some(size)
            {
                "匹配".to_string()
            } else {
                format!("不匹配（sha256 {}…，{size} 字节）", &sha[..12.min(sha.len())])
            }
        }
        (Some(Err(e)), _) => format!("读取失败：{e}"),
        (Some(Ok(_)), Err(e)) => format!("无校验配置：{e}"),
    };
    out.push(format!("GameCore_XP2 校验：{gc_check}"));
    let tuner = match crate::civ6_locator::read_tuner_option() {
        Ok(TunerOption::Enabled) => "已开启".to_string(),
        Ok(TunerOption::Disabled) => "未开启（EnableTuner 不是 1）".to_string(),
        Ok(TunerOption::Absent) => "未开启（没有 EnableTuner 这一行）".to_string(),
        Ok(TunerOption::FileMissing) => "AppOptions.txt 不存在（游戏还没运行过）".to_string(),
        Err(e) => format!("读取失败：{e}"),
    };
    out.push(format!("FireTuner 开关：{tuner}"));
    match find_civ6_pids() {
        Ok(p) if p.is_empty() => out.push("游戏进程：未运行".to_string()),
        Ok(p) => out.push(format!("游戏进程：运行中（{} 个）", p.len())),
        Err(e) => out.push(format!("游戏进程：检测失败 {e}")),
    }
    out
}

/// Plain-text report players paste into the QQ group. `extra` carries session facts from the controller.
pub fn build_report(extra: &[String]) -> String {
    let mut lines = vec![
        format!("== {APP_NAME_ZH} 诊断信息 =="),
        format!("客户端版本：v{VERSION}"),
        match crate::asset_pack::active_version() {
            0 => "探针包：内置".to_string(),
            v => format!("探针包：v{v}"),
        },
        format!("生成时间：{}", utc_stamp()),
        format!("系统：{}", windows_version()),
        format!("WebView2：{}", webview2_version()),
    ];
    lines.extend(game_install_lines());
    lines.extend(extra.iter().cloned());
    lines.push(format!("日志文件：{}", log_path().display()));
    lines.push("== 最近日志 ==".to_string());
    let tail = tail_log(80);
    lines.push(if tail.is_empty() { "（暂无日志）".to_string() } else { tail });
    lines.join("\n")
}

fn read_tail_capped(path: &Path, max_lines: usize, max_bytes: usize) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let slice = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join("\n"))
}

fn read_head_and_tail_capped(path: &Path, head_lines: usize, tail_lines: usize, max_bytes: usize) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let combined = if lines.len() <= head_lines + tail_lines {
        lines.join("\n")
    } else {
        let mut parts = Vec::with_capacity(head_lines + tail_lines + 1);
        parts.extend_from_slice(&lines[..head_lines]);
        parts.push("... (trimmed) ...");
        parts.extend_from_slice(&lines[lines.len() - tail_lines..]);
        parts.join("\n")
    };
    if combined.len() <= max_bytes {
        Some(combined)
    } else {
        let mut end = max_bytes;
        while end > 0 && !combined.is_char_boundary(end) {
            end -= 1;
        }
        Some(combined[..end].to_string())
    }
}

fn civ6_user_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        let trimmed = la.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed).join("Firaxis Games").join("Sid Meier's Civilization VI"));
        }
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        let trimmed = up.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed).join("Documents").join("My Games").join("Sid Meier's Civilization VI"));
        }
    }
    dirs
}

fn find_latest_dump_header(base_dirs: &[PathBuf]) -> Option<(String, u64, Value)> {
    let mut best: Option<(SystemTime, PathBuf, String)> = None;
    for root in base_dirs {
        let dumps = root.join("dumps");
        let Ok(entries) = fs::read_dir(&dumps) else { continue };
        for entry in entries.flatten() {
            let folder = entry.path();
            if !folder.is_dir() {
                continue;
            }
            let header = folder.join("header.json");
            let Ok(meta) = fs::metadata(&header) else { continue };
            if meta.len() == 0 || meta.len() > 200_000 {
                continue;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let fname = entry.file_name().to_string_lossy().to_string();
            if best.as_ref().map(|(t, _, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, header, fname));
            }
        }
    }
    let (mtime, header_path, folder_name) = best?;
    let raw = fs::read_to_string(&header_path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "raw": raw }));
    let epoch = mtime.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    Some((folder_name, epoch, parsed))
}

/// Package a bounded, privacy-safe crash diagnostic bundle for one-click upload to h2o:
/// - Client diagnostics + recent client.log tail (never includes invite code or API keys)
/// - Latest Civ 6 `dumps/<latest>/header.json` (~29 KB crash callstack)
/// - Bounded tails of `Lua.log`, `Database.log`, and `Renderer.log`
pub fn collect_crash_bundle(diagnostics_text: &str, fatal_error: &str) -> Value {
    collect_crash_bundle_from_dirs(diagnostics_text, fatal_error, &civ6_user_data_dirs())
}

pub fn collect_crash_bundle_from_dirs(diagnostics_text: &str, fatal_error: &str, base_dirs: &[PathBuf]) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("client_version".into(), json!(VERSION));
    obj.insert("collected_at_utc".into(), json!(utc_stamp()));
    obj.insert("fatal_error".into(), json!(fatal_error.chars().take(1200).collect::<String>()));
    obj.insert("diagnostics".into(), json!(diagnostics_text.chars().take(32_000).collect::<String>()));

    if let Some((folder, mtime_epoch, header_val)) = find_latest_dump_header(base_dirs) {
        obj.insert("dump_folder".into(), json!(folder));
        obj.insert("dump_mtime_epoch".into(), json!(mtime_epoch));
        obj.insert("header_json".into(), header_val);
    }

    for root in base_dirs {
        let logs = root.join("Logs");
        if !logs.is_dir() {
            continue;
        }
        if !obj.contains_key("lua_log") {
            if let Some(t) = read_tail_capped(&logs.join("Lua.log"), 180, 48 * 1024) {
                obj.insert("lua_log".into(), json!(t));
            }
        }
        if !obj.contains_key("database_log") {
            if let Some(t) = read_tail_capped(&logs.join("Database.log"), 60, 16 * 1024) {
                obj.insert("database_log".into(), json!(t));
            }
        }
        if !obj.contains_key("renderer_log") {
            if let Some(t) = read_head_and_tail_capped(&logs.join("Renderer.log"), 45, 25, 16 * 1024) {
                obj.insert("renderer_log".into(), json!(t));
            }
        }
    }

    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_maps_server_auth_errors() {
        let m = friendly_error("邀请码验证失败 (HTTP 403: {\"ok\": false, \"error\": \"Token quota exhausted\"})");
        assert!(m.starts_with("邀请码的额度已经用完了"), "{m}");
        assert!(m.contains("原始信息：邀请码验证失败"));
        let m = friendly_error("WebSocket upgrade failed: HTTP 429: Concurrent session limit reached for token");
        assert!(m.starts_with("这个邀请码已经有一局正在托管"), "{m}");
        let m = friendly_error("WebSocket upgrade failed: HTTP error: 401 Unauthorized");
        assert!(m.starts_with("邀请码无效"), "{m}");
        let m = friendly_error("WebSocket upgrade failed: HTTP 503: Server at maximum concurrent session capacity");
        assert!(m.starts_with("云端同时在跑的对局已经满了"), "{m}");
        let m = friendly_error("UpstreamBalanceError: DeepSeek Decisions HTTP 402; no retry/fallback: Insufficient Balance");
        assert!(m.contains("群主处理中"), "{m}");
        assert!(m.contains("尽快处理"), "{m}");
        let m = friendly_error("OpenAI Decisions HTTP 429: insufficient_quota");
        assert!(m.contains("群主处理中"), "{m}");
    }

    #[test]
    fn friendly_maps_local_errors_and_keeps_unknown() {
        assert!(friendly_error("RuntimeError: Unsupported GameCore DLL for selected profile; hooks not loaded")
            .starts_with("你的《文明6》版本暂不支持"));
        assert!(friendly_error("FireTuner connect 127.0.0.2:4318 failed: os error 10061")
            .starts_with("连不上游戏的调试接口"));
        assert!(friendly_error("DNS resolve civ6.wangyufeng.org:443 failed: os error 11001")
            .starts_with("连不上云端服务器"));
        assert_eq!(friendly_error("请至少勾选 1 个要托管的电脑文明"), "请至少勾选 1 个要托管的电脑文明");
        // Turn numbers / ids must not be mistaken for HTTP status codes.
        assert_eq!(friendly_error("unit 4013 move failed at turn 401"), "unit 4013 move failed at turn 401");
        // Idempotent: never wraps twice.
        let once = friendly_error("Token expired");
        assert_eq!(friendly_error(&once), once);
    }

    #[test]
    fn report_has_header_extra_lines_and_log_section() {
        let r = build_report(&["服务器：https://example.invalid".to_string()]);
        assert!(r.contains(&format!("客户端版本：v{VERSION}")));
        assert!(r.contains("服务器：https://example.invalid"));
        assert!(r.contains("== 最近日志 =="));
    }
}
