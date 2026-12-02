"""Tests for pure-stdlib WebSocket framing & local spectator/locator utilities."""
import json
import socket
import threading
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase

from civ6_ai_client.civ6_locator import _library_folders_from_steam, verify_binary_hashes
from civ6_ai_client.local_spectator import SpectatorState, start_spectator_server
from civ6_ai_client.ws_transport import (
    OP_CLOSE,
    OP_CONT,
    OP_TEXT,
    ServerFatalError,
    WebSocketClient,
    encode_client_frame,
    read_server_frame,
)


class WebSocketAndLocatorTests(TestCase):
    def test_large_payload_frame_roundtrip(self):
        a, b = socket.socketpair()
        try:
            big = ("A" * 1_200_000).encode("utf-8")
            threading.Thread(target=lambda: a.sendall(encode_client_frame(OP_TEXT, big)), daemon=True).start()
            op, payload, fin = read_server_frame(b)
            self.assertEqual(op, OP_TEXT)
            self.assertTrue(fin)
            self.assertEqual(len(payload), 1_200_000)
            self.assertEqual(OP_CONT, 0x0)
        finally:
            a.close()
            b.close()

    def test_library_folders_vdf_parser_and_hash_fail_closed(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            steamapps = root / "steamapps"
            steamapps.mkdir()
            alt = root / "SteamLib2"
            alt.mkdir()
            vdf = steamapps / "libraryfolders.vdf"
            vdf.write_text(f'"libraryfolders" {{ "0" {{ "path" "{str(alt).replace(chr(92), chr(92)*2)}" }} }}', encoding="utf-8")
            libs = _library_folders_from_steam(root)
            self.assertIn(alt, libs)

            exe = root / "CivilizationVI.exe"
            dll = root / "GameCore_XP2_FinalRelease.dll"
            exe.write_bytes(b"exe")
            dll.write_bytes(b"dll")
            prof = root / "profile.json"
            prof.write_text(json.dumps({"executable_sha256": "deadbeef", "sha256": "deadbeef", "file_size": 3}), encoding="utf-8")
            with self.assertRaisesRegex(RuntimeError, "hash"):
                verify_binary_hashes(prof, exe, dll)

    def test_spectator_http_and_chinese_translation(self):
        st = SpectatorState(
            zh_map={
                "CIVILIZATION_AUSTRALIA": "澳大利亚",
                "LEADER_JOHN_CURTIN": "约翰·科廷",
                "TECH_ROCKETRY": "火箭",
                "DISTRICT_SPACEPORT": "宇航中心",
            }
        )
        st.push(
            {
                "kind": "scoreboard",
                "game_id": "CivAI_demo",
                "turn": 97,
                "used_usd": 1.23,
                "cap_usd": 5.0,
                "players": [
                    {
                        "id": 1,
                        "civ": "CIVILIZATION_AUSTRALIA",
                        "leader": "LEADER_JOHN_CURTIN",
                        "is_external_ai": True,
                        "score": 900,
                        "science": 437.3,
                        "culture": 113.7,
                        "military": 1615,
                        "victory_progress": {"science_stage": 1, "spaceports": 1, "dip_vp": 3},
                    }
                ],
            }
        )
        res_ev = st.push(
            {
                "kind": "decision_event",
                "turn": 97,
                "civ": "CIVILIZATION_AUSTRALIA",
                "wave": 2,
                "latency_ms": 640,
                "slots_evaluated": 5,
                "actions_executed": 1,
                "steps": [
                    {
                        "category": "build",
                        "cat_zh": "城市建设",
                        "detail": "「堪培拉」建造 DISTRICT_SPACEPORT",
                        "status": "verified",
                        "status_zh": "已生效",
                    }
                ],
                "summary": "解锁 TECH_ROCKETRY 并开工 DISTRICT_SPACEPORT",
            }
        )
        self.assertIn("translated", res_ev)
        self.assertIn("宇航中心", res_ev["translated"]["steps_zh"][0]["detail"])
        res_pl = st.push(
            {
                "kind": "plan_update",
                "turn": 97,
                "player_id": 1,
                "civ": "CIVILIZATION_AUSTRALIA",
                "leader": "约翰·科廷",
                "headline_zh": "抢先飞天冲刺",
                "inner_monologue_zh": "我的科研优势已经确立，先把宇航中心拍在最高产能地块。",
                "victory_path": "science",
                "priorities": ["优先建设宇航中心", "防备邻国偷袭"],
            }
        )
        self.assertEqual(res_pl["translated"]["headline_zh"], "抢先飞天冲刺")
        httpd, _, _ = start_spectator_server("127.0.0.1", 0, st)
        try:
            port = httpd.server_address[1]
            import urllib.request

            with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/state", timeout=2) as r:
                self.assertEqual(r.status, 200)
                data = json.loads(r.read().decode("utf-8"))
                self.assertEqual(data["players"][0]["civ_zh"], "澳大利亚")
                self.assertIn("火箭", data["events"][0]["text_zh"])
                self.assertIn("宇航中心", data["events"][0]["text_zh"])
                self.assertNotIn("TECH_ROCKETRY", data["events"][0]["text_zh"])
                self.assertEqual(data["s1_stats"]["waves"], 1)
                self.assertEqual(data["s1_stats"]["categories"]["build"], 1)
                self.assertEqual(len(data["scoreboard_history"]), 1)
                self.assertEqual(len(data["plans"]), 1)
                self.assertEqual(data["plans"][0]["civ_zh"], "澳大利亚")
                self.assertEqual(data["plans"][0]["headline_zh"], "抢先飞天冲刺")
        finally:
            httpd.shutdown()
            httpd.server_close()

    def test_fatal_error_and_abnormal_ws_close_fail_loudly(self):
        st = SpectatorState(zh_map={})
        st.push({"kind": "fatal_error", "error_type": "RuntimeError", "message": "boom"})
        snap = st.snapshot()
        self.assertEqual(snap["fatal_error"], "RuntimeError: boom")
        self.assertEqual(snap["status_zh"], "云端异常（已中止）")

        import struct

        a, b = socket.socketpair()
        try:
            client = object.__new__(WebSocketClient)
            client._sock = b
            client._send_lock = threading.Lock()
            client._closed = threading.Event()
            # Unmasked server CLOSE frame with status code 1011 (Internal Error)
            close_payload = struct.pack("!H", 1011)
            frame = bytes([0x80 | OP_CLOSE, len(close_payload)]) + close_payload
            threading.Thread(target=lambda: a.sendall(frame), daemon=True).start()
            with self.assertRaisesRegex(ServerFatalError, "1011"):
                client.recv_message()
        finally:
            a.close()
            b.close()

    def test_ws_gzip_decode_and_zip_bomb_guard(self):
        import gzip
        from unittest import mock
        from civ6_ai_client import ws_transport as wt

        payload = json.dumps({"hello": "world" * 1000}).encode("utf-8")
        comp = gzip.compress(payload, compresslevel=1)
        self.assertEqual(wt._decode_ws_payload(wt.OP_BIN, comp), payload.decode("utf-8"))
        with mock.patch.object(wt, "MAX_WS_DECOMPRESSED_BYTES", 512):
            with self.assertRaisesRegex(wt.WebSocketError, "Oversized"):
                wt._decode_ws_payload(wt.OP_BIN, comp)
