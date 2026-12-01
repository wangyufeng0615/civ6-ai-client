//! Steam Civilization VI DX11 locator, Win32 Toolhelp32 process scan (zero CMD flashes!),
//! launcher, SHA-256 binary verifier, and local Chinese localization extractor (`winsqlite3.dll`).

use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use winreg::RegKey;

use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

pub const STEAM_APP_ID: &str = "289070";
pub const EXE_REL: &str = r"Base\Binaries\Win64Steam\CivilizationVI.exe";
pub const GAMECORE_REL: &str = r"Base\Binaries\Win64Steam\GameCore_XP2_FinalRelease.dll";

const DETACHED_PROCESS: u32 = 0x0000_0008;

pub fn ui_action_zh_defaults() -> HashMap<String, String> {
    [
        ("VICTORY_TECHNOLOGY", "科技胜利"),
        ("VICTORY_CULTURE", "文化胜利"),
        ("VICTORY_RELIGIOUS", "宗教胜利"),
        ("VICTORY_DOMINATION", "征服胜利"),
        ("VICTORY_CONQUEST", "征服胜利"),
        ("VICTORY_DIPLOMATIC", "外交胜利"),
        ("VICTORY_SCORE", "分数胜利"),
        ("SURPRISE_WAR", "突袭战争"),
        ("FORMAL_WAR", "正式战争"),
        ("HOLY_WAR", "圣战"),
        ("LIBERATION_WAR", "解放战争"),
        ("RECONQUEST_WAR", "收复战争"),
        ("PROTECTORATE_WAR", "保护战争"),
        ("TERRITORIAL_WAR", "领土扩张战争"),
        ("COLONIAL_WAR", "殖民战争"),
        ("DIPLOMATIC_DELEGATION", "外交代表团"),
        ("RESIDENT_EMBASSY", "常驻大使馆"),
        ("DECLARE_FRIEND", "宣布友好"),
        ("RENEW_ALLIANCE", "续签同盟"),
        ("DENOUNCE", "谴责"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

pub fn strip_civ_markup(text: &str) -> String {
    use std::sync::OnceLock;
    if text.is_empty() {
        return String::new();
    }
    if !text.contains('[') && !text.contains('{') {
        return text.trim().to_string();
    }
    static RE_ICON: OnceLock<Regex> = OnceLock::new();
    static RE_COLOR: OnceLock<Regex> = OnceLock::new();
    static RE_BRACE: OnceLock<Regex> = OnceLock::new();
    let re_icon = RE_ICON.get_or_init(|| Regex::new(r"\[ICON_[^\]]+\]\s*").unwrap());
    let re_color = RE_COLOR.get_or_init(|| Regex::new(r"\[COLOR[^\]]*\]|\[ENDCOLOR\]").unwrap());
    let re_brace = RE_BRACE.get_or_init(|| Regex::new(r"\{[^}]+\}").unwrap());
    let s1 = re_icon.replace_all(text, "");
    let s2 = re_color.replace_all(&s1, "");
    let s3 = re_brace.replace_all(&s2, "");
    s3.trim().to_string()
}

fn steam_root_candidates() -> Vec<PathBuf> {
    let mut cands = Vec::new();
    let reg_sources: &[(winreg::HKEY, &str, &str)] = &[
        (HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath"),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Valve\Steam",
            "InstallPath",
        ),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Valve\Steam", "InstallPath"),
    ];
    for &(hive, sub, val_name) in reg_sources {
        if let Ok(key) = RegKey::predef(hive).open_subkey(sub) {
            if let Ok(val) = key.get_value::<String, _>(val_name) {
                if !val.trim().is_empty() {
                    cands.push(PathBuf::from(val));
                }
            }
        }
    }
    for env_var in ["PROGRAMFILES(X86)", "PROGRAMFILES"] {
        if let Ok(base) = std::env::var(env_var) {
            if !base.trim().is_empty() {
                cands.push(PathBuf::from(base).join("Steam"));
            }
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in cands {
        if p.exists() && seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

pub fn library_folders_from_steam(steam_root: &Path) -> Vec<PathBuf> {
    let mut libs = vec![steam_root.to_path_buf()];
    let vdf = steam_root.join("steamapps").join("libraryfolders.vdf");
    if !vdf.is_file() {
        return libs;
    }
    let Ok(txt) = fs::read_to_string(&vdf) else {
        return libs;
    };
    let re = Regex::new(r#""path"\s+"([^"]+)""#).unwrap();
    for cap in re.captures_iter(&txt) {
        let raw = cap[1].replace("\\\\", "\\");
        let p = PathBuf::from(raw);
        if p.exists() && !libs.contains(&p) {
            libs.push(p);
        }
    }
    libs
}

pub fn find_civ6_root() -> Option<PathBuf> {
    if let Ok(env_exe) = std::env::var("CIV6_EXE") {
        let trimmed = env_exe.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                if let Some(root) = p
                    .parent()
                    .and_then(|x| x.parent())
                    .and_then(|x| x.parent())
                    .and_then(|x| x.parent())
                {
                    if root.join(EXE_REL).exists() {
                        return Some(root.to_path_buf());
                    }
                }
                return p.parent().map(|x| x.to_path_buf());
            }
        }
    }
    for steam_root in steam_root_candidates() {
        for lib in library_folders_from_steam(&steam_root) {
            let civ_dir = lib
                .join("steamapps")
                .join("common")
                .join("Sid Meier's Civilization VI");
            if civ_dir.join(EXE_REL).is_file() {
                return Some(civ_dir);
            }
        }
    }
    None
}

pub fn find_civ6_exe() -> Option<PathBuf> {
    if let Ok(env_exe) = std::env::var("CIV6_EXE") {
        let trimmed = env_exe.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let root = find_civ6_root()?;
    let exe = root.join(EXE_REL);
    exe.is_file().then_some(exe)
}

/// Pure Win32 Toolhelp32 scan for running `CivilizationVI.exe` processes (zero subprocesses / zero CMD flashes).
pub fn find_civ6_pids() -> Result<Vec<u32>, String> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return Err("CreateToolhelp32Snapshot failed".to_string());
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut pids = Vec::new();
        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            if name.eq_ignore_ascii_case("civilizationvi.exe") {
                pids.push(entry.th32ProcessID);
            }
            ok = Process32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
        Ok(pids)
    }
}

pub fn launch_civ6_dx11(tuner_ip: &str) -> Result<Child, String> {
    let exe = find_civ6_exe().ok_or_else(|| {
        "未找到本地 Steam《文明6》安装路径（CivilizationVI.exe），请先安装游戏或设置 CIV6_EXE 环境变量。"
            .to_string()
    })?;
    let cwd = exe
        .parent()
        .ok_or_else(|| "Invalid CivilizationVI.exe path".to_string())?;
    Command::new(&exe)
        .args(["-TunerIP", tuner_ip])
        .current_dir(cwd)
        .env("SteamAppId", STEAM_APP_ID)
        .env("SteamGameId", STEAM_APP_ID)
        .creation_flags(DETACHED_PROCESS)
        .spawn()
        .map_err(|e| format!("启动文明6失败: {e}"))
}

pub fn sha256_file(path: &Path) -> Result<(String, u64), String> {
    let data = fs::read(path).map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    let len = data.len() as u64;
    let mut h = Sha256::new();
    h.update(&data);
    Ok((hex::encode(h.finalize()), len))
}

pub fn verify_binary_hashes(
    profile: &serde_json::Value,
    exe_path: &Path,
    gamecore_path: &Path,
) -> Result<(String, String), String> {
    let (exe_sha, _) = sha256_file(exe_path)?;
    let (gc_sha, gc_size) = sha256_file(gamecore_path)?;
    let exp_exe = profile.get("executable_sha256").and_then(|v| v.as_str());
    let exp_gc = profile.get("sha256").and_then(|v| v.as_str());
    let exp_size = profile.get("file_size").and_then(|v| v.as_u64());
    if exp_exe != Some(exe_sha.as_str()) {
        return Err("CivilizationVI.exe hash does not match verified profile".to_string());
    }
    if exp_gc != Some(gc_sha.as_str()) || exp_size != Some(gc_size) {
        return Err("GameCore_XP2_FinalRelease.dll hash does not match verified profile".to_string());
    }
    Ok((exe_sha, gc_sha))
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return PathBuf::from(local).join("civ6-ai-client");
        }
    }
    PathBuf::from(".cache").join("civ6-ai-client")
}

// --- Zero-C-compiler dynamic loader for Windows built-in `winsqlite3.dll` ---

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;

type FnSqliteOpenV2 =
    unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type FnSqliteClose = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnSqlitePrepareV2 = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type FnSqliteStep = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnSqliteColumnText = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type FnSqliteColumnInt64 = unsafe extern "C" fn(*mut c_void, c_int) -> i64;
type FnSqliteFinalize = unsafe extern "C" fn(*mut c_void) -> c_int;

struct WinSqlite {
    lib: *mut c_void,
    open_v2: FnSqliteOpenV2,
    close: FnSqliteClose,
    prepare_v2: FnSqlitePrepareV2,
    step: FnSqliteStep,
    column_text: FnSqliteColumnText,
    column_int64: FnSqliteColumnInt64,
    finalize: FnSqliteFinalize,
}

impl WinSqlite {
    fn load() -> Option<Self> {
        unsafe {
            let lib = LoadLibraryA(b"winsqlite3.dll\0".as_ptr());
            if lib.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let p = GetProcAddress(lib, concat!($name, "\0").as_ptr());
                    if p.is_none() {
                        FreeLibrary(lib);
                        return None;
                    }
                    std::mem::transmute::<_, $ty>(p.unwrap())
                }};
            }
            Some(Self {
                lib,
                open_v2: sym!("sqlite3_open_v2", FnSqliteOpenV2),
                close: sym!("sqlite3_close", FnSqliteClose),
                prepare_v2: sym!("sqlite3_prepare_v2", FnSqlitePrepareV2),
                step: sym!("sqlite3_step", FnSqliteStep),
                column_text: sym!("sqlite3_column_text", FnSqliteColumnText),
                column_int64: sym!("sqlite3_column_int64", FnSqliteColumnInt64),
                finalize: sym!("sqlite3_finalize", FnSqliteFinalize),
            })
        }
    }

    fn query_pairs(&self, db_path: &Path, sql: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(c_path) = CString::new(db_path.to_string_lossy().as_bytes()) else {
            return out;
        };
        let Ok(c_sql) = CString::new(sql) else {
            return out;
        };
        unsafe {
            let mut db: *mut c_void = ptr::null_mut();
            if (self.open_v2)(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, ptr::null())
                != SQLITE_OK
                || db.is_null()
            {
                return out;
            }
            let mut stmt: *mut c_void = ptr::null_mut();
            if (self.prepare_v2)(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) == SQLITE_OK
                && !stmt.is_null()
            {
                while (self.step)(stmt) == SQLITE_ROW {
                    let p0 = (self.column_text)(stmt, 0);
                    let p1 = (self.column_text)(stmt, 1);
                    if !p0.is_null() && !p1.is_null() {
                        let s0 = CStr::from_ptr(p0).to_string_lossy().into_owned();
                        let s1 = CStr::from_ptr(p1).to_string_lossy().into_owned();
                        out.push((s0, s1));
                    }
                }
                (self.finalize)(stmt);
            }
            (self.close)(db);
        }
        out
    }

    fn query_text_i64(&self, db_path: &Path, sql: &str) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        let Ok(c_path) = CString::new(db_path.to_string_lossy().as_bytes()) else {
            return out;
        };
        let Ok(c_sql) = CString::new(sql) else {
            return out;
        };
        unsafe {
            let mut db: *mut c_void = ptr::null_mut();
            if (self.open_v2)(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, ptr::null())
                != SQLITE_OK
                || db.is_null()
            {
                return out;
            }
            let mut stmt: *mut c_void = ptr::null_mut();
            if (self.prepare_v2)(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) == SQLITE_OK
                && !stmt.is_null()
            {
                while (self.step)(stmt) == SQLITE_ROW {
                    let p0 = (self.column_text)(stmt, 0);
                    if !p0.is_null() {
                        let s0 = CStr::from_ptr(p0).to_string_lossy().into_owned();
                        let n1 = (self.column_int64)(stmt, 1);
                        out.push((s0, n1));
                    }
                }
                (self.finalize)(stmt);
            }
            (self.close)(db);
        }
        out
    }

    fn query_single_col(&self, db_path: &Path, sql: &str) -> HashSet<String> {
        let mut out = HashSet::new();
        let Ok(c_path) = CString::new(db_path.to_string_lossy().as_bytes()) else {
            return out;
        };
        let Ok(c_sql) = CString::new(sql) else {
            return out;
        };
        unsafe {
            let mut db: *mut c_void = ptr::null_mut();
            if (self.open_v2)(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, ptr::null())
                != SQLITE_OK
                || db.is_null()
            {
                return out;
            }
            let mut stmt: *mut c_void = ptr::null_mut();
            if (self.prepare_v2)(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) == SQLITE_OK
                && !stmt.is_null()
            {
                while (self.step)(stmt) == SQLITE_ROW {
                    let p0 = (self.column_text)(stmt, 0);
                    if !p0.is_null() {
                        out.insert(CStr::from_ptr(p0).to_string_lossy().into_owned());
                    }
                }
                (self.finalize)(stmt);
            }
            (self.close)(db);
        }
        out
    }
}

