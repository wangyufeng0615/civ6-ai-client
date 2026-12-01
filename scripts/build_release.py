"""Build PyInstaller Windows executable (`h2o的文明6外接AI（客户端）.exe`) and Ed25519-signed manifest."""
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
from civ6_ai_client.updater import canonical_manifest_bytes  # noqa: E402


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Build & sign Windows thin client release")
    ap.add_argument("--version", default=__version__)
    ap.add_argument("--min-required-version", default=__version__)
    ap.add_argument("--release-notes", default="支持动态云端配置、局内可视化选文明、以及签名自动更新。")
    ap.add_argument("--priv-key", default=str(Path.home() / ".civ6-ai-release-keys" / "ed25519_private.pem"))
    args = ap.parse_args(argv)

    py = sys.executable
    dist_dir = REPO_ROOT / "dist"
    build_dir = REPO_ROOT / "build"
    spec_dir = REPO_ROOT / "build"
    release_dir = dist_dir / "release"
    release_dir.mkdir(parents=True, exist_ok=True)

    exe_base_name = APP_NAME_ZH
    cmd = [
        py, "-m", "PyInstaller",
        "--noconfirm",
        "--clean",
        "--onefile",
        "--noconsole",
        "--name", exe_base_name,
        "--distpath", str(dist_dir),
        "--workpath", str(build_dir),
        "--specpath", str(spec_dir),
        "--add-data", f"{PKG_DIR / 'spectator_ui.html'};civ6_ai_client",
        "--add-data", f"{PKG_DIR / 'lua_ops'};civ6_ai_client/lua_ops",
        "--add-data", f"{PKG_DIR / 'hooks'};civ6_ai_client/hooks",
        "--hidden-import", "frida",
        "--hidden-import", "cryptography.hazmat.primitives.asymmetric.ed25519",
        str(PKG_DIR / "app.py"),
    ]
    print("[build] running PyInstaller...", flush=True)
    subprocess.run(cmd, check=True, cwd=str(REPO_ROOT))

    built_exe = dist_dir / f"{exe_base_name}.exe"
    if not built_exe.is_file():
        raise FileNotFoundError(f"Expected PyInstaller output missing: {built_exe}")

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
        "size": len(raw_bytes),
        "sha256": sha256,
    }, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
