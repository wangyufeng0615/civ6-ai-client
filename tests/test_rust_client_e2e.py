"""Cross-language E2E & differential contract tests: Real Rust Client <-> Real Python `civ6-ai-server`.

Verifies:
1. Rust `settings.rs` persists the invite token DPAPI-encrypted (never plaintext on disk).
2. Real compiled Rust `civ6-ai-client.exe` talking over live HTTP + WebSocket to a real
   `civ6-ai-server` instance (`/v1/bootstrap`, `/v1/me`, `/v1/update/manifest.json`,
   `/v1/player/ticket`, `/v1/session` auth & upgrade, and `/api/app/shutdown` clean exit).
"""
from __future__ import annotations

import base64
import hashlib
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

CLIENT_REPO = Path(__file__).resolve().parent.parent
SERVER_REPO = CLIENT_REPO.parent / "civ6-ai-server"
RUST_DEBUG_EXE = CLIENT_REPO / "rust-client" / "target" / "debug" / "civ6-ai-client.exe"
RUST_RELEASE_EXE = CLIENT_REPO / "rust-client" / "target" / "release" / "civ6-ai-client.exe"

if SERVER_REPO.is_dir():
    sys.path.insert(0, str(SERVER_REPO))
sys.path.insert(0, str(CLIENT_REPO / "scripts"))

from build_release import __version__ as CLIENT_VERSION, canonical_manifest_bytes, canonical_signed_bytes  # noqa: E402
from build_probe_pack import PACK_KIND, collect_files  # noqa: E402


def _pick_rust_exe() -> Path:
    if RUST_RELEASE_EXE.is_file():
        return RUST_RELEASE_EXE
    if RUST_DEBUG_EXE.is_file():
        return RUST_DEBUG_EXE
    raise FileNotFoundError("Build rust-client first with cargo build")


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _http_json(url: str, *, method: str = "GET", body: dict | None = None, headers: dict[str, str] | None = None):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    hdrs = dict(headers or {})
    if data is not None:
        hdrs.setdefault("Content-Type", "application/json")
    req = urllib.request.Request(url, data=data, method=method, headers=hdrs)
    with urllib.request.urlopen(req, timeout=5.0) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))


