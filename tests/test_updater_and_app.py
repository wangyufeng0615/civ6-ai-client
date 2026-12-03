"""Tests for Ed25519 signed auto-updater, settings store, runtime profile overrides, and desktop console."""
from __future__ import annotations

import base64
import hashlib
import http.client
import json
import re
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

from civ6_ai_client import __version__
from civ6_ai_client.app import DesktopController
from civ6_ai_client.local_spectator import SpectatorState, start_spectator_server
from civ6_ai_client.native_hooks import register_runtime_profile_overrides, resolve_build_profile
from civ6_ai_client.settings import load_settings, save_settings
from civ6_ai_client.updater import (
    canonical_manifest_bytes,
    check_for_update,
    download_verified_update,
    verify_manifest_signature,
)


def _sign_manifest(manifest: dict, priv: Ed25519PrivateKey) -> dict:
    out = dict(manifest)
    sig = priv.sign(canonical_manifest_bytes(out))
    out["signature"] = base64.b64encode(sig).decode("ascii")
    return out


class UpdaterAndAppTests(unittest.TestCase):
    def test_ed25519_signature_and_sha256_verification(self) -> None:
        priv = Ed25519PrivateKey.generate()
        pub_b64 = base64.b64encode(priv.public_key().public_bytes_raw()).decode("ascii")
        payload = b"MZ-FAKE-CLIENT-BINARY-0.3.0"
        mf = _sign_manifest(
            {
                "version": "0.3.0",
                "min_required_version": "0.2.0",
                "url": "/v1/releases/app-0.3.0.exe",
                "sha256": hashlib.sha256(payload).hexdigest(),
                "size": len(payload),
                "release_notes_zh": "新增功能",
            },
            priv,
        )
        verify_manifest_signature(mf, public_key_b64=pub_b64)

        tampered = dict(mf, sha256="0" * 64)
        with self.assertRaisesRegex(ValueError, "signature"):
            verify_manifest_signature(tampered, public_key_b64=pub_b64)

        with mock.patch("civ6_ai_client.updater.fetch_json", return_value=mf):
            res = check_for_update("https://civ6.wangyufeng.org", current_version="0.2.0", public_key_b64=pub_b64)
            self.assertTrue(res["available"])
            self.assertFalse(res["required"])
            self.assertEqual(res["latest_version"], "0.3.0")

        with TemporaryDirectory() as td:
            dest = Path(td) / "app.exe"

            class _FakeResp:
                def __init__(self, data: bytes):
                    self._pos = 0
                    self._data = data

                def read(self, n: int = -1) -> bytes:
                    if self._pos >= len(self._data):
                        return b""
                    chunk = self._data[self._pos :] if n < 0 else self._data[self._pos : self._pos + n]
                    self._pos += len(chunk)
                    return chunk

                def __enter__(self):
                    return self

                def __exit__(self, *args):
                    return False

            with mock.patch("urllib.request.urlopen", return_value=_FakeResp(payload)):
                staged = download_verified_update(mf, dest, server_url="https://civ6.wangyufeng.org", public_key_b64=pub_b64)
                self.assertTrue(staged.exists())
                self.assertEqual(staged.read_bytes(), payload)

            # Corrupt bytes must fail SHA-256 check and clean up staging file
            bad_bytes = b"X" * len(payload)
            with mock.patch("urllib.request.urlopen", return_value=_FakeResp(bad_bytes)):
                with self.assertRaisesRegex(ValueError, "SHA-256"):
                    download_verified_update(mf, dest, server_url="https://civ6.wangyufeng.org", public_key_b64=pub_b64)
                self.assertFalse(staged.exists())

    def test_settings_profile_override_and_desktop_console_api(self) -> None:
        with TemporaryDirectory() as td:
            cfg_path = Path(td) / "settings.json"
            save_settings({"server_url": "https://example.org", "token": "civ6_abc12345"}, cfg_path)
            loaded = load_settings(cfg_path)
            self.assertEqual(loaded["token"], "civ6_abc12345")

            register_runtime_profile_overrides({"steam-hotfix-999": {"sha256": "abc", "executable_sha256": "def"}})
            prof = resolve_build_profile("steam-hotfix-999")
            self.assertEqual(prof["sha256"], "abc")

            st = SpectatorState(zh_map={"CIVILIZATION_ROME": "罗马", "LEADER_TRAJAN": "图拉真"})
            with mock.patch("civ6_ai_client.app.load_settings", return_value=loaded):
                ctrl = DesktopController(st)
            httpd, _, _ = start_spectator_server("127.0.0.1", 0, st, action_handler=ctrl.handle_action)
            try:
                port = httpd.server_address[1]
                csrf = httpd.csrf_token
                with mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[]):
                    req = urllib.request.Request(
                        f"http://127.0.0.1:{port}/api/game/refresh",
                        method="POST",
                        data=b"{}",
                        headers={
                            "Content-Type": "application/json",
                            "X-Civ6-CSRF": csrf,
                            "Origin": f"http://127.0.0.1:{port}",
                            "Sec-Fetch-Site": "same-origin",
                        },
                    )
                    with urllib.request.urlopen(req, timeout=2.0) as r:
                        data = json.loads(r.read().decode("utf-8"))
                        self.assertTrue(data["ok"])
                        self.assertEqual(data["game"]["status"], "not_running")
            finally:
                httpd.shutdown()
                httpd.server_close()

    def test_version_settings_preserve_token_and_portal_url_guard(self) -> None:
        self.assertEqual(__version__, "0.0.2")
        with TemporaryDirectory() as td:
            cfg_path = Path(td) / "settings.json"
            initial = {"server_url": "https://example.org", "token": "civ6_saved_token_1", "remember_token": True, "map_mode": "fog"}
            save_settings(initial, cfg_path)
            st = SpectatorState(zh_map={})
            with mock.patch("civ6_ai_client.app.load_settings", return_value=dict(initial)):
                ctrl = DesktopController(st)

            # Updating map_mode with empty or omitted token must preserve saved token
            with mock.patch.object(ctrl, "sync_server_state", return_value={"bootstrap": {}, "account": {"label": "ok"}, "update": {}}), \
                 mock.patch("civ6_ai_client.app.save_settings") as mock_save:
                ctrl.handle_action("/api/settings", {"map_mode": "terrain", "token": ""})
                self.assertEqual(ctrl.settings["token"], "civ6_saved_token_1")
                self.assertEqual(ctrl.settings["map_mode"], "terrain")
                mock_save.assert_called_once()

                # Explicit clear_token clears token
                ctrl.handle_action("/api/settings", {"clear_token": True})
                self.assertEqual(ctrl.settings["token"], "")

            # /api/portal/open rejects non-/auth/ticket?t= login URLs
            ctrl.settings["token"] = "civ6_saved_token_1"

            class _FakeTicketResp:
                def __init__(self, payload: dict):
                    self._raw = json.dumps(payload).encode("utf-8")

                def read(self, _n: int = -1) -> bytes:
                    return self._raw

                def __enter__(self):
                    return self

                def __exit__(self, *args):
                    return False

            with mock.patch("urllib.request.urlopen", return_value=_FakeTicketResp({"login_url": "//evil.example/steal"})):
                with self.assertRaisesRegex(RuntimeError, "有效登录地址"):
                    ctrl.handle_action("/api/portal/open", {})

            with mock.patch("urllib.request.urlopen", return_value=_FakeTicketResp({"login_url": "/auth/ticket?t=tkt_123"})), \
                 mock.patch("webbrowser.open") as mock_open:
                res = ctrl.handle_action("/api/portal/open", {})
                self.assertTrue(res["ok"])
                mock_open.assert_called_once_with("https://example.org/auth/ticket?t=tkt_123")

    def test_local_spectator_csrf_dns_rebinding_csp_and_304_revision(self) -> None:
        st = SpectatorState(zh_map={"CIVILIZATION_ROME": "罗马"})
        httpd, _, _ = start_spectator_server("127.0.0.1", 0, st, action_handler=lambda p, d: {"ok": True, "path": p, "echo": d})
        try:
            port = httpd.server_address[1]
            csrf = httpd.csrf_token
            base = f"http://127.0.0.1:{port}"

            # 1. HTML serves per-request CSP nonce + CSRF meta + strict security headers + no-store
            with urllib.request.urlopen(f"{base}/", timeout=2.0) as r1, urllib.request.urlopen(f"{base}/", timeout=2.0) as r2:
                self.assertEqual(r1.status, 200)
                html1 = r1.read().decode("utf-8")
                html2 = r2.read().decode("utf-8")
                csp1 = r1.headers.get("Content-Security-Policy", "")
                csp2 = r2.headers.get("Content-Security-Policy", "")
                m1 = re.search(r"script-src 'nonce-([^']+)'", csp1)
                m2 = re.search(r"script-src 'nonce-([^']+)'", csp2)
                self.assertIsNotNone(m1)
                self.assertIsNotNone(m2)
                self.assertNotEqual(m1.group(1), m2.group(1))
                self.assertNotIn("__CSP_NONCE__", html1)
                self.assertNotIn("__LOCAL_CSRF__", html1)
                self.assertIn(f'nonce="{m1.group(1)}"', html1)
                self.assertIn(f'nonce="{m2.group(1)}"', html2)
                self.assertIn(f'content="{csrf}"', html1)
                self.assertIn("default-src 'none'", csp1)
                self.assertIn("frame-ancestors 'none'", csp1)
                self.assertEqual(r1.headers.get("X-Frame-Options"), "DENY")
                self.assertEqual(r1.headers.get("Referrer-Policy"), "no-referrer")
                self.assertEqual(r1.headers.get("Cache-Control"), "no-store")
                self.assertIn("camera=()", r1.headers.get("Permissions-Policy", ""))

            # 2. DNS rebinding protection: invalid Host rejected on GET and POST
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2.0)
            try:
                conn.request("GET", "/api/state", headers={"Host": f"evil.example:{port}"})
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 403)
            finally:
                conn.close()

            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=2.0)
            try:
                conn.request(
                    "POST",
                    "/api/game/refresh",
                    body=b"{}",
                    headers={
                        "Host": f"evil.example:{port}",
                        "Content-Type": "application/json",
                        "X-Civ6-CSRF": csrf,
                    },
                )
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 403)
            finally:
                conn.close()

            # 3. Cross-site Origin, Sec-Fetch-Site, wrong Content-Type, and missing/bad CSRF rejected
            bad_cases = [
                ("GET", "/api/state", None, {"Origin": "https://evil.example"}, 403),
                ("GET", "/api/state", None, {"Sec-Fetch-Site": "cross-site"}, 403),
                ("POST", "/api/test", b"{}", {"Content-Type": "text/plain", "X-Civ6-CSRF": csrf}, 415),
                ("POST", "/api/test", b"{}", {"Content-Type": "application/json"}, 403),
                ("POST", "/api/test", b"{}", {"Content-Type": "application/json", "X-Civ6-CSRF": "wrong"}, 403),
                ("POST", "/api/test", b"{}", {"Content-Type": "application/json", "X-Civ6-CSRF": csrf, "Origin": "http://127.0.0.1:9999"}, 403),
            ]
            for method, path, body, hdrs, expected_code in bad_cases:
                req = urllib.request.Request(f"{base}{path}", method=method, data=body, headers=hdrs)
                with self.assertRaises(urllib.error.HTTPError) as cm:
                    urllib.request.urlopen(req, timeout=2.0)
                self.assertEqual(cm.exception.code, expected_code, f"Failed for {method} {path} {hdrs}")
                cm.exception.close()

            # 4. State revision, update_control dedup, ETag & 304 (If-None-Match & ?since_rev=)
            with urllib.request.urlopen(f"{base}/api/state", timeout=2.0) as r:
                self.assertEqual(r.status, 200)
                etag1 = r.headers.get("ETag")
                d1 = json.loads(r.read().decode("utf-8"))
                rev1 = d1["rev"]
                self.assertEqual(etag1, f'"rev-{rev1}"')

            # Identical update_control must NOT bump rev
            st.update_control(game={"status": "not_running", "turn": None, "game_id": None, "players": []})
            req_inm = urllib.request.Request(f"{base}/api/state", headers={"If-None-Match": etag1})
            with self.assertRaises(urllib.error.HTTPError) as cm304:
                urllib.request.urlopen(req_inm, timeout=2.0)
            self.assertEqual(cm304.exception.code, 304)
            cm304.exception.close()

            with self.assertRaises(urllib.error.HTTPError) as cm304_qs:
                urllib.request.urlopen(f"{base}/api/state?since_rev={rev1}", timeout=2.0)
            self.assertEqual(cm304_qs.exception.code, 304)
            cm304_qs.exception.close()

            # Invalid since_rev returns 400
            for bad_q in ("since_rev=abc", "since_rev=-1"):
                with self.assertRaises(urllib.error.HTTPError) as cm400:
                    urllib.request.urlopen(f"{base}/api/state?{bad_q}", timeout=2.0)
                self.assertEqual(cm400.exception.code, 400)
                cm400.exception.close()

            # Push mutates state -> bumps rev & unifies human role_zh to "玩家自己"
            st.push(
                {
                    "kind": "scoreboard",
                    "turn": 1,
                    "players": [{"id": 0, "civ": "CIVILIZATION_ROME", "is_human": True, "score": 42}],
                }
            )
            req_after = urllib.request.Request(f"{base}/api/state", headers={"If-None-Match": etag1})
            with urllib.request.urlopen(req_after, timeout=2.0) as r_new:
                self.assertEqual(r_new.status, 200)
                d2 = json.loads(r_new.read().decode("utf-8"))
                self.assertGreater(d2["rev"], rev1)
                self.assertEqual(r_new.headers.get("ETag"), f'"rev-{d2["rev"]}"')
                self.assertEqual(d2["players"][0]["role_zh"], "玩家自己")
        finally:
            httpd.shutdown()
            httpd.server_close()

    def test_dpapi_token_encryption_vault_and_updater_https_hardening(self) -> None:
        import os
        import tempfile
        import time
        from cryptography.exceptions import InvalidTag
        from cryptography.hazmat.primitives import serialization
        from civ6_ai_client.asset_loader import seal_assets_to_module, unpack_vault_bytes
        from civ6_ai_client.settings import load_settings, save_settings
        from civ6_ai_client.updater import apply_update_and_restart, canonical_manifest_bytes, download_verified_update

        # 1. Windows DPAPI encrypts saved invite code on disk and migrates legacy plaintext
        with tempfile.TemporaryDirectory() as td:
            cfg_p = Path(td) / "settings.json"
            save_settings({"token": "civ6_my_secret_invite", "remember_token": True}, path=cfg_p)
            raw_text = cfg_p.read_text(encoding="utf-8")
            if os.name == "nt":
                self.assertNotIn("civ6_my_secret_invite", raw_text)
                self.assertIn("dpapi:", raw_text)
            loaded = load_settings(path=cfg_p)
            self.assertEqual(loaded["token"], "civ6_my_secret_invite")

            # Legacy plaintext migration
            if os.name == "nt":
                cfg_p.write_text(json.dumps({"token": "civ6_legacy_plain", "remember_token": True}), encoding="utf-8")
                migrated = load_settings(path=cfg_p)
                self.assertEqual(migrated["token"], "civ6_legacy_plain")
                self.assertNotIn("civ6_legacy_plain", cfg_p.read_text(encoding="utf-8"))
                self.assertIn("dpapi:", cfg_p.read_text(encoding="utf-8"))

        # 2. AES-256-GCM asset vault hides plaintext & detects tampering
        src = seal_assets_to_module(
            {
                "hooks/demo.js": b"// secret comment\nconst offset = 0x1234;\n",
                "lua_ops/demo.lua": b"-- lua comment\nlocal x = 1\n",
                "hooks/profiles/p.json": b'{\n  "rva": 42\n}\n',
            }
        )
        self.assertNotIn("secret comment", src)
        self.assertNotIn("0x1234", src)
        self.assertNotIn("lua comment", src)
        ns: dict = {}
        exec(src, ns)  # noqa: S102
        unpacked = ns["decrypt_all"]()
        self.assertEqual(unpacked["hooks/demo.js"], b"const offset = 0x1234;\n")
        self.assertEqual(unpacked["lua_ops/demo.lua"], b"local x = 1\n")
        self.assertEqual(unpacked["hooks/profiles/p.json"], b'{"rva":42}')
        # Tampered ciphertext fails authentication tag check
        tampered = bytes([ns["_P"][0] ^ 0xFF]) + ns["_P"][1:]
        with self.assertRaises(InvalidTag):
            unpack_vault_bytes(ns["_A"], ns["_B"], ns["_C"], ns["_D"], ns["_N"], tampered)

        # 3. Updater rejects remote HTTP downgrade & version downgrade
        priv = Ed25519PrivateKey.generate()
        pub_b64 = base64.b64encode(
            priv.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
        ).decode("ascii")
        bad_mf = {
            "version": "0.0.2",
            "min_required_version": "0.0.1",
            "url": "http://evil.example/app.exe",
            "sha256": "a" * 64,
            "size": 100,
            "release_notes_zh": "x",
        }
        bad_mf["signature"] = base64.b64encode(priv.sign(canonical_manifest_bytes(bad_mf))).decode("ascii")
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaisesRegex(ValueError, "HTTPS"):
                download_verified_update(bad_mf, Path(td) / "app.exe", public_key_b64=pub_b64)

        with mock.patch("sys.frozen", True, create=True):
            with self.assertRaisesRegex(ValueError, "降级"):
                apply_update_and_restart({"version": "0.0.0"})

        # 4. Async zh_dict boots immediately without blocking
        with mock.patch("civ6_ai_client.local_spectator.load_or_build_zh_dict", return_value={"CIVILIZATION_ROME": "罗马"}):
            st_async = SpectatorState(async_zh_load=True)
            for _ in range(50):
                if st_async.tr("CIVILIZATION_ROME") == "罗马":
                    break
                time.sleep(0.02)
            self.assertEqual(st_async.tr("CIVILIZATION_ROME"), "罗马")

    def test_win32_process_scan_no_subprocess_and_launch_grace_states(self) -> None:
        from civ6_ai_client import civ6_locator

        # 1. find_civ6_pids never spawns tasklist / subprocess (prevents CMD flashing in GUI exe)
        with mock.patch("subprocess.check_output", side_effect=AssertionError("must not spawn tasklist")):
            pids = civ6_locator.find_civ6_pids()
            self.assertIsInstance(pids, list)
            self.assertTrue(all(isinstance(p, int) for p in pids))

        # 2. Launch grace window + map-loading grace state prevent false running_no_tuner alarms
        st = SpectatorState(zh_map={})
        with mock.patch(
            "civ6_ai_client.app.load_settings",
            return_value={"server_url": "https://example.org", "token": "civ6_tok", "remember_token": True, "map_mode": "fog"},
        ):
            ctrl = DesktopController(st)

        fake_now = [1000.0]

        class _FakeProc:
            pid = 4242

        class _FakeTunerMenu:
            states = {1: "MainMenu"}

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        with mock.patch("civ6_ai_client.app.time.monotonic", side_effect=lambda: fake_now[0]), \
             mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[]), \
             mock.patch("civ6_ai_client.civ6_locator.launch_civ6_dx11", return_value=_FakeProc()):
            res = ctrl.handle_action("/api/game/launch", {})
            self.assertTrue(res["ok"])
            self.assertEqual(st.snapshot()["game"]["status"], "launching")

        # Steam handoff momentary empty PID within 15s -> stays launching
        fake_now[0] = 1005.0
        with mock.patch("civ6_ai_client.app.time.monotonic", side_effect=lambda: fake_now[0]), \
             mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[]):
            self.assertEqual(ctrl.poll_game_once()["status"], "launching")

        # Process spawned, FireTuner not open yet at +20s -> launching (NOT running_no_tuner)
        fake_now[0] = 1020.0
        with mock.patch("civ6_ai_client.app.time.monotonic", side_effect=lambda: fake_now[0]), \
             mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[4242]), \
             mock.patch("civ6_ai_client.app.Tuner", side_effect=ConnectionRefusedError("booting")):
            self.assertEqual(ctrl.poll_game_once()["status"], "launching")

        # Past 90s launch grace with still no FireTuner -> running_no_tuner
        fake_now[0] = 1100.0
        with mock.patch("civ6_ai_client.app.time.monotonic", side_effect=lambda: fake_now[0]), \
             mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[4242]), \
             mock.patch("civ6_ai_client.app.Tuner", side_effect=ConnectionRefusedError("no tuner")):
            self.assertEqual(ctrl.poll_game_once()["status"], "running_no_tuner")

        # Once FireTuner succeeds (menu), subsequent TimeoutError during map load -> loading
        fake_now[0] = 1105.0
        with mock.patch("civ6_ai_client.app.time.monotonic", side_effect=lambda: fake_now[0]), \
             mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[4242]), \
             mock.patch("civ6_ai_client.app.Tuner", return_value=_FakeTunerMenu()):
            self.assertEqual(ctrl.poll_game_once()["status"], "menu")

        fake_now[0] = 1110.0
        with mock.patch("civ6_ai_client.app.time.monotonic", side_effect=lambda: fake_now[0]), \
             mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[4242]), \
             mock.patch("civ6_ai_client.app.Tuner", side_effect=TimeoutError("map loading freeze")):
            self.assertEqual(ctrl.poll_game_once()["status"], "loading")

    def test_start_session_no_deadlock_and_passes_map_mode(self) -> None:
        import threading

        st = SpectatorState(zh_map={})
        with mock.patch(
            "civ6_ai_client.app.load_settings",
            return_value={
                "server_url": "https://civ6.wangyufeng.org",
                "token": "civ6_tok_live",
                "remember_token": True,
                "map_mode": "live",
            },
        ):
            ctrl = DesktopController(st)

        ws_seen: dict = {}
        ws_started = threading.Event()
        ws_release = threading.Event()

        class _FakeTunerInGame:
            states = {1: "InGame", 2: "GameCore_Tuner"}

            def __enter__(self):
                return self

            def __exit__(self, *args):
                return False

        class _FakeWS:
            def __init__(self, url: str, headers: dict | None = None):
                ws_seen["url"] = url
                ws_seen["headers"] = dict(headers or {})
                ws_started.set()

            def run_rpc_loop(self, _handler, on_event=None):
                ws_release.wait(timeout=3.0)

            def close(self):
                ws_release.set()

        fake_ctx = {
            "is_multiplayer": False,
            "turn": 1,
            "game_id": "test-g1",
            "players": [
                {"id": 0, "human": True, "alive": True},
                {"id": 1, "human": False, "alive": True},
                {"id": 2, "human": False, "alive": True},
            ],
        }
        with mock.patch.object(
            ctrl,
            "sync_server_state",
            return_value={"bootstrap": {"default_map_mode": "fog"}, "account": {"label": "ok"}, "update": {"required": False}},
        ), mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[1234]), \
            mock.patch("civ6_ai_client.app.Tuner", return_value=_FakeTunerInGame()), \
            mock.patch("civ6_ai_client.app.game_context", return_value=fake_ctx), \
            mock.patch("civ6_ai_client.app.WebSocketClient", _FakeWS):
            res = ctrl.handle_action("/api/session/start", {"players": [1, 2], "map_mode": "live"})
            self.assertTrue(res["ok"])
            self.assertTrue(ws_started.wait(timeout=2.0), "WebSocket session thread did not start")
            self.assertIn("players=1%2C2", ws_seen["url"])
            self.assertIn("map_mode=live", ws_seen["url"])
            self.assertEqual(ws_seen["headers"].get("Authorization"), "Bearer civ6_tok_live")
            ctrl.stop_session()
            # Intentional stop must NOT emit a scary fatal_error banner!
            snap = st.snapshot()
            self.assertIsNone(snap.get("fatal_error"))
            self.assertFalse(snap.get("running"))

    def test_native_op_disarm_skips_firetuner_and_updater_flags_clean(self) -> None:
        from civ6_ai_client.rpc_guard import ClientRPCHandler
        from civ6_ai_client import updater

        # 1. native.op (disarm/status) must work even when FireTuner is unreachable
        class _FakeHooks:
            def __init__(self) -> None:
                self.disarmed = False
                self.closed = 0

            def disarm_only(self) -> dict:
                self.disarmed = True
                return {"armed": False}

            def close(self) -> None:
                self.closed += 1

        guard = ClientRPCHandler(tuner_factory=lambda: (_ for _ in ()).throw(ConnectionRefusedError("tuner down")))
        hooks = _FakeHooks()
        guard.hooks = hooks
        res = guard.handle("native.op", {"op": "disarm"})
        self.assertEqual(res, {"armed": False})
        self.assertTrue(hooks.disarmed)
        # close() is idempotent
        guard.close()
        guard.close()
        self.assertEqual(hooks.closed, 1)

        # 2. Updater uses CREATE_NO_WINDOW without DETACHED_PROCESS and waits on parent PID too
        self.assertIn("CIV6_UPD_PPID", updater._PS_SWAP_SCRIPT)
        with mock.patch("sys.frozen", True, create=True), \
             mock.patch("civ6_ai_client.updater.download_verified_update", return_value=Path("fake.new")), \
             mock.patch("subprocess.Popen") as mock_popen:
            updater.apply_update_and_restart({"version": "0.0.2"}, server_url="https://civ6.wangyufeng.org", exit_now=False)
            mock_popen.assert_called_once()
            flags = mock_popen.call_args.kwargs.get("creationflags", 0)
            self.assertTrue(flags & 0x08000000, "CREATE_NO_WINDOW must be set")
            self.assertFalse(flags & 0x00000008, "DETACHED_PROCESS must NOT be combined with CREATE_NO_WINDOW")


if __name__ == "__main__":
    unittest.main()
