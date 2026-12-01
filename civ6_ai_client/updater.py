"""Ed25519 signed manifest verification and atomic Windows self-updater."""
from __future__ import annotations

import base64
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

from civ6_ai_client import __version__

# Public verification key only (private signing key lives strictly offline).
PUBLIC_KEY_B64 = "iWTCEyI35V4Y7sVJWcJIygvEaPXrxPO10e7IzE+Z3D8="
_MANIFEST_SIGNED_KEYS = ("version", "min_required_version", "url", "sha256", "size", "release_notes_zh")


def parse_semver(ver: str) -> tuple[int, ...]:
    cleaned = str(ver or "").strip().lstrip("vV")
    parts: list[int] = []
    for seg in cleaned.split("."):
        digits = ""
        for ch in seg:
            if ch.isdigit():
                digits += ch
            else:
                break
        if digits:
            parts.append(int(digits))
    return tuple(parts or [0])


def canonical_manifest_bytes(manifest: dict[str, Any]) -> bytes:
    payload = {k: manifest.get(k) for k in _MANIFEST_SIGNED_KEYS if k in manifest}
    return json.dumps(payload, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def verify_manifest_signature(manifest: dict[str, Any], public_key_b64: str = PUBLIC_KEY_B64) -> None:
    if not isinstance(manifest, dict):
        raise ValueError("Update manifest must be a JSON object")
    sig_b64 = str(manifest.get("signature") or "").strip()
    if not sig_b64:
        raise ValueError("Update manifest lacks Ed25519 signature")
    pub_raw = base64.b64decode(public_key_b64)
    sig_raw = base64.b64decode(sig_b64)
    pub = Ed25519PublicKey.from_public_bytes(pub_raw)
    try:
        pub.verify(sig_raw, canonical_manifest_bytes(manifest))
    except InvalidSignature as exc:
        raise ValueError("Update manifest Ed25519 signature verification failed") from exc


def normalize_http_base(server_url: str) -> str:
    raw = str(server_url or "").strip().rstrip("/")
    if raw.startswith("wss://"):
        raw = "https://" + raw[6:]
    elif raw.startswith("ws://"):
        raw = "http://" + raw[5:]
    if not raw.startswith(("http://", "https://")):
        raise ValueError(f"Unsupported server URL: {server_url!r}")
    parsed = urllib.parse.urlsplit(raw)
    return f"{parsed.scheme}://{parsed.netloc}"


def fetch_json(url: str, *, headers: dict[str, str] | None = None, timeout: float = 10.0) -> dict[str, Any]:
    req = urllib.request.Request(url, method="GET", headers=headers or {})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read(1_048_576).decode("utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"Unexpected non-object JSON from {url}")
    return data


def check_for_update(
    server_url: str,
    *,
    current_version: str = __version__,
    min_client_version: str | None = None,
    public_key_b64: str = PUBLIC_KEY_B64,
    timeout: float = 10.0,
) -> dict[str, Any]:
    base = normalize_http_base(server_url)
    mf = fetch_json(f"{base}/v1/update/manifest.json", timeout=timeout)
    cur_t = parse_semver(current_version)
    min_t = parse_semver(min_client_version) if min_client_version else (0,)
    required = bool(min_client_version and cur_t < min_t)

    if mf.get("available") is False or not mf.get("version"):
        return {
            "available": False,
            "required": required,
            "current_version": current_version,
            "latest_version": current_version,
            "release_notes_zh": "",
            "manifest": None,
        }

    verify_manifest_signature(mf, public_key_b64=public_key_b64)
    latest = str(mf["version"])
    mf_min = str(mf.get("min_required_version") or "").strip()
    if mf_min and cur_t < parse_semver(mf_min):
        required = True
    available = parse_semver(latest) > cur_t
    return {
        "available": available,
        "required": required,
        "current_version": current_version,
        "latest_version": latest,
        "release_notes_zh": str(mf.get("release_notes_zh") or ""),
        "manifest": mf,
    }


def download_verified_update(
    manifest: dict[str, Any],
    dest_path: Path,
    *,
    server_url: str | None = None,
    public_key_b64: str = PUBLIC_KEY_B64,
    timeout: float = 120.0,
) -> Path:
    verify_manifest_signature(manifest, public_key_b64=public_key_b64)
    raw_url = str(manifest.get("url") or "").strip()
    if raw_url.startswith("/") and server_url:
        dl_url = normalize_http_base(server_url) + raw_url
    else:
        dl_url = raw_url
    if not dl_url.startswith(("https://", "http://")):
        raise ValueError(f"Invalid update download URL: {dl_url!r}")

    expected_sha = str(manifest.get("sha256") or "").strip().lower()
    expected_size = int(manifest.get("size") or 0)
    if len(expected_sha) != 64 or expected_size <= 0:
        raise ValueError("Invalid expected sha256 or size in manifest")

    staging = dest_path.with_name(dest_path.name + ".new")
    hasher = hashlib.sha256()
    total = 0
    try:
        with urllib.request.urlopen(dl_url, timeout=timeout) as resp, staging.open("wb") as out:
            while chunk := resp.read(65536):
                out.write(chunk)
                hasher.update(chunk)
                total += len(chunk)
        if total != expected_size:
            raise ValueError(f"Downloaded size mismatch: got {total}, expected {expected_size}")
        got_sha = hasher.hexdigest().lower()
        if got_sha != expected_sha:
            raise ValueError(f"Downloaded SHA-256 mismatch: got {got_sha}, expected {expected_sha}")
        return staging
    except Exception:
        if staging.exists():
            staging.unlink(missing_ok=True)
        raise


def apply_update_and_restart(manifest: dict[str, Any], *, server_url: str | None = None) -> None:
    """Download, verify, atomically swap the frozen Windows executable, and relaunch."""
    if not getattr(sys, "frozen", False):
        raise RuntimeError("当前为源码运行模式，无法自动覆盖 .exe；请直接拉取最新源码运行。")
    target_exe = Path(sys.executable).resolve()
    staged = download_verified_update(manifest, target_exe, server_url=server_url)
    backup_exe = target_exe.with_name(target_exe.name + ".bak")
    pid = os.getpid()

    bat = (
        "@echo off\r\n"
        "setlocal\r\n"
        f":wait_exit\r\n"
        f"tasklist /FI \"PID eq {pid}\" 2>NUL | find /I \"{pid}\" >NUL\r\n"
        "if not errorlevel 1 (\r\n"
        "  timeout /t 1 /nobreak >NUL\r\n"
        "  goto wait_exit\r\n"
        ")\r\n"
        f"if exist \"{backup_exe}\" del /f /q \"{backup_exe}\"\r\n"
        f"move /y \"{target_exe}\" \"{backup_exe}\" >NUL\r\n"
        "if errorlevel 1 exit /b 1\r\n"
        f"move /y \"{staged}\" \"{target_exe}\" >NUL\r\n"
        "if errorlevel 1 (\r\n"
        f"  move /y \"{backup_exe}\" \"{target_exe}\" >NUL\r\n"
        "  exit /b 1\r\n"
        ")\r\n"
        f"del /f /q \"{backup_exe}\" >NUL 2>&1\r\n"
        f"start \"\" \"{target_exe}\"\r\n"
        "del \"%~f0\" >NUL 2>&1\r\n"
    )
    fd, cmd_path = tempfile.mkstemp(prefix="civ6ai-update-", suffix=".cmd")
    os.close(fd)
    Path(cmd_path).write_text(bat, encoding="utf-8")
    flags = 0x00000008 | 0x08000000  # DETACHED_PROCESS | CREATE_NO_WINDOW
    subprocess.Popen(["cmd.exe", "/c", cmd_path], creationflags=flags)
    os._exit(0)