impl Drop for WinSqlite {
    fn drop(&mut self) {
        unsafe {
            if !self.lib.is_null() {
                FreeLibrary(self.lib);
            }
        }
    }
}

fn walk_xml_files(dir: &Path, needle1: &str, needle2: Option<&str>, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(dname) = p.file_name().and_then(|s| s.to_str()) {
                if matches!(
                    dname,
                    "ArtDefs" | "Assets" | "Icons" | "Movies" | "Platforms" | "Sounds" | "Audio" | "UI"
                ) {
                    continue;
                }
            }
            walk_xml_files(&p, needle1, needle2, out);
        } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            if name.to_ascii_lowercase().ends_with(".xml")
                && (name.contains(needle1) || needle2.map(|n| name.contains(n)).unwrap_or(false))
            {
                out.push(p);
            }
        }
    }
}

pub fn build_local_zh_dict(civ_root: Option<&Path>) -> HashMap<String, String> {
    let mut zh_tags: HashMap<String, String> = HashMap::new();
    let mut en_city_tags: HashMap<String, String> = HashMap::new();

    let cache_dir = std::env::var("LOCALAPPDATA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|base| {
            PathBuf::from(base)
                .join("Firaxis Games")
                .join("Sid Meier's Civilization VI")
                .join("Cache")
        });

    let sqlite = WinSqlite::load();
    if let (Some(ref dir), Some(ref sq)) = (&cache_dir, &sqlite) {
        let loc_db = dir.join("DebugLocalization.sqlite");
        if loc_db.is_file() {
            for (tag, txt) in sq.query_pairs(
                &loc_db,
                "SELECT Tag, Text FROM LocalizedText WHERE Language='zh_Hans_CN'",
            ) {
                if !tag.is_empty() && !txt.is_empty() {
                    zh_tags.insert(tag, strip_civ_markup(&txt));
                }
            }
            for (tag, txt) in sq.query_pairs(
                &loc_db,
                "SELECT Tag, Text FROM LocalizedText WHERE Language='en_US' AND Tag LIKE 'LOC_CITY_%'",
            ) {
                if !tag.is_empty() && !txt.is_empty() {
                    en_city_tags.insert(tag, strip_civ_markup(&txt));
                }
            }
        }
    }

    let root_owned = civ_root.map(PathBuf::from).or_else(find_civ6_root);
    if let Some(ref steam_dir) = root_owned {
        let dlc_dir = steam_dir.join("DLC");
        if dlc_dir.is_dir() {
            let mut xmls = Vec::new();
            walk_xml_files(&dlc_dir, "Translations", Some("zh_Hans_CN"), &mut xmls);
            let pats = [
                Regex::new(r#"(?s)<Replace\s+Tag="([^"]+)"\s+Language="zh_Hans_CN"[^>]*>\s*<Text>(.*?)</Text>"#).unwrap(),
                Regex::new(r#"(?s)<Row\s+Tag="([^"]+)"\s+Language="zh_Hans_CN"[^>]*>\s*<Text>(.*?)</Text>"#).unwrap(),
                Regex::new(r#"(?s)<Replace\s+Language="zh_Hans_CN"\s+Tag="([^"]+)"[^>]*>\s*<Text>(.*?)</Text>"#).unwrap(),
            ];
            for xf in xmls {
                if let Ok(raw) = fs::read_to_string(&xf) {
                    if !raw.contains("zh_Hans_CN") {
                        continue;
                    }
                    for pat in &pats {
                        for cap in pat.captures_iter(&raw) {
                            let tag = cap[1].to_string();
                            let val = strip_civ_markup(&cap[2]);
                            if !tag.is_empty() && !val.is_empty() {
                                zh_tags.insert(tag, val);
                            }
                        }
                    }
                }
            }
            let mut city_xmls = Vec::new();
            walk_xml_files(&dlc_dir, "CityNames", None, &mut city_xmls);
            let en_pat =
                Regex::new(r#"(?s)<Row\s+Tag="(LOC_CITY_[^"]+)"[^>]*>\s*<Text>(.*?)</Text>"#)
                    .unwrap();
            for xf in city_xmls {
                if let Ok(raw) = fs::read_to_string(&xf) {
                    for cap in en_pat.captures_iter(&raw) {
                        let tag = cap[1].to_string();
                        let val = strip_civ_markup(&cap[2]);
                        if !tag.is_empty() && !val.is_empty() {
                            en_city_tags.entry(tag).or_insert(val);
                        }
                    }
                }
            }
        }
    }

    let mut out = ui_action_zh_defaults();
    for (tag, val) in &zh_tags {
        if tag.starts_with("LOC_CITY_") || tag.starts_with("LOC_GREAT_PERSON_INDIVIDUAL_") {
            out.insert(tag.clone(), val.clone());
        }
    }
    for (tag, en_val) in &en_city_tags {
        if let Some(zh_val) = zh_tags.get(tag) {
            if !en_val.is_empty() && !zh_val.is_empty() && en_val != zh_val {
                out.entry(en_val.clone()).or_insert_with(|| zh_val.clone());
            }
        }
    }

    if let (Some(ref dir), Some(ref sq)) = (&cache_dir, &sqlite) {
        let gp_db = dir.join("DebugGameplay.sqlite");
        if gp_db.is_file() {
            let tables = sq.query_single_col(
                &gp_db,
                "SELECT name FROM sqlite_master WHERE type='table'",
            );
            let specs: &[(&str, &str, &str)] = &[
                ("Civilizations", "CivilizationType", "Name"),
                ("Leaders", "LeaderType", "Name"),
                ("Eras", "EraType", "Name"),
                ("Technologies", "TechnologyType", "Name"),
                ("Civics", "CivicType", "Name"),
                ("Units", "UnitType", "Name"),
                ("Buildings", "BuildingType", "Name"),
                ("Districts", "DistrictType", "Name"),
                ("Projects", "ProjectType", "Name"),
                ("Governments", "GovernmentType", "Name"),
                ("Policies", "PolicyType", "Name"),
                ("Governors", "GovernorType", "Name"),
                ("GovernorPromotions", "GovernorPromotionType", "Name"),
                ("UnitPromotions", "UnitPromotionType", "Name"),
                ("Improvements", "ImprovementType", "Name"),
                ("Beliefs", "BeliefType", "Name"),
                ("Yields", "YieldType", "Name"),
                ("GreatPersonIndividuals", "GreatPersonIndividualType", "Name"),
                ("Resources", "ResourceType", "Name"),
                ("DiplomaticActions", "DiplomaticActionType", "Name"),
                ("Alliances", "AllianceType", "Name"),
                ("CommemorationTypes", "CommemorationType", "CategoryDescription"),
                ("GreatWorks", "GreatWorkType", "Name"),
            ];
            for &(tbl, kcol, ncol) in specs {
                if !tables.contains(tbl) {
                    continue;
                }
                let sql = format!("SELECT {kcol}, {ncol} FROM {tbl}");
                for (key, name_tag) in sq.query_pairs(&gp_db, &sql) {
                    if key.is_empty() {
                        continue;
                    }
                    let fallback = format!("LOC_{key}_NAME");
                    if let Some(zh) = zh_tags.get(&name_tag).or_else(|| zh_tags.get(&fallback)) {
                        out.insert(key, zh.clone());
                    }
                }
            }
            if tables.contains("Types") {
                for (tkey, thash) in sq.query_text_i64(
                    &gp_db,
                    "SELECT Type, Hash FROM Types WHERE Type LIKE 'ALLIANCE_%'",
                ) {
                    if let Some(zh) = out.get(&tkey).cloned() {
                        out.insert(format!("ALLIANCE_HASH:{thash}"), zh);
                    }
                }
            }
        }
    }
    out
}

pub fn load_or_build_zh_dict(
    cache_file: Option<&Path>,
    civ_root: Option<&Path>,
) -> HashMap<String, String> {
    let target = cache_file
        .map(PathBuf::from)
        .unwrap_or_else(|| default_cache_dir().join("zh_cache_v1.json"));
    let min_len = ui_action_zh_defaults().len();
    if target.is_file() {
        if let Ok(raw) = fs::read_to_string(&target) {
            if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&raw) {
                if map.len() >= min_len {
                    return map;
                }
            }
        }
    }
    let built = build_local_zh_dict(civ_root);
    if built.len() > 200 {
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&built) {
            let _ = fs::write(&target, text);
        }
    }
    built
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vdf_parser_hash_fail_closed_and_toolhelp_pids() {
        let dir = std::env::temp_dir().join(format!("civ6_loc_test_{}", uuid::Uuid::new_v4()));
        let steamapps = dir.join("steamapps");
        let alt = dir.join("SteamLib2");
        fs::create_dir_all(&steamapps).unwrap();
        fs::create_dir_all(&alt).unwrap();
        let alt_escaped = alt.to_string_lossy().replace('\\', "\\\\");
        fs::write(
            steamapps.join("libraryfolders.vdf"),
            format!(r#""libraryfolders" {{ "0" {{ "path" "{alt_escaped}" }} }}"#),
        )
        .unwrap();
        let libs = library_folders_from_steam(&dir);
        assert!(libs.contains(&alt));

        let exe = dir.join("CivilizationVI.exe");
        let dll = dir.join("GameCore_XP2_FinalRelease.dll");
        fs::write(&exe, b"exe").unwrap();
        fs::write(&dll, b"dll").unwrap();
        let prof = serde_json::json!({
            "executable_sha256": "deadbeef",
            "sha256": "deadbeef",
            "file_size": 3,
        });
        assert!(verify_binary_hashes(&prof, &exe, &dll).is_err());

        // Win32 Toolhelp32 scan executes cleanly without spawning any subprocess
        let pids = find_civ6_pids().unwrap();
        assert!(pids.len() < 100);

        let _ = fs::remove_dir_all(&dir);
    }
}
