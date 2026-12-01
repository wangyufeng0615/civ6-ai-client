"""Build hardened Windows thin client (`h2o的文明6外接AI（客户端）.exe`) and Ed25519-signed manifest.

Hardening pipeline:
1. Compacts & encrypts all runtime assets (`hooks/*.js`, `hooks/profiles/*.json`,
   `lua_ops/*.lua`, `spectator_ui.html`) into an AES-256-GCM in-memory vault (`_vault.py`)
   inside a temporary staging tree — zero plaintext assets are ever extracted to `%TEMP%`.
2. Compiles the entire `civ6_ai_client` package (including `_vault.py`) into a single
   native x86-64 Windows extension (`civ6_ai_client*.pyd`) via Nuitka + MinGW64 so zero
   `.py`/`.pyc` bytecode for our client code is present in the distributed binary.
3. Wraps the native `.pyd` in a slim, `--optimize 2` PyInstaller onefile bootloader with
   unused stdlib/dev packages excluded, then verifies zero plaintext assets or package `.pyc`
   files exist in the output archive before Ed25519-signing `manifest.json`.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import shutil
import subprocess
import sys
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

REPO_ROOT = Path(__file__).resolve().parent.parent
PKG_DIR = REPO_ROOT / "civ6_ai_client"
sys.path.insert(0, str(REPO_ROOT))

from civ6_ai_client import APP_NAME_ZH, __version__  # noqa: E402
from civ6_ai_client.asset_loader import seal_assets_to_module  # noqa: E402
from civ6_ai_client.updater import canonical_manifest_bytes  # noqa: E402

_HIDDEN_IMPORTS = [
    "frida",
    "cryptography",
    "cryptography.exceptions",
    "cryptography.hazmat.primitives.asymmetric.ed25519",
    "cryptography.hazmat.primitives.ciphers.aead",
    "cryptography.hazmat.primitives.serialization",
    "cffi",
    "_cffi_backend",
    "argparse",
    "base64",
    "collections",
    "contextlib",
    "ctypes",
    "ctypes.wintypes",
    "functools",
    "glob",
    "hashlib",
    "hmac",
    "http",
    "http.server",
    "json",
    "os",
    "pathlib",
    "re",
    "secrets",
    "select",
    "shutil",
    "socket",
    "sqlite3",
    "ssl",
    "struct",
    "subprocess",
    "sys",
    "tempfile",
    "threading",
    "time",
    "typing",
    "urllib",
    "urllib.error",
    "urllib.parse",
    "urllib.request",
    "uuid",
    "webbrowser",
    "zlib",
]

_EXCLUDED_MODULES = [
    "tkinter",
    "_tkinter",
    "unittest",
    "pydoc",
    "doctest",
    "pdb",
    "test",
    "lib2to3",
    "xmlrpc",
    "ftplib",
    "imaplib",
    "poplib",
    "smtplib",
    "telnetlib",
    "pip",
    "setuptools",
    "pkg_resources",
    "nuitka",
    "zstandard",
    "ordered_set",
]


def _collect_protected_assets() -> dict[str, bytes]:
    assets: dict[str, bytes] = {}
    html_file = PKG_DIR / "spectator_ui.html"
    assets["spectator_ui.html"] = html_file.read_bytes()
    for folder, patterns in (
        ("hooks", ("*.js", "profiles/*.json")),
        ("lua_ops", ("*.lua",)),
    ):
        base = PKG_DIR / folder
        for pat in patterns:
            for p in sorted(base.glob(pat)):
                if p.is_file():
                    rel = p.relative_to(PKG_DIR).as_posix()
                    assets[rel] = p.read_bytes()
    return assets


def _compile_native_package(py: str, build_dir: Path) -> Path:
    stage_dir = build_dir / "native_stage"
    native_out = build_dir / "native_out"
    for d in (stage_dir, native_out):
        if d.exists():
            shutil.rmtree(d)
    stage_pkg = stage_dir / "civ6_ai_client"
    stage_pkg.mkdir(parents=True, exist_ok=True)
    native_out.mkdir(parents=True, exist_ok=True)

    for py_file in sorted(PKG_DIR.glob("*.py")):
        shutil.copy2(py_file, stage_pkg / py_file.name)

    assets = _collect_protected_assets()
    print(f"[build] sealing {len(assets)} runtime assets into AES-256-GCM vault...", flush=True)
    (stage_pkg / "_vault.py").write_text(seal_assets_to_module(assets), encoding="utf-8")

    nuitka_cmd = [
        py, "-m", "nuitka",
        "--module", "civ6_ai_client",
        "--include-package=civ6_ai_client",
        "--zig",
        "--assume-yes-for-downloads",
        "--no-pyi-file",
        "--remove-output",
        "--lto=auto",
        f"--output-dir={native_out}",
    ]
    print("[build] compiling civ6_ai_client to native x64 .pyd via Nuitka...", flush=True)
    subprocess.run(nuitka_cmd, check=True, cwd=str(stage_dir))

    pyds = sorted(native_out.glob("civ6_ai_client*.pyd"))
    if len(pyds) != 1:
        raise RuntimeError(f"Expected 1 compiled civ6_ai_client*.pyd in {native_out}, got {pyds}")
    print(f"[build] compiled native extension: {pyds[0].name} ({pyds[0].stat().st_size:,} bytes)", flush=True)
    return pyds[0]


def _verify_no_plaintext_leaks(exe_path: Path) -> None:
    from PyInstaller.archive.readers import CArchiveReader

    reader = CArchiveReader(str(exe_path))
    leaked: list[str] = []
    for name in reader.toc.keys():
        low = str(name).replace("\\", "/").lower()
        if any(low.endswith(ext) for ext in (".js", ".lua", "spectator_ui.html", "steam-26595377.json", "steam-26407122.json")):
            leaked.append(name)
    pyz = reader.open_embedded_archive("PYZ.pyz")
    for mod in pyz.toc.keys():
        if str(mod) == "civ6_ai_client" or str(mod).startswith("civ6_ai_client."):
            leaked.append(f"PYZ:{mod}")
    if leaked:
        raise RuntimeError(f"Hardening check FAILED — leaked plaintext/pyc entries in exe: {leaked}")
    print("[verify] hardening check OK: 0 plaintext assets, 0 civ6_ai_client .pyc entries in exe", flush=True)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Build hardened & signed Windows thin client release")
    ap.add_argument("--version", default=__version__)
    ap.add_argument("--min-required-version", default=__version__)
    ap.add_argument("--release-notes", default="初始测试版本：浅色默认双主题界面、双系统思维监控、原生代码编译防逆向与 DPAPI 本地加密。")
    ap.add_argument("--priv-key", default=str(Path.home() / ".civ6-ai-release-keys" / "ed25519_private.pem"))
    args = ap.parse_args(argv)

    py = sys.executable
    dist_dir = REPO_ROOT / "dist"
    build_dir = REPO_ROOT / "build"
    release_dir = dist_dir / "release"
    release_dir.mkdir(parents=True, exist_ok=True)
    build_dir.mkdir(parents=True, exist_ok=True)

    native_pyd = _compile_native_package(py, build_dir)

    pyi_stage = build_dir / "pyi_stage"
    if pyi_stage.exists():
        shutil.rmtree(pyi_stage)
    pyi_stage.mkdir(parents=True, exist_ok=True)
    entry_py = pyi_stage / "_entry.py"
    entry_py.write_text(
        "import civ6_ai_client.app as _a\nraise SystemExit(_a.main())\n",
        encoding="utf-8",
    )

    exe_base_name = APP_NAME_ZH
    cmd = [
        py, "-m", "PyInstaller",
        "--noconfirm",
        "--clean",
        "--onefile",
        "--noconsole",
        "--optimize", "2",
        "--name", exe_base_name,
        "--distpath", str(dist_dir),
        "--workpath", str(build_dir / "pyi_work"),
        "--specpath", str(pyi_stage),
        "--paths", str(native_pyd.parent),
        "--add-binary", f"{native_pyd};.",
    ]
    for mod in _HIDDEN_IMPORTS:
        cmd.extend(["--hidden-import", mod])
    for mod in _EXCLUDED_MODULES:
        cmd.extend(["--exclude-module", mod])
    cmd.append(str(entry_py))

    print("[build] wrapping native .pyd via slimmed PyInstaller...", flush=True)
    subprocess.run(cmd, check=True, cwd=str(pyi_stage))

    built_exe = dist_dir / f"{exe_base_name}.exe"
    if not built_exe.is_file():
        raise FileNotFoundError(f"Expected PyInstaller output missing: {built_exe}")

    _verify_no_plaintext_leaks(built_exe)

    # Clean older pre-release executables in dist/release if starting clean at 0.0.1
    ascii_name = f"h2o-civ6-ai-client-v{args.version}.exe"
    release_exe = release_dir / ascii_name
    shutil.copy2(built_exe, release_exe)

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
    print(json.dumps({
        "built_exe": str(built_exe),
        "release_exe": str(release_exe),
        "manifest_json": str(mf_path),
        "native_pyd": str(native_pyd),
        "native_pyd_size": native_pyd.stat().st_size,
        "size": len(raw_bytes),
        "sha256": sha256,
    }, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
