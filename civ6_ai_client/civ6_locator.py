"""Dynamic Steam Civilization VI DX11 locator, binary verification, launcher, and local Chinese text extractor.

No personal/work paths or bundled Firaxis localization strings live here. All Chinese game strings are
extracted directly on the user's machine from their installed Steam Civilization VI directory.
"""
from __future__ import annotations

import ctypes
import glob
import hashlib
import json
import os
import re
import sqlite3
import subprocess
import sys
from pathlib import Path
from typing import Any


STEAM_APP_ID = "289070"
EXE_REL = Path("Base") / "Binaries" / "Win64Steam" / "CivilizationVI.exe"
GAMECORE_REL = Path("Base") / "Binaries" / "Win64Steam" / "GameCore_XP2_FinalRelease.dll"

# Tiny UI-only action labels (no Civ 6 database localization content bundled).
_UI_ACTION_ZH = {
    "VICTORY_TECHNOLOGY": "科技胜利",
    "VICTORY_CULTURE": "文化胜利",
    "VICTORY_RELIGIOUS": "宗教胜利",
    "VICTORY_DOMINATION": "征服胜利",
    "VICTORY_CONQUEST": "征服胜利",
    "VICTORY_DIPLOMATIC": "外交胜利",
    "VICTORY_SCORE": "分数胜利",
    "SURPRISE_WAR": "突袭战争",
    "FORMAL_WAR": "正式战争",
    "HOLY_WAR": "圣战",
    "LIBERATION_WAR": "解放战争",
    "RECONQUEST_WAR": "收复战争",
    "PROTECTORATE_WAR": "保护战争",
    "TERRITORIAL_WAR": "领土扩张战争",
    "COLONIAL_WAR": "殖民战争",
    "DIPLOMATIC_DELEGATION": "外交代表团",
    "RESIDENT_EMBASSY": "常驻大使馆",
    "DECLARE_FRIEND": "宣布友好",
    "RENEW_ALLIANCE": "续签同盟",
    "DENOUNCE": "谴责",
}


def _strip_civ_markup(text: str) -> str:
    if not text:
        return ""
    s = re.sub(r"\[ICON_[^\]]+\]\s*", "", str(text))
    s = re.sub(r"\[COLOR[^\]]*\]|\[ENDCOLOR\]", "", s)
    s = re.sub(r"\{[^}]+\}", "", s)
    return s.strip()


def _steam_root_candidates() -> list[Path]:
    candidates: list[Path] = []
    if os.name == "nt":
        try:
            import winreg  # type: ignore

            for root_key, sub in (
                (winreg.HKEY_CURRENT_USER, r"Software\Valve\Steam"),
                (winreg.HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Valve\Steam"),
                (winreg.HKEY_LOCAL_MACHINE, r"SOFTWARE\Valve\Steam"),
            ):
                try:
                    with winreg.OpenKey(root_key, sub) as k:
                        val, _ = winreg.QueryValueEx(k, "SteamPath")
                        if val:
                            candidates.append(Path(val))
                except OSError:
                    pass
        except ImportError:
            pass
    for env_var in ("PROGRAMFILES(X86)", "PROGRAMFILES"):
        base = os.environ.get(env_var)
        if base:
            candidates.append(Path(base) / "Steam")
    seen: set[Path] = set()
    out: list[Path] = []
    for p in candidates:
        rp = p.expanduser()
        if rp not in seen and rp.exists():
            seen.add(rp)
            out.append(rp)
    return out


def _library_folders_from_steam(steam_root: Path) -> list[Path]:
    libs = [steam_root]
    vdf = steam_root / "steamapps" / "libraryfolders.vdf"
    if not vdf.is_file():
        return libs
    try:
        txt = vdf.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return libs
    for m in re.finditer(r'"path"\s+"([^"]+)"', txt):
        raw = m.group(1).replace("\\\\", "\\")
        p = Path(raw)
        if p.exists() and p not in libs:
            libs.append(p)
    return libs


def find_civ6_root() -> Path | None:
    """Locate the local Steam Civilization VI root folder dynamically."""
    env_exe = os.environ.get("CIV6_EXE", "").strip()
    if env_exe:
        p = Path(env_exe).expanduser()
        if p.is_file():
            # ...\Base\Binaries\Win64Steam\CivilizationVI.exe -> 4 levels up
            if len(p.parents) >= 4 and (p.parents[3] / EXE_REL).exists():
                return p.parents[3]
            return p.parent
    for steam_root in _steam_root_candidates():
        for lib in _library_folders_from_steam(steam_root):
            civ_dir = lib / "steamapps" / "common" / "Sid Meier's Civilization VI"
            if (civ_dir / EXE_REL).is_file():
                return civ_dir
    return None


def find_civ6_exe() -> Path | None:
    env_exe = os.environ.get("CIV6_EXE", "").strip()
    if env_exe:
        p = Path(env_exe).expanduser()
        if p.is_file():
            return p
    root = find_civ6_root()
    if root is not None:
        exe = root / EXE_REL
        if exe.is_file():
            return exe
    return None


_TH32CS_SNAPPROCESS = 0x00000002
_INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
_KERNEL32_SNAPSHOT: Any = None


if os.name == "nt":
    from ctypes import wintypes

    class _PROCESSENTRY32W(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", ctypes.c_long),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", ctypes.c_wchar * 260),
        ]


