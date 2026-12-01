"""Tests for Ed25519 signed auto-updater, settings store, runtime profile overrides, and desktop console."""
from __future__ import annotations

import base64
import hashlib
import json
import unittest
import urllib.request
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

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
                with mock.patch("civ6_ai_client.civ6_locator.find_civ6_pids", return_value=[]):
                    req = urllib.request.Request(
                        f"http://127.0.0.1:{port}/api/game/refresh",
                        method="POST",
                        data=b"{}",
                        headers={"Content-Type": "application/json"},
                    )
                    with urllib.request.urlopen(req, timeout=2.0) as r:
                        data = json.loads(r.read().decode("utf-8"))
                        self.assertTrue(data["ok"])
                        self.assertEqual(data["game"]["status"], "not_running")
            finally:
                httpd.shutdown()
                httpd.server_close()


if __name__ == "__main__":
    unittest.main()
