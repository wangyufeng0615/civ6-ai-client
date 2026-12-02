"""Fail-closed local RPC firewall for the auditable MIT thin client.

Guarantees the remote Cloud Brain server can NEVER:
- Execute arbitrary Lua/JS/shell code (`eval`, `exec`, `run_lua`, `shell`, file I/O)
- Attach to multiplayer games
- Control the local human player seat
- Write outside explicit `CIVAI_*` save properties or unmarked test saves
- Trigger test human auto-advance unless explicitly opted in locally
"""
from __future__ import annotations

import threading
from typing import Any

from civ6_ai_client import civ6_locator, local_executors, local_queries
from civ6_ai_client.native_hooks import CURRENT_STEAM_BUILD, NativeHooks
from civ6_ai_client.tuner import Tuner


ALLOWED_RPC_METHODS: frozenset[str] = frozenset(
    {
        "game.context",
        "game.mark_session",
        "game.victory_status",
        "game.scoreboard",
        "game.human_session",
        "native.arm",
        "native.op",
        "snapshot.observe",
        "snapshot.query",
        "action.preflight",
        "action.execute",
        "action.execute_wave",
        "diplo.execute",
        "memory.get",
        "memory.cas_set",
        "spectator.push",
        "test.human_op",
    }
)

FORBIDDEN_RPC_METHODS: frozenset[str] = frozenset(
    {
        "eval",
        "exec",
        "run_lua",
        "execute_lua",
        "shell",
        "subprocess",
        "read_file",
        "write_file",
        "set_local_player",
        "switch_human",
    }
)

ALLOWED_NATIVE_OPS: frozenset[str] = frozenset(
    {
        "status",
        "pending_congress",
        "congress_receipt",
        "finish_congress_request",
        "pending_diplomacy",
        "pending_deals",
        "offered_deal_quotes",
        "release",
        "clear_grant",
        "disarm",
        "diplomacy_types_by_hash",
    }
)


class RPCGuardError(PermissionError):
    """Raised whenever a remote RPC violates thin-client security policy."""


def _collect_native_bundle(hooks: Any) -> dict[str, Any]:
    return {
        "status": hooks.status(),
        "pending_congress": hooks.pending_congress(),
        "pending_diplomacy": hooks.pending_diplomacy(),
        "pending_deals": hooks.pending_deals(),
        "offered_deal_quotes": hooks.offered_deal_quotes(),
    }


def _attach_snapshot_bundles(snap: Any, t: Any, hooks: Any) -> Any:
    if not isinstance(snap, dict):
        return snap
    if hooks is not None:
        snap["_native_bundle"] = _collect_native_bundle(hooks)
    gid = snap.get("game_id")
    human = snap.get("human_player_id")
    if isinstance(gid, str) and gid and type(human) is int:
        mb: dict[str, Any] = {}
        for key in ("CIVAI_DEAL_JOURNAL_V1", "CIVAI_DIPLOMACY_V1"):
            try:
                mb[key] = local_queries.memory_get(t, gid, human, key)
            except Exception:
                pass
        if mb:
            snap["_memory_bundle"] = mb
    return snap


