"""Security & fail-closed RPC firewall tests for the MIT thin client."""
from pathlib import Path
from unittest import TestCase
from unittest.mock import Mock, patch

from civ6_ai_client import local_queries
from civ6_ai_client.local_spectator import SpectatorState
from civ6_ai_client.native_hooks import BUILD_PROFILES, remap_source
from civ6_ai_client.rpc_guard import (
    ALLOWED_RPC_METHODS,
    FORBIDDEN_RPC_METHODS,
    ClientRPCHandler,
    RPCGuardError,
)


class RPCGuardTests(TestCase):
    def _make_guard(self, *, is_mp: bool = False, human: int = 0, allow_test_human: bool = False):
        tuner = Mock()
        hooks = Mock()
        hooks.status.return_value = {"local": human, "grant": None, "players": {"1": {"armed": True}}}
        hooks.diplomacy_types_by_hash = {123: "DECLARE_FRIEND"}
        spectator = SpectatorState(zh_map={"CIVILIZATION_AUSTRALIA": "澳大利亚", "VICTORY_TECHNOLOGY": "科技胜利"})
        guard = ClientRPCHandler(
            spectator=spectator,
            allow_test_human=allow_test_human,
            tuner_factory=lambda: tuner,
            hooks_factory=lambda *a, **kw: hooks,
        )
        ctx = {
            "game_id": "CivAI_test_world",
            "turn": 10,
            "human": human,
            "is_multiplayer": is_mp,
            "players": [
                {"id": human, "human": True, "active": False, "alive": True, "score": 50},
                {"id": 1, "human": False, "active": True, "alive": True, "score": 80},
            ],
        }
        return guard, ctx, tuner, hooks, spectator

    def test_forbidden_and_unknown_methods_are_hard_blocked(self):
        guard, *_ = self._make_guard()
        for bad in (*FORBIDDEN_RPC_METHODS, "arbitrary_op", "", None):
            with self.assertRaises(RPCGuardError):
                guard.handle(bad, {"code": "os.execute('calc')"})
        self.assertIn("action.execute_wave", ALLOWED_RPC_METHODS)

    def test_multiplayer_is_hard_blocked(self):
        guard, ctx, *_ = self._make_guard(is_mp=True)
        with patch.object(local_queries, "game_context", return_value=ctx):
            with self.assertRaisesRegex(RPCGuardError, "Multiplayer"):
                guard.handle("game.context", {})

    def test_human_player_seat_cannot_be_targeted(self):
        guard, ctx, *_ = self._make_guard(human=0)
        guard.hooks = Mock()
        with patch.object(local_queries, "game_context", return_value=ctx):
            with self.assertRaisesRegex(RPCGuardError, "human player 0"):
                guard.handle("snapshot.observe", {"player": 0})
            with self.assertRaisesRegex(RPCGuardError, "Invalid AI target"):
                guard.handle("native.arm", {"players": [0, 1]})
            with self.assertRaisesRegex(RPCGuardError, "human player 0"):
                guard.handle("action.execute_wave", {"items": [], "state_meta": {"player_id": 0, "human_player_id": 0, "turn": 10, "game_id": "CivAI_test_world"}})
            with self.assertRaisesRegex(RPCGuardError, "human"):
                guard.handle("native.op", {"op": "release", "player": 0, "generation": 1})

    def test_test_human_op_is_blocked_by_default_and_requires_civai_prefix(self):
        guard, ctx, *_ = self._make_guard(allow_test_human=False)
        with patch.object(local_queries, "game_context", return_value=ctx):
            with self.assertRaisesRegex(RPCGuardError, "disabled"):
                guard.handle("test.human_op", {"op": "advance_human_turn", "params": {"game_id": "CivAI_x", "turn": 10}})

        guard2, ctx2, tuner, *_ = self._make_guard(allow_test_human=True)
        with patch.object(local_queries, "game_context", return_value=ctx2):
            with self.assertRaisesRegex(ValueError, "CivAI_"):
                guard2.handle("test.human_op", {"op": "advance_human_turn", "params": {"game_id": "normal_save", "turn": 10}})

    def test_spectator_push_translates_chinese_and_forbids_arbitrary_lua_keys(self):
        guard, ctx, *_ = self._make_guard()
        res = guard.handle("spectator.push", {"event": {"kind": "victory", "victory": {"won": True, "turn": 159, "victory_type": "VICTORY_TECHNOLOGY", "winners": [{"civilization": "CIVILIZATION_AUSTRALIA", "leader": "科廷"}]}}})
        self.assertTrue(res["ok"])
        snap = guard.spectator.snapshot()
        self.assertEqual(snap["victory"]["victory_zh"], "科技胜利")
        self.assertEqual(snap["victory"]["winners"][0]["civ_zh"], "澳大利亚")

        with patch.object(local_queries, "game_context", return_value=ctx):
            with self.assertRaisesRegex(ValueError, "Forbidden save property"):
                guard.handle("memory.get", {"game_id": "CivAI_test_world", "key": "ARBITRARY_KEY"})
            with patch.object(local_queries, "scoreboard_stats", return_value=[{"id": 1, "civ": "CIVILIZATION_AUSTRALIA", "leader": "科廷", "score": 80}]):
                sb = guard.handle("game.scoreboard", {"controlled_players": [1]})
                self.assertEqual(sb[0]["civ_zh"], "澳大利亚")
                self.assertEqual(sb[0]["leader_zh"], "科廷")

    def test_native_profiles_and_remap_preserve_existing_builds(self):
        import json

        hooks_dir = Path(__file__).resolve().parent.parent / "civ6_ai_client" / "hooks"
        profile = json.loads(BUILD_PROFILES["steam-26595377"].read_text(encoding="utf-8"))
        combined = "\n".join(
            (hooks_dir / name).read_text(encoding="utf-8")
            for name in ("native_control.js", "native_diplomacy.js", "native_deals.js", "native_congress.js")
        )
        remapped = remap_source(combined, profile)
        self.assertIn("rpc.exports", remapped)

    def test_unit_param_lua_supports_wmd_type(self):
        from civ6_ai_client import local_executors

        lua_expr = local_executors._unit_param_lua({"key": "PARAM_WMD_TYPE", "value": "WMD_THERMONUCLEAR_DEVICE"})
        self.assertEqual(lua_expr, 'assert(GameInfo.WMDs["WMD_THERMONUCLEAR_DEVICE"]).Index')

    def test_empty_params_lua_never_emits_double_semicolon_and_nil_human_session_ignored(self):
        from civ6_ai_client import local_executors

        seen_lua = []
        tuner = Mock()
        tuner.execute.side_effect = lambda code, context="GameCore_Tuner": (
            seen_lua.append(code) or ['CIVAI_JSON|{"can_start":true}']
        )
        res = local_executors.inspect_request(
            tuner,
            {"kind": "unit_operation", "operation": "UNITOPERATION_SKIP_TURN", "unit_id": 42, "parameters": []},
            {"player_id": 1, "human_player_id": 0, "turn": 10, "game_id": "CivAI_test"},
        )
        self.assertTrue(res["can_start"])
        self.assertTrue(seen_lua)
        self.assertNotIn(";;", seen_lua[0])

        tuner2 = Mock()
        tuner2.states = {}
        tuner2.execute.side_effect = [
            ["CIVAI_SESSION|nil|nil|nil"],
            [],
            ["CIVAI_DEAL|nil|nil|nil"],
            ["CIVAI_NO_POPUP"],
        ]
        st = local_queries.human_side_status(tuner2)
        self.assertIsNone(st["session"])
        self.assertIsNone(st["deal"])
