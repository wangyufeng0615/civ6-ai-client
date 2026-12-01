"""Local settings store with Windows DPAPI protection for saved invite codes."""
from __future__ import annotations

import base64
import ctypes
import ctypes.wintypes
import json
import os
import sys
from pathlib import Path
from typing import Any

from civ6_ai_client import DEFAULT_SERVER_URL

_DPAPI_PREFIX = "dpapi:"
_DPAPI_ENTROPY = b"h2o-civ6-ai-client-dpapi-v1"
_CRYPTPROTECT_UI_FORBIDDEN = 0x01


class _DATA_BLOB(ctypes.Structure):
    _fields_ = [("cbData", ctypes.wintypes.DWORD), ("pbData", ctypes.POINTER(ctypes.c_byte))]


def _make_blob(data: bytes) -> tuple[_DATA_BLOB, Any]:
    buf = ctypes.create_string_buffer(data, len(data))
    ptr = ctypes.cast(buf, ctypes.POINTER(ctypes.c_byte))
    return _DATA_BLOB(len(data), ptr), buf


def _dpapi_protect(plaintext: str) -> str:
    if not plaintext or os.name != "nt":
        return plaintext
    raw = plaintext.encode("utf-8")
    in_blob, _in_buf = _make_blob(raw)
    ent_blob, _ent_buf = _make_blob(_DPAPI_ENTROPY)
    out_blob = _DATA_BLOB()
    crypt32 = ctypes.windll.crypt32
    kernel32 = ctypes.windll.kernel32
    ok = crypt32.CryptProtectData(
        ctypes.byref(in_blob),
        None,
        ctypes.byref(ent_blob),
        None,
        None,
        _CRYPTPROTECT_UI_FORBIDDEN,
        ctypes.byref(out_blob),
    )
    if not ok:
        raise OSError(f"Windows DPAPI CryptProtectData failed (err={ctypes.GetLastError()})")
    try:
        enc = ctypes.string_at(out_blob.pbData, out_blob.cbData)
    finally:
        kernel32.LocalFree(out_blob.pbData)
    return _DPAPI_PREFIX + base64.b64encode(enc).decode("ascii")


def _dpapi_unprotect(stored: str) -> str:
    if not stored.startswith(_DPAPI_PREFIX):
        return stored
    if os.name != "nt":
        raise OSError("Cannot decrypt Windows DPAPI token on non-Windows platform")
    raw = base64.b64decode(stored[len(_DPAPI_PREFIX) :])
    in_blob, _in_buf = _make_blob(raw)
    ent_blob, _ent_buf = _make_blob(_DPAPI_ENTROPY)
    out_blob = _DATA_BLOB()
    crypt32 = ctypes.windll.crypt32
    kernel32 = ctypes.windll.kernel32
    ok = crypt32.CryptUnprotectData(
        ctypes.byref(in_blob),
        None,
        ctypes.byref(ent_blob),
        None,
        None,
        _CRYPTPROTECT_UI_FORBIDDEN,
        ctypes.byref(out_blob),
    )
    if not ok:
        raise OSError(f"Windows DPAPI CryptUnprotectData failed (err={ctypes.GetLastError()})")
    try:
        dec = ctypes.string_at(out_blob.pbData, out_blob.cbData)
    finally:
        kernel32.LocalFree(out_blob.pbData)
    return dec.decode("utf-8")


def settings_dir() -> Path:
    local_app = os.environ.get("LOCALAPPDATA", "")
    if local_app:
        return Path(local_app) / "h2o-civ6-ai"
    return Path.home() / ".config" / "h2o-civ6-ai"


def settings_path() -> Path:
    return settings_dir() / "settings.json"


def default_settings() -> dict[str, Any]:
    return {
        "server_url": DEFAULT_SERVER_URL,
        "token": "",
        "remember_token": True,
        "map_mode": "fog",
    }


def load_settings(path: Path | None = None) -> dict[str, Any]:
    target = path or settings_path()
    base = default_settings()
    if not target.is_file():
        return base
    raw = json.loads(target.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"Corrupt client settings file {target}")
    for k in base:
        if k in raw:
            base[k] = raw[k]
    stored_tok = str(base.get("token") or "")
    if stored_tok.startswith(_DPAPI_PREFIX):
        try:
            base["token"] = _dpapi_unprotect(stored_tok)
        except Exception as exc:
            print(f"[settings warn] 无法解密本机保存的邀请码（可能更换了系统用户），已要求重新填写：{exc}", file=sys.stderr, flush=True)
            base["token"] = ""
    elif stored_tok and os.name == "nt" and base.get("remember_token", True):
        # Transparently upgrade legacy plaintext token to Windows DPAPI storage
        try:
            save_settings(base, path=target)
        except OSError as exc:
            print(f"[settings warn] 邀请码迁移至 DPAPI 加密保存失败：{exc}", file=sys.stderr, flush=True)
    return base


def save_settings(data: dict[str, Any], path: Path | None = None) -> dict[str, Any]:
    target = path or settings_path()
    merged = default_settings()
    merged.update({k: data[k] for k in merged if k in data})
    if not merged.get("remember_token"):
        persisted = dict(merged, token="")
    else:
        raw_tok = str(merged.get("token") or "")
        persisted = dict(merged, token=_dpapi_protect(raw_tok) if raw_tok else "")
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(persisted, ensure_ascii=False, indent=2), encoding="utf-8")
    if os.name != "nt":
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
    tmp.replace(target)
    return merged
