"""Build and sign a read-only probe pack (`dist/release/probe_pack.json`).

A probe pack lets the server ship changed snapshot Lua probes (`assets/lua_ops/*.lua`, except the
shared `serialization.lua`) and Civ 6 build profiles (`assets/hooks/profiles/*.json`) to existing
clients without a new exe. It is signed with the same offline Ed25519 release key as the update
manifest; clients verify it with the embedded public key, refuse rollbacks, and only apply it when
their version is inside [min_client_version, max_client_version].

Typical use after editing a probe:
    python scripts/build_probe_pack.py
then upload `dist/release/probe_pack.json` in the admin console ("客户端版本发布" tab).

By default the pack targets exactly the current client version (rust-client/src/lib.rs VERSION):
the probes were written against that exe's Rust parsing code. Widen the range only when you know
older/newer clients parse the same output.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import re
import sys
import time
from pathlib import Path

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

sys.path.insert(0, str(Path(__file__).resolve().parent))
from build_release import REPO_ROOT, RUST_DIR, __version__, canonical_signed_bytes  # noqa: E402

PACK_KIND = "civ6-probe-pack"
ASSETS = REPO_ROOT / "assets"
NEVER_PACKED = {"lua_ops/serialization.lua"}
_SAFE_STEM = re.compile(r"^[A-Za-z0-9_-]{1,64}$")


def _current_steam_build() -> str:
    src = (RUST_DIR / "src" / "native_hooks.rs").read_text(encoding="utf-8")
    m = re.search(r'pub const CURRENT_STEAM_BUILD: &str = "([^"]+)";', src)
    if not m:
        raise RuntimeError("CURRENT_STEAM_BUILD not found in native_hooks.rs")
    return m.group(1)


def collect_files() -> dict[str, dict[str, str]]:
    files: dict[str, dict[str, str]] = {}
    for sub, ext in (("lua_ops", ".lua"), ("hooks/profiles", ".json")):
        for p in sorted((ASSETS / sub).glob(f"*{ext}")):
            rel = f"{sub}/{p.name}"
            if rel in NEVER_PACKED or not _SAFE_STEM.fullmatch(p.stem):
                continue
            text = p.read_text(encoding="utf-8")
            if ext == ".json":
                prof = json.loads(text)
                if prof.get("id") != p.stem:
                    raise RuntimeError(f"{rel}: profile id {prof.get('id')!r} must equal file name")
            files[rel] = {"text": text, "sha256": hashlib.sha256(text.encode("utf-8")).hexdigest()}
    return files


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Build and sign a civ6 probe pack")
    ap.add_argument("--min-client-version", default=__version__)
    ap.add_argument("--max-client-version", default=__version__)
    ap.add_argument("--current-steam-build", default=_current_steam_build())
    ap.add_argument("--notes", default="")
    ap.add_argument("--out", default=str(REPO_ROOT / "dist" / "release" / "probe_pack.json"))
    ap.add_argument(
        "--priv-key",
        default=str(Path.home() / ".civ6-ai-release-keys" / "ed25519_private.pem"),
    )
    args = ap.parse_args(argv)

    files = collect_files()
    build = args.current_steam_build
    if f"hooks/profiles/{build}.json" not in files:
        raise RuntimeError(f"No profile for current_steam_build {build}")
    pack: dict[str, object] = {
        "kind": PACK_KIND,
        # Monotonic across machines without shared state: UTC timestamp.
        "pack_version": int(time.strftime("%Y%m%d%H%M%S", time.gmtime())),
        "min_client_version": args.min_client_version,
        "max_client_version": args.max_client_version,
        "current_steam_build": build,
        "notes_zh": args.notes,
        "files": files,
    }
    priv = serialization.load_pem_private_key(Path(args.priv_key).read_bytes(), password=None)
    if not isinstance(priv, Ed25519PrivateKey):
        raise TypeError("Private key must be Ed25519")
    msg = canonical_signed_bytes(pack)
    sig = priv.sign(msg)
    priv.public_key().verify(sig, msg)
    pack["signature"] = base64.b64encode(sig).decode("ascii")

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(pack, ensure_ascii=False), encoding="utf-8")
    print(json.dumps({
        "out": str(out),
        "pack_version": pack["pack_version"],
        "client_range": [args.min_client_version, args.max_client_version],
        "current_steam_build": build,
        "files": sorted(files),
        "bytes": out.stat().st_size,
    }, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
