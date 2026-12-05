"""Build hardened native Rust Windows thin client (`h2o的文明6外接AI（客户端）.exe`) and Ed25519-signed manifest.

Hardening pipeline:
1. `rust-client/build.rs` compacts, zlib-compresses, and AES-256-GCM seals all 15 runtime
   assets (`assets/hooks/*.js`, `assets/hooks/profiles/*.json`, `assets/lua_ops/*.lua`, `assets/spectator_ui.html`) into
   compile-time machine data with a 4-way XOR-split random key, plus embeds a crisp multi-size
   Win32 `.ico` and PerMonitorV2 DPI-aware manifest directly in the PE resources.
2. `cargo build --release` compiles the entire client into a single native x86-64 Windows GUI
   binary (`windows_subsystem = "windows"`, `lto = "thin"`, `strip = true`, `panic = "abort"`,
   static `/MT` CRT, static `frida-core.lib`, native Edge WebView2 + System Tray).
3. Verifies PE subsystem is WINDOWS_GUI (zero CMD flash), zero plaintext asset strings leaked
   in the executable, then signs `manifest.json` with the offline Ed25519 release key.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

REPO_ROOT = Path(__file__).resolve().parent.parent
RUST_DIR = REPO_ROOT / "rust-client"

# Fields covered by the Ed25519 signature; must match `rust-client/src/updater.rs::canonical_manifest_bytes`.
_MANIFEST_SIGNED_KEYS = ("version", "min_required_version", "url", "sha256", "size", "release_notes_zh")


def _rust_const(name: str) -> str:
    """Read a `pub const NAME: &str = "...";` from `rust-client/src/lib.rs` (single source of truth)."""
    src = (RUST_DIR / "src" / "lib.rs").read_text(encoding="utf-8")
    m = re.search(rf'pub const {name}: &str = "([^"]+)";', src)
    if not m:
        raise RuntimeError(f"{name} not found in rust-client/src/lib.rs")
    return m.group(1)


def canonical_manifest_bytes(manifest: dict[str, object]) -> bytes:
    payload = {k: manifest.get(k) for k in _MANIFEST_SIGNED_KEYS if k in manifest}
    return json.dumps(payload, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def canonical_signed_bytes(doc: dict[str, object]) -> bytes:
    """All fields except `signature`, matching `updater.rs::canonical_manifest_bytes` (used for probe packs)."""
    payload = {k: v for k, v in doc.items() if k != "signature"}
    return json.dumps(payload, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def _previous_min_required(default: str) -> str:
    """Keep the last published floor unless --force-update: most releases should not lock out older clients."""
    prev = REPO_ROOT / "dist" / "release" / "manifest.json"
    try:
        val = str(json.loads(prev.read_text(encoding="utf-8")).get("min_required_version") or "").strip()
    except (OSError, ValueError):
        val = ""
    return val or default


APP_NAME_ZH = _rust_const("APP_NAME_ZH")
__version__ = _rust_const("VERSION")

# Strings unique to our 15 encrypted runtime assets (hooks/*.js, hooks/profiles/*.json,
# lua_ops/*.lua, spectator_ui.html) that must NEVER appear in plaintext inside the release PE.
_FORBIDDEN_PLAINTEXT_MARKERS = (
    b"dealQuoteOffers",
    b"holdGreatPersonAwards",
    b"enablehumandealdialogprobe",
    b"congressWait",
    b"0x3c0e59",
    b"0x3c0719",
    b"4de40abf7c739f53c1f3f825863ace84dc220e5a42d87620e56fceaf3fbd4dc8",
    b"092abfbb2176f8df04b5212f819dc269dd83aea866ff05aaf489904a1ff7c41f",
    b"function CivAIEncode(",
    b"<!doctype html>",
)


def _verify_pe_hardening(exe_path: Path) -> dict[str, object]:
    data = exe_path.read_bytes()
    if data[:2] != b"MZ":
        raise RuntimeError(f"Not a valid PE executable: {exe_path}")
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe_off : pe_off + 4] != b"PE\x00\x00":
        raise RuntimeError("Missing PE header signature")
    opt_off = pe_off + 24
    magic = struct.unpack_from("<H", data, opt_off)[0]
    if magic != 0x20B:
        raise RuntimeError(f"Expected PE32+ (x86-64) magic 0x20B, got 0x{magic:x}")
    subsystem = struct.unpack_from("<H", data, opt_off + 68)[0]
    if subsystem != 2:
        raise RuntimeError(f"Expected WINDOWS_GUI subsystem (2), got {subsystem}")

    leaked = [m.decode("ascii") for m in _FORBIDDEN_PLAINTEXT_MARKERS if m in data]
    if leaked:
        raise RuntimeError(f"Hardening check FAILED — leaked plaintext markers in PE: {leaked}")
    print(
        f"[verify] PE hardening OK: PE32+ WINDOWS_GUI, 0/{len(_FORBIDDEN_PLAINTEXT_MARKERS)} plaintext markers leaked",
        flush=True,
    )
    return {"pe_arch": "x86_64", "subsystem": "WINDOWS_GUI", "leaked_markers": 0}


def _find_cargo() -> str:
    found = shutil.which("cargo")
    if found:
        return found
    for cand in (
        Path(os.environ.get("CARGO_HOME", "")) / "bin" / "cargo.exe",
        Path.home() / ".cargo" / "bin" / "cargo.exe",
    ):
        if cand.is_file():
            return str(cand)
    raise FileNotFoundError("cargo executable not found in PATH or CARGO_HOME")


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Build hardened native Rust Windows thin client release")
    ap.add_argument("--version", default=__version__)
    ap.add_argument(
        "--min-required-version",
        default=None,
        help="Oldest client still allowed to play. Default: keep the previous manifest's value.",
    )
    ap.add_argument(
        "--force-update",
        action="store_true",
        help="Require every client to update to this version (only for protocol-breaking releases).",
    )
    ap.add_argument(
        "--release-notes",
        default="初始测试版本（Rust 原生桌面端）：独立 WebView2 窗口与系统托盘、零黑框弹窗、原生静态编译与内存资源库、DPAPI 加密，并优化弱网通信压缩、高频请求合并与内存回收。",
    )
    ap.add_argument(
        "--priv-key",
        default=os.environ.get(
            "CIV6_RELEASE_PRIV_KEY",
            str(Path.home() / ".civ6-ai-release-keys" / "ed25519_private.pem"),
        ),
    )
    args = ap.parse_args(argv)
    if args.force_update:
        args.min_required_version = args.version
    elif not args.min_required_version:
        args.min_required_version = _previous_min_required(args.version)
    print(f"[build] min_required_version = {args.min_required_version}", flush=True)

    cargo_ver = re.search(r'^version = "([^"]+)"', (RUST_DIR / "Cargo.toml").read_text(encoding="utf-8"), re.M)
    if not cargo_ver or cargo_ver.group(1) != __version__:
        raise RuntimeError(f"Cargo.toml version {cargo_ver and cargo_ver.group(1)} != lib.rs VERSION {__version__}")
    if args.version != __version__:
        raise RuntimeError(f"--version {args.version} != lib.rs VERSION {__version__}; bump rust-client first")

    cargo = _find_cargo()
    env = dict(os.environ)
    cargo_bin = str(Path(cargo).parent)
    if cargo_bin.lower() not in env.get("PATH", "").lower():
        env["PATH"] = f"{cargo_bin};{env.get('PATH', '')}"

    print("[build] compiling native Rust release binary (`cargo build --release`)...", flush=True)
    subprocess.run([cargo, "build", "--release"], check=True, cwd=str(RUST_DIR), env=env)

    rust_exe = RUST_DIR / "target" / "release" / "civ6-ai-client.exe"
    if not rust_exe.is_file():
        raise FileNotFoundError(f"Expected Rust release binary missing: {rust_exe}")

    pe_info = _verify_pe_hardening(rust_exe)

    dist_dir = REPO_ROOT / "dist"
    release_dir = dist_dir / "release"
    release_dir.mkdir(parents=True, exist_ok=True)

    built_exe = dist_dir / f"{APP_NAME_ZH}-v{args.version}.exe"
    built_exe_updated = True
    try:
        shutil.copy2(rust_exe, built_exe)
    except PermissionError:
        built_exe_updated = False
        print(
            f"[warn] {built_exe} is currently running/locked; skipped overwriting local copy (release artifact still written).",
            flush=True,
        )

    ascii_name = f"h2o-civ6-ai-client-v{args.version}.exe"
    release_exe = release_dir / ascii_name
    shutil.copy2(rust_exe, release_exe)

    raw_bytes = release_exe.read_bytes()
    sha256 = hashlib.sha256(raw_bytes).hexdigest()
    manifest = {
        "version": str(args.version),
        "min_required_version": str(args.min_required_version),
        "url": f"/v1/releases/{ascii_name}",
        "sha256": sha256,
        "size": len(raw_bytes),
        "release_notes_zh": str(args.release_notes),
    }

    priv_path = Path(args.priv_key)
    priv = serialization.load_pem_private_key(priv_path.read_bytes(), password=None)
    if not isinstance(priv, Ed25519PrivateKey):
        raise TypeError("Private key must be Ed25519")
    sig = priv.sign(canonical_manifest_bytes(manifest))
    manifest["signature"] = base64.b64encode(sig).decode("ascii")

    mf_path = release_dir / "manifest.json"
    mf_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2), encoding="utf-8")
    print(
        json.dumps(
            {
                "built_exe": str(built_exe),
                "built_exe_updated": built_exe_updated,
                "release_exe": str(release_exe),
                "manifest_json": str(mf_path),
                "size": len(raw_bytes),
                "sha256": sha256,
                **pe_info,
            },
            ensure_ascii=False,
            indent=2,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