def _get_kernel32_snapshot() -> Any:
    global _KERNEL32_SNAPSHOT
    if _KERNEL32_SNAPSHOT is None:
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
        k32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
        k32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESSENTRY32W)]
        k32.Process32FirstW.restype = wintypes.BOOL
        k32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESSENTRY32W)]
        k32.Process32NextW.restype = wintypes.BOOL
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        k32.CloseHandle.restype = wintypes.BOOL
        _KERNEL32_SNAPSHOT = k32
    return _KERNEL32_SNAPSHOT


def find_civ6_pids() -> list[int]:
    """Return running CivilizationVI.exe DX11 PIDs on Windows via Win32 Toolhelp32 (zero subprocesses)."""
    if os.name != "nt":
        return []
    k32 = _get_kernel32_snapshot()
    snap = k32.CreateToolhelp32Snapshot(_TH32CS_SNAPPROCESS, 0)
    if not snap or snap == _INVALID_HANDLE_VALUE:
        raise OSError(f"CreateToolhelp32Snapshot failed (Win32 error {ctypes.get_last_error()})")
    pids: list[int] = []
    try:
        entry = _PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(_PROCESSENTRY32W)
        ok = k32.Process32FirstW(snap, ctypes.byref(entry))
        while ok:
            if entry.szExeFile.lower() == "civilizationvi.exe":
                pids.append(int(entry.th32ProcessID))
            ok = k32.Process32NextW(snap, ctypes.byref(entry))
    finally:
        k32.CloseHandle(snap)
    return pids


def launch_civ6_dx11(tuner_ip: str = "127.0.0.2") -> subprocess.Popen[Any]:
    exe = find_civ6_exe()
    if exe is None:
        raise FileNotFoundError(
            "Could not locate Steam CivilizationVI.exe (DX11). Set CIV6_EXE to override."
        )
    env = dict(os.environ)
    env["SteamAppId"] = STEAM_APP_ID
    env["SteamGameId"] = STEAM_APP_ID
    flags = 0x00000008 if os.name == "nt" else 0
    return subprocess.Popen([str(exe), "-TunerIP", tuner_ip], cwd=str(exe.parent), env=env, creationflags=flags)


def verify_binary_hashes(profile_path: Path, exe_path: Path, gamecore_path: Path) -> dict[str, Any]:
    expected = json.loads(profile_path.read_text(encoding="utf-8"))
    exe_sha = hashlib.sha256(exe_path.read_bytes()).hexdigest()
    gc_sha = hashlib.sha256(gamecore_path.read_bytes()).hexdigest()
    if exe_sha != expected.get("executable_sha256"):
        raise RuntimeError("CivilizationVI.exe hash does not match verified profile")
    if gc_sha != expected.get("sha256") or gamecore_path.stat().st_size != expected.get("file_size"):
        raise RuntimeError("GameCore_XP2_FinalRelease.dll does not match verified profile")
    return {"executable_sha256": exe_sha, "gamecore_sha256": gc_sha}


def default_cache_dir() -> Path:
    local_app = os.environ.get("LOCALAPPDATA", "")
    if local_app:
        return Path(local_app) / "civ6-ai-client"
    return Path.home() / ".cache" / "civ6-ai-client"