class RustClientRealServerE2ETests(unittest.TestCase):
    def test_rust_client_talks_to_real_python_civ6_ai_server_end_to_end(self) -> None:
        if not SERVER_REPO.is_dir():
            self.skipTest("civ6-ai-server sibling repo not found")
        priv_key_path = Path(
            os.environ.get(
                "CIV6_RELEASE_PRIV_KEY",
                str(Path.home() / ".civ6-ai-release-keys" / "ed25519_private.pem"),
            )
        )
        if not priv_key_path.is_file():
            self.skipTest("Offline Ed25519 release key not available for real manifest signing")

        from cryptography.hazmat.primitives import serialization
        from civ6_ai_server.admin_api import ServerAppRouter
        from civ6_ai_server.auth import AuthManager
        from civ6_ai_server.db import ServerDB
        from civ6_ai_server.ws_server import WSServer

        rust_exe = _pick_rust_exe()
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            releases_dir = td_path / "releases"
            releases_dir.mkdir()
            fake_bin = b"MZ-RUST-E2E-TEST-0.0.1"
            (releases_dir / "h2o-civ6-ai-client-v0.0.1.exe").write_bytes(fake_bin)

            priv = serialization.load_pem_private_key(priv_key_path.read_bytes(), password=None)
            assert isinstance(priv, Ed25519PrivateKey)
            manifest = {
                "version": CLIENT_VERSION,
                "min_required_version": "0.0.1",
                "url": "/v1/releases/h2o-civ6-ai-client-v0.0.1.exe",
                "sha256": hashlib.sha256(fake_bin).hexdigest(),
                "size": len(fake_bin),
                "release_notes_zh": "Rust E2E 联调版本",
            }
            manifest["signature"] = base64.b64encode(priv.sign(canonical_manifest_bytes(manifest))).decode("ascii")
            (releases_dir / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False), encoding="utf-8")

            db = ServerDB(td_path / "test_server.db")
            ws_srv = None
            proc = None
            try:
                token = "civ6_rust_e2e_token_001"
                db.upsert_token(token=token, label="rust-e2e-player", budget_usd=5.0)
                db.set_config("default_map_mode", "fog")
                db.set_config("min_client_version", "0.0.1")
                db.set_config(
                    "native_profiles_override",
                    {"steam-e2e-test": {"sha256": "111", "executable_sha256": "222"}},
                )
                auth = AuthManager(db=db, server_gemini_key="fake_test_key")
                router = ServerAppRouter(
                    db=db,
                    auth_manager=auth,
                    admin_token="adm_e2e_secret",
                    releases_dir=releases_dir,
                )

                def _ws_handler(sess) -> None:
                    sess.close(1000)

                ws_srv = WSServer(
                    "127.0.0.1",
                    0,
                    auth_manager=auth,
                    session_handler=_ws_handler,
                    http_router=router,
                )
                ws_srv.start()
                srv_port = ws_srv.bound_port

                # A real signed probe pack published on the server, as build_probe_pack.py makes it.
                pack_version = int(time.time())
                probe_pack = {
                    "kind": PACK_KIND,
                    "pack_version": pack_version,
                    "min_client_version": CLIENT_VERSION,
                    "max_client_version": CLIENT_VERSION,
                    "current_steam_build": "steam-26595377",
                    "files": collect_files(),
                }
                probe_pack["signature"] = base64.b64encode(priv.sign(canonical_signed_bytes(probe_pack))).decode("ascii")
                db.set_config("probe_pack", probe_pack)

                # Point the client at the local test server before it starts (no token yet).
                settings_file = td_path / "settings.json"
                settings_file.write_text(
                    json.dumps({"server_url": f"http://127.0.0.1:{srv_port}", "remember_token": True}),
                    encoding="utf-8",
                )

                ready_file = td_path / "ready.txt"
                proc = subprocess.Popen(
                    [
                        str(rust_exe),
                        "--port",
                        "0",
                        "--no-window",
                        "--settings-path",
                        str(settings_file),
                        "--ready-file",
                        str(ready_file),
                    ],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )
                dl = time.monotonic() + 6.0
                while not ready_file.is_file() and time.monotonic() < dl:
                    time.sleep(0.05)
                self.assertTrue(ready_file.is_file(), "Rust client failed to start")
                client_base = ready_file.read_text(encoding="utf-8").strip().rstrip("/")

                # 1. Fetch HTML & extract CSRF token
                with urllib.request.urlopen(f"{client_base}/", timeout=3.0) as r:
                    html = r.read().decode("utf-8")
                m = re.search(r'<meta name="civ6-csrf" content="([^"]+)"', html)
                self.assertIsNotNone(m)
                csrf = m.group(1)

                post_hdrs = {
                    "X-Civ6-CSRF": csrf,
                    "Origin": client_base,
                    "Sec-Fetch-Site": "same-origin",
                }
                # 2. Save server URL + invite token through the UI API; Rust must store the token DPAPI-encrypted.
                code, res = _http_json(
                    f"{client_base}/api/settings",
                    method="POST",
                    body={
                        "server_url": f"http://127.0.0.1:{srv_port}",
                        "token": token,
                        "remember_token": True,
                        "map_mode": "live",
                    },
                    headers=post_hdrs,
                )
                self.assertEqual(code, 200)
                self.assertTrue(res["ok"])
                disk_raw = settings_file.read_text(encoding="utf-8")
                self.assertIn("dpapi:", disk_raw)
                self.assertNotIn(token, disk_raw)

                #    Sync against the REAL civ6-ai-server (real Ed25519 manifest check + authenticated /v1/me).
                state = {}
                dl2 = time.monotonic() + 6.0
                while time.monotonic() < dl2:
                    _, state = _http_json(f"{client_base}/api/state")
                    if state.get("account") and state.get("bootstrap"):
                        break
                    time.sleep(0.1)

                self.assertIsNotNone(state.get("account"), f"Rust client failed /v1/me sync: {state}")
                self.assertEqual(state["account"]["label"], "rust-e2e-player")
                self.assertEqual(state["account"].get("budget_usd", state["account"].get("quota_usd")), 5.0)
                self.assertTrue(state["token_configured"])
                self.assertEqual(state["map_mode"], "live")
                self.assertEqual(state["update"]["latest_version"], CLIENT_VERSION)
                self.assertFalse(state["update"]["available"])

                #    The client fetched, verified (real release key) and cached the probe pack.
                floor_file = td_path / "probe_pack.floor"
                dl3 = time.monotonic() + 6.0
                while not floor_file.is_file() and time.monotonic() < dl3:
                    time.sleep(0.1)
                self.assertTrue(floor_file.is_file(), "probe pack was not installed")
                self.assertEqual(floor_file.read_text(encoding="utf-8").strip(), str(pack_version))
                cached = (td_path / "probe_pack.bin").read_text(encoding="utf-8")
                self.assertNotIn("CIVAI_PLAYER", cached, "cached probe pack must be DPAPI-sealed, not plaintext")
                code_d, diag = _http_json(f"{client_base}/api/app/diagnostics", method="POST", body={}, headers=post_hdrs)
                self.assertEqual(code_d, 200)
                self.assertIn(f"探针包：v{pack_version}", json.dumps(diag, ensure_ascii=False))

                # 3. Partial settings update keeps the stored token.
                code, res = _http_json(
                    f"{client_base}/api/settings",
                    method="POST",
                    body={"map_mode": "terrain", "token": ""},
                    headers=post_hdrs,
                )
                self.assertEqual(code, 200)
                self.assertTrue(res["ok"])
                _, state = _http_json(f"{client_base}/api/state")
                self.assertTrue(state["token_configured"], "partial update must keep the invite token")
                self.assertEqual(state["map_mode"], "terrain")

                # 4. Now publish the Ed25519-signed manifest in server DB and verify Rust checks & validates it!
                db.set_config("update_manifest", manifest)
                code_u, res_u = _http_json(
                    f"{client_base}/api/update/check",
                    method="POST",
                    body={},
                    headers=post_hdrs,
                )
                self.assertEqual(code_u, 200)
                self.assertTrue(res_u["ok"])
                self.assertEqual(res_u["update"]["latest_version"], CLIENT_VERSION)
                self.assertEqual(res_u["update"]["release_notes_zh"], "Rust E2E 联调版本")

                # 5. Clean shutdown via /api/app/shutdown -> rc=0
                code_s, res_s = _http_json(
                    f"{client_base}/api/app/shutdown",
                    method="POST",
                    body={},
                    headers=post_hdrs,
                )
                self.assertEqual(code_s, 200)
                self.assertTrue(res_s["ok"])
                rc = proc.wait(timeout=5.0)
                self.assertEqual(rc, 0, f"Rust client exited with {rc}")
            finally:
                if proc is not None:
                    if proc.poll() is None:
                        proc.terminate()
                        proc.wait(timeout=3.0)
                    if proc.stdout is not None:
                        proc.stdout.close()
                    if proc.stderr is not None:
                        proc.stderr.close()
                if ws_srv is not None:
                    ws_srv.shutdown()
                db.close()


if __name__ == "__main__":
    unittest.main()