class ClientRPCHandler:
    """Routes strictly allowlisted structured RPCs to local Civ 6 plumbing."""

    def __init__(
        self,
        *,
        spectator=None,
        native_build: str = CURRENT_STEAM_BUILD,
        allow_test_human: bool = False,
        tuner_factory=Tuner,
        hooks_factory=NativeHooks,
    ):
        self.spectator = spectator
        self.native_build = native_build
        self.allow_test_human = bool(allow_test_human)
        self._tuner_factory = tuner_factory
        self._hooks_factory = hooks_factory
        self.hooks: Any = None
        self._tuner: Tuner | None = None
        self._human_player: int | None = None
        self._close_lock = threading.Lock()

    def _get_tuner(self) -> Tuner:
        if self._tuner is None:
            self._tuner = self._tuner_factory()
        return self._tuner

    def _reset_tuner(self) -> None:
        if self._tuner is not None:
            try:
                self._tuner.abort()
            except Exception:
                pass
            self._tuner = None

    def _assert_single_player_and_nonhuman(self, player: int | None = None) -> dict[str, Any]:
        t = self._get_tuner()
        ctx = local_queries.game_context(t)
        if ctx.get("is_multiplayer") is True:
            raise RPCGuardError("Multiplayer games are hard-blocked by thin-client policy")
        human = ctx.get("human")
        if type(human) is not int:
            raise RPCGuardError("Missing explicit local human player")
        self._human_player = human
        if player is not None and int(player) == human:
            raise RPCGuardError(f"Refusing RPC targeting human player {human}")
        return ctx

    def handle(self, method: str, params: dict[str, Any] | None = None) -> Any:
        name = str(method or "").strip()
        args = params if isinstance(params, dict) else {}

        if name in FORBIDDEN_RPC_METHODS or name not in ALLOWED_RPC_METHODS:
            raise RPCGuardError(f"Blocked RPC method (not in allowlist): {name!r}")

        if name == "spectator.push":
            if self.spectator is None:
                return {"ok": False}
            return self.spectator.push(args.get("event") or {})

        try:
            return self._dispatch(name, args)
        except OSError:
            self._reset_tuner()
            raise

    def _dispatch(self, name: str, args: dict[str, Any]) -> Any:
        # Handle pure in-memory Frida ops BEFORE touching FireTuner so disarm/status never fail if FireTuner dropped.
        if name == "native.op":
            if self.hooks is None:
                raise RuntimeError("Native hooks are not armed")
            op = str(args.get("op") or "")
            if op not in ALLOWED_NATIVE_OPS:
                raise RPCGuardError(f"Blocked native sub-op: {op!r}")
            if op == "status":
                return self.hooks.status()
            if op == "pending_congress":
                return self.hooks.pending_congress()
            if op == "congress_receipt":
                return self.hooks.congress_receipt()
            if op == "finish_congress_request":
                self.hooks.finish_congress_request()
                return {"ok": True}
            if op == "pending_diplomacy":
                return self.hooks.pending_diplomacy()
            if op == "pending_deals":
                return self.hooks.pending_deals()
            if op == "offered_deal_quotes":
                return self.hooks.offered_deal_quotes()
            if op == "release":
                player = int(args["player"])
                if player == self._human_player:
                    raise RPCGuardError("Refusing to release human player")
                self.hooks.release(player, int(args["generation"]))
                return {"ok": True}
            if op == "clear_grant":
                self.hooks.clear_grant()
                return {"ok": True}
            if op == "disarm":
                return self.hooks.disarm_only()
            if op == "diplomacy_types_by_hash":
                return {str(k): v for k, v in self.hooks.diplomacy_types_by_hash.items()}

        t = self._get_tuner()

        if name == "game.context":
            ctx = self._assert_single_player_and_nonhuman()
            if args.get("include_native") is True and self.hooks is not None:
                ctx = dict(ctx)
                ctx["_native_bundle"] = _collect_native_bundle(self.hooks)
            return ctx

        if name == "game.mark_session":
            ctx = self._assert_single_player_and_nonhuman()
            res = local_queries.mark_session(
                t,
                str(args["game_id"]),
                map_mode=str(args.get("map_mode", "live")),
                quick_anim=bool(args.get("quick_anim", True)),
            )
            return res | {"turn": ctx["turn"], "human": ctx["human"], "players": ctx["players"]}

        if name == "game.victory_status":
            ctx = self._assert_single_player_and_nonhuman()
            ctrl = [int(x) for x in args.get("controlled_players") or () if int(x) != ctx["human"]]
            return local_queries.detect_game_victory(t, ctrl, ctx["human"])

        if name == "game.scoreboard":
            ctx = self._assert_single_player_and_nonhuman()
            ctrl = [int(x) for x in args.get("controlled_players") or () if int(x) != ctx["human"]]
            rows = local_queries.scoreboard_stats(t, ctrl, ctx["human"])
            if self.spectator is not None and isinstance(rows, list):
                for row in rows:
                    if isinstance(row, dict):
                        row.setdefault("civ_zh", self.spectator.tr(row.get("civ")) or f"文明 {row.get('id')}")
                        row.setdefault("leader_zh", self.spectator.tr(row.get("leader")))
            return rows

        if name == "game.human_session":
            self._assert_single_player_and_nonhuman()
            return local_queries.human_side_status(t)

        if name == "native.arm":
            ctx = self._assert_single_player_and_nonhuman()
            human = ctx["human"]
            players = [int(x) for x in args.get("players") or ()]
            if not players or any(p == human or not (0 <= p < 62) for p in players):
                raise RPCGuardError("Invalid AI target list for native.arm")
            if self.hooks is not None:
                self.hooks.close()
                self.hooks = None
            # Civ 6 FireTuner allows only a single TCP client: yield the cached Tuner socket
            # cleanly so NativeHooks.__init__ can verify context & compute diplomacy hashes.
            self._reset_tuner()
            pids = civ6_locator.find_civ6_pids()
            if not pids:
                raise RuntimeError("CivilizationVI.exe process not found")
            self.hooks = self._hooks_factory(
                pids[0],
                players,
                human,
                diplomacy=bool(args.get("diplomacy", True)),
                deals=bool(args.get("deals", True)),
                world_congress=bool(args.get("world_congress", True)),
                native_build=self.native_build,
            )
            return {
                "armed": True,
                "pid": pids[0],
                "players": players,
                "human": human,
                "native_build": self.native_build,
                "diplomacy_types_by_hash": {str(k): v for k, v in self.hooks.diplomacy_types_by_hash.items()},
            }

        if name == "snapshot.observe":
            player = int(args["player"])
            self._assert_single_player_and_nonhuman(player)
            snap = local_queries.snapshot_observe(t, self.hooks, player, for_interrupt=bool(args.get("for_interrupt")))
            return _attach_snapshot_bundles(snap, t, self.hooks)

        if name == "snapshot.query":
            qname = str(args.get("query") or "")
            qparams = dict(args.get("params") or {})
            if qname == "deal_items" and qparams.get("actor") is not None and qparams.get("other") is not None and int(qparams["actor"]) != int(qparams["other"]):
                player_check = None
            else:
                player_check = qparams.get("actor", qparams.get("player"))
            self._assert_single_player_and_nonhuman(int(player_check) if player_check is not None else None)
            return local_queries.run_named_query(t, self.hooks, qname, qparams)

        if name == "memory.get":
            ctx = self._assert_single_player_and_nonhuman()
            return local_queries.memory_get(t, str(args["game_id"]), ctx["human"], str(args["key"]))

        if name == "memory.cas_set":
            ctx = self._assert_single_player_and_nonhuman(args.get("nonhuman_player"))
            return local_queries.memory_cas_set(
                t,
                str(args["game_id"]),
                ctx["human"],
                str(args["key"]),
                args.get("previous"),
                args["value"],
                nonhuman_player=args.get("nonhuman_player"),
            )

        if name == "action.preflight":
            meta = dict(args["state_meta"])
            self._assert_single_player_and_nonhuman(int(meta["player_id"]))
            if "actions" in args:
                return local_executors.inspect_wave_actions(t, args["actions"], meta)
            return local_executors.inspect_request(t, args["action"], meta)

        if name == "action.execute":
            if self.hooks is None:
                raise RuntimeError("Native hooks must be armed before executing actions")
            meta = dict(args["state_meta"])
            self._assert_single_player_and_nonhuman(int(meta["player_id"]))
            want_full = bool(args.get("want_full_snapshot", True))
            res = local_executors.dispatch_single_action(
                t,
                self.hooks,
                args["action"],
                str(args["action_id"]),
                meta,
                watch_gp_works=bool(args.get("watch_gp_works")),
                settle_polls=int(args.get("settle_polls", 0)),
                want_full_snapshot=want_full,
            )
            if want_full and isinstance(res, dict):
                snaps = res.get("snapshots")
                if isinstance(snaps, list) and snaps:
                    _attach_snapshot_bundles(snaps[-1], t, self.hooks)
            return res

        if name == "action.execute_wave":
            if self.hooks is None:
                raise RuntimeError("Native hooks must be armed before executing wave")
            meta = dict(args["state_meta"])
            self._assert_single_player_and_nonhuman(int(meta["player_id"]))
            res = local_executors.dispatch_wave_batch(t, self.hooks, list(args["items"]), meta)
            if isinstance(res, dict) and isinstance(res.get("final_snapshot"), dict):
                _attach_snapshot_bundles(res["final_snapshot"], t, self.hooks)
            return res

        if name == "diplo.execute":
            if self.hooks is None:
                raise RuntimeError("Native hooks must be armed before diplo dispatch")
            dparams = dict(args.get("params") or {})
            p_id = dparams.get("actor", dparams.get("player"))
            self._assert_single_player_and_nonhuman(int(p_id) if p_id is not None else None)
            return local_executors.execute_diplo_or_congress(t, self.hooks, str(args["subop"]), dparams)

        if name == "test.human_op":
            if not self.allow_test_human:
                raise RPCGuardError("test.human_op is disabled (launch client with --allow-test-human-advance for test worlds)")
            ctx = self._assert_single_player_and_nonhuman()
            op = str(args.get("op") or "")
            hparams = dict(args.get("params") or {})
            hparams["human"] = ctx["human"]
            return local_executors.execute_test_human_op(t, op, hparams)

        raise RPCGuardError(f"Unhandled RPC method: {name!r}")

    def close(self) -> None:
        with self._close_lock:
            hooks = self.hooks
            self.hooks = None
            try:
                if hooks is not None:
                    hooks.close()
            finally:
                self._reset_tuner()
