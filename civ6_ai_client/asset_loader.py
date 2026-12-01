"""In-memory protected asset loader & build-time AES-256-GCM vault generator.

In frozen release builds compiled with Nuitka, `civ6_ai_client._vault` is compiled
directly into native machine code so no plaintext Frida JS hooks, offset profiles,
Lua scripts, or HTML templates are ever extracted to `%TEMP%`.
In source/dev mode (when `_vault` is absent), files are read directly from `package_root()`.
"""
from __future__ import annotations

import functools
import json
import os
import re
import struct
import zlib
from pathlib import Path
from typing import Any

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

from civ6_ai_client import package_root

_VAULT_AAD = b"h2o-civ6-ai-vault-v1"
_LUA_LINE_COMMENT_RE = re.compile(r"^\s*--(?!\[).*$")
_JS_LINE_COMMENT_RE = re.compile(r"^\s*//.*$")


def _normalize_rel(rel_path: str) -> str:
    norm = str(rel_path or "").replace("\\", "/").lstrip("/")
    if not norm or ".." in norm.split("/"):
        raise ValueError(f"Invalid asset path: {rel_path!r}")
    return norm


def _try_import_vault() -> Any | None:
    try:
        from civ6_ai_client import _vault  # type: ignore[attr-defined]
    except ImportError:
        return None
    return _vault


def has_protected_bundle() -> bool:
    return _try_import_vault() is not None


@functools.lru_cache(maxsize=1)
def _load_protected_map() -> dict[str, bytes] | None:
    vault = _try_import_vault()
    if vault is None:
        return None
    return vault.decrypt_all()


def unpack_vault_bytes(
    k1: bytes,
    k2: bytes,
    m1: bytes,
    m2: bytes,
    nonce: bytes,
    ciphertext: bytes,
) -> dict[str, bytes]:
    """Decrypt and unpack the framed, zlib-compressed asset bundle in memory."""
    key = bytes(a ^ b for a, b in zip(k1 + k2, m1 + m2))
    compressed = AESGCM(key).decrypt(nonce, ciphertext, _VAULT_AAD)
    raw = zlib.decompress(compressed)
    if len(raw) < 4:
        raise ValueError("Corrupt protected asset payload")
    (count,) = struct.unpack_from("!I", raw, 0)
    pos = 4
    out: dict[str, bytes] = {}
    for _ in range(count):
        (nlen,) = struct.unpack_from("!H", raw, pos)
        pos += 2
        name = raw[pos : pos + nlen].decode("utf-8")
        pos += nlen
        (dlen,) = struct.unpack_from("!I", raw, pos)
        pos += 4
        out[name] = raw[pos : pos + dlen]
        pos += dlen
    if pos != len(raw):
        raise ValueError("Trailing bytes in protected asset payload")
    return out


def _compact_asset(rel_path: str, raw: bytes) -> bytes:
    low = rel_path.lower()
    if low.endswith(".json"):
        obj = json.loads(raw.decode("utf-8"))
        return json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if low.endswith(".lua"):
        lines = [
            ln.rstrip()
            for ln in raw.decode("utf-8").splitlines()
            if ln.strip() and not _LUA_LINE_COMMENT_RE.match(ln)
        ]
        return ("\n".join(lines) + "\n").encode("utf-8")
    if low.endswith(".js"):
        lines = [
            ln.rstrip()
            for ln in raw.decode("utf-8").splitlines()
            if ln.strip() and not _JS_LINE_COMMENT_RE.match(ln)
        ]
        return ("\n".join(lines) + "\n").encode("utf-8")
    return raw


def seal_assets_to_module(assets: dict[str, bytes]) -> str:
    """Build-time helper: compact, compress, and AES-256-GCM seal assets into `_vault.py` source."""
    parts: list[bytes] = [struct.pack("!I", len(assets))]
    for rel in sorted(assets.keys()):
        norm = _normalize_rel(rel)
        name_b = norm.encode("utf-8")
        data_b = _compact_asset(norm, assets[rel])
        parts.append(struct.pack("!H", len(name_b)))
        parts.append(name_b)
        parts.append(struct.pack("!I", len(data_b)))
        parts.append(data_b)
    compressed = zlib.compress(b"".join(parts), level=9)
    key = os.urandom(32)
    mask = os.urandom(32)
    masked = bytes(a ^ b for a, b in zip(key, mask))
    nonce = os.urandom(12)
    ct = AESGCM(key).encrypt(nonce, compressed, _VAULT_AAD)
    return (
        "from civ6_ai_client.asset_loader import unpack_vault_bytes as _u\n"
        f"_A = {masked[:16]!r}\n"
        f"_B = {masked[16:]!r}\n"
        f"_C = {mask[:16]!r}\n"
        f"_D = {mask[16:]!r}\n"
        f"_N = {nonce!r}\n"
        f"_P = {ct!r}\n"
        "def decrypt_all():\n"
        "    return _u(_A, _B, _C, _D, _N, _P)\n"
    )


@functools.lru_cache(maxsize=64)
def read_asset_bytes(rel_path: str) -> bytes:
    norm = _normalize_rel(rel_path)
    protected = _load_protected_map()
    if protected is not None:
        if norm not in protected:
            raise FileNotFoundError(f"Missing protected asset: {norm}")
        return protected[norm]
    target = package_root() / Path(*norm.split("/"))
    return target.read_bytes()


@functools.lru_cache(maxsize=64)
def read_asset_text(rel_path: str) -> str:
    return read_asset_bytes(rel_path).decode("utf-8")