def build_local_zh_dict(civ_root: Path | None = None) -> dict[str, str]:
    """Extract Chinese display strings strictly from the user's own local Civ 6 installation."""
    zh_tags: dict[str, str] = {}
    en_city_tags: dict[str, str] = {}
    local_app = os.environ.get("LOCALAPPDATA", "")
    cache_dir = Path(local_app) / "Firaxis Games" / "Sid Meier's Civilization VI" / "Cache" if local_app else Path()
    loc_db = cache_dir / "DebugLocalization.sqlite"
    gp_db = cache_dir / "DebugGameplay.sqlite"

    if loc_db.is_file():
        try:
            con = sqlite3.connect(str(loc_db))
            for tag, txt in con.execute("SELECT Tag, Text FROM LocalizedText WHERE Language='zh_Hans_CN'"):
                if tag and txt:
                    zh_tags[tag] = _strip_civ_markup(txt)
            for tag, txt in con.execute("SELECT Tag, Text FROM LocalizedText WHERE Language='en_US' AND Tag LIKE 'LOC_CITY_%'"):
                if tag and txt:
                    en_city_tags[tag] = _strip_civ_markup(txt)
            con.close()
        except sqlite3.Error as exc:
            print(f"[zh_dict warn] failed reading DebugLocalization.sqlite: {exc}", file=sys.stderr, flush=True)

    steam_dir = civ_root or find_civ6_root()
    if steam_dir and steam_dir.is_dir():
        xmls = (
            glob.glob(str(steam_dir / "DLC" / "**" / "*Translations*.xml"), recursive=True)
            + glob.glob(str(steam_dir / "DLC" / "**" / "*zh_Hans_CN*.xml"), recursive=True)
        )
        pats = (
            re.compile(r'<Replace\s+Tag="([^"]+)"\s+Language="zh_Hans_CN"[^>]*>\s*<Text>(.*?)</Text>', re.S),
            re.compile(r'<Row\s+Tag="([^"]+)"\s+Language="zh_Hans_CN"[^>]*>\s*<Text>(.*?)</Text>', re.S),
            re.compile(r'<Replace\s+Language="zh_Hans_CN"\s+Tag="([^"]+)"[^>]*>\s*<Text>(.*?)</Text>', re.S),
        )
        for xf in xmls:
            try:
                raw = Path(xf).read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            for pat in pats:
                for tag, val in pat.findall(raw):
                    if tag and val:
                        zh_tags[tag] = _strip_civ_markup(val)
        en_city_xmls = glob.glob(str(steam_dir / "DLC" / "**" / "*CityNames*.xml"), recursive=True)
        en_pat = re.compile(r'<Row\s+Tag="(LOC_CITY_[^"]+)"[^>]*>\s*<Text>(.*?)</Text>', re.S)
        for xf in en_city_xmls:
            try:
                raw = Path(xf).read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            for tag, val in en_pat.findall(raw):
                if tag and val and tag not in en_city_tags:
                    en_city_tags[tag] = _strip_civ_markup(val)

    out: dict[str, str] = dict(_UI_ACTION_ZH)
    for tag, val in zh_tags.items():
        if tag.startswith("LOC_CITY_") or tag.startswith("LOC_GREAT_PERSON_INDIVIDUAL_"):
            out[tag] = val
    for tag, en_val in en_city_tags.items():
        zh_val = zh_tags.get(tag)
        if en_val and zh_val and en_val != zh_val:
            out.setdefault(en_val, zh_val)

    if gp_db.is_file():
        try:
            con = sqlite3.connect(str(gp_db))
            tables = {r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            specs = [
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
            ]
            for tbl, kcol, ncol in specs:
                if tbl not in tables:
                    continue
                for key, name_tag in con.execute(f"SELECT {kcol}, {ncol} FROM {tbl}"):
                    if not key:
                        continue
                    zh = zh_tags.get(name_tag or "") or zh_tags.get(f"LOC_{key}_NAME")
                    if zh:
                        out[key] = zh
            if "Types" in tables:
                for tkey, thash in con.execute("SELECT Type, Hash FROM Types WHERE Type LIKE 'ALLIANCE_%'"):
                    if tkey in out and isinstance(thash, int):
                        out[f"ALLIANCE_HASH:{thash}"] = out[tkey]
            con.close()
        except sqlite3.Error as exc:
            print(f"[zh_dict warn] failed reading DebugGameplay.sqlite: {exc}", file=sys.stderr, flush=True)
    return out


def load_or_build_zh_dict(cache_file: Path | None = None, civ_root: Path | None = None) -> dict[str, str]:
    target = cache_file or (default_cache_dir() / "zh_cache_v1.json")
    if target.is_file():
        try:
            data = json.loads(target.read_text(encoding="utf-8"))
            if isinstance(data, dict) and len(data) >= len(_UI_ACTION_ZH):
                return data
        except (json.JSONDecodeError, OSError) as exc:
            print(f"[zh_dict warn] ignoring corrupt cache {target}: {exc}", file=sys.stderr, flush=True)
    built = build_local_zh_dict(civ_root)
    if len(built) > 200:
        try:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(json.dumps(built, ensure_ascii=False), encoding="utf-8")
        except OSError as exc:
            print(f"[zh_dict warn] failed writing cache {target}: {exc}", file=sys.stderr, flush=True)
    return built
