"""Fail-closed Frida native hook runner for verified Civilization VI builds.

Never touches the local human player, never attaches to multiplayer games, and guarantees
full disarm + session detach on exit or disconnect.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import threading
import uuid
from pathlib import Path
from typing import Any

from civ6_ai_client import package_root
from civ6_ai_client.asset_loader import read_asset_text
from civ6_ai_client.tuner import Tuner


HOOKS_DIR = package_root() / "hooks"
BUILD_PROFILES = {
    "steam-26407122": HOOKS_DIR / "profiles" / "steam-26407122.json",
    "steam-26595377": HOOKS_DIR / "profiles" / "steam-26595377.json",
}
CURRENT_STEAM_BUILD = "steam-26595377"
STEAM_BUILDS = ("steam-26407122", "steam-26595377")
_RUNTIME_PROFILE_OVERRIDES: dict[str, dict[str, Any]] = {}


def register_runtime_profile_overrides(overrides: dict[str, Any] | None) -> None:
    """Merge server-pushed Civ 6 build profiles without rebuilding the client binary."""
    if not isinstance(overrides, dict):
        return
    for build_name, prof in overrides.items():
        if isinstance(build_name, str) and build_name.strip() and isinstance(prof, dict):
            _RUNTIME_PROFILE_OVERRIDES[build_name.strip()] = dict(prof)


def resolve_build_profile(native_build: str) -> dict[str, Any]:
    if native_build in _RUNTIME_PROFILE_OVERRIDES:
        return dict(_RUNTIME_PROFILE_OVERRIDES[native_build])
    if native_build in BUILD_PROFILES:
        return json.loads(read_asset_text(f"hooks/profiles/{native_build}.json"))
    raise ValueError(f"Unsupported Steam Civ 6 build profile: {native_build!r}")

ADDRESS_LITERAL = re.compile(r"0x[0-9a-f]{5,}")
CHECK_PAIR = re.compile(r"(0x[0-9a-f]{5,})(\s*,\s*')([0-9a-f]*)(')")


def remap_source(source: str, profile: dict[str, Any]) -> str:
    """Rewrite hook GameCore RVAs and pinned check bytes for the verified build profile."""
    moved = profile.get("address_map")
    if moved is None:
        return source
    checks = profile.get("check_bytes", {})
    missing_bytes = sorted({m.group(1) for m in CHECK_PAIR.finditer(source) if m.group(3) and m.group(1) not in checks})
    if missing_bytes:
        raise RuntimeError("Pinned bytes missing for this build: " + ", ".join(missing_bytes))
    source = CHECK_PAIR.sub(
        lambda m: m.group(1) + m.group(2) + (checks[m.group(1)] if m.group(3) else "") + m.group(4),
        source,
    )
    image = profile["image_size"]
    missing_addrs = sorted(
        {m.group(0) for m in ADDRESS_LITERAL.finditer(source) if int(m.group(0), 16) < image and m.group(0) not in moved}
    )
    if missing_addrs:
        raise RuntimeError("Hook addresses not ported to this build: " + ", ".join(missing_addrs))
    return ADDRESS_LITERAL.sub(
        lambda m: moved.get(m.group(0), m.group(0)) if int(m.group(0), 16) < image else m.group(0),
        source,
    )


def bounded_cleanup_call(operation, timeout: float = 8.0):
    import frida  # type: ignore

    cancellation = frida.Cancellable()
    timer = threading.Timer(timeout, cancellation.cancel)
    timer.daemon = True
    timer.start()
    try:
        with cancellation:
            return operation()
    finally:
        timer.cancel()


class NativeContextChanged(RuntimeError):
    """Raised when the bound game or human player changed or Frida detached."""


class NativeHooks:
    """Local Frida interceptor manager with fail-closed binary checks."""

    def __init__(
        self,
        pid: int,
        players: list[int],
        human: int,
        *,
        diplomacy: bool = True,
        deals: bool = True,
        world_congress: bool = True,
        native_build: str = CURRENT_STEAM_BUILD,
        log_dir: Path | None = None,
    ):
        if deals and not diplomacy:
            raise ValueError("External deal transport requires diplomacy mode")
        if native_build not in BUILD_PROFILES and native_build not in _RUNTIME_PROFILE_OVERRIDES:
            raise ValueError(f"Unsupported native build profile: {native_build!r}")
        import frida  # type: ignore

        self.players = [int(p) for p in players]
        self.human = int(human)
        self.diplomacy = bool(diplomacy)
        self.deals = bool(deals)
        self.world_congress = bool(world_congress)
        self.deal_negotiation = self.deals and native_build in STEAM_BUILDS
        self.native_peer_delegations = self.diplomacy and native_build in STEAM_BUILDS
        self.log_dir = Path(log_dir) if log_dir else None
        if self.log_dir is not None:
            self.log_dir.mkdir(parents=True, exist_ok=True)

        self.messages: list[dict[str, Any]] = []
        self.errors: list[dict[str, Any]] = []
        self.invalidated: str | None = None
        self.closing = False
        self._op_hash_cache: dict[tuple[Any, ...], int] = {}
        self.diplomacy_types_by_hash: dict[int, str] = {}
        self.session = None
        self.script = None

        expected = resolve_build_profile(native_build)
        self.session = frida.attach(int(pid))
        self.session.on("detached", self._detached)
        try:
            self.profile_info = self._verify_build(expected)
            self.profile_info["build_profile"] = native_build
            with Tuner() as t:
                t.execute(
                    f'assert(Game:GetProperty("CIVAI_TEST_ID"),"Marked session only");'
                    f'assert(Game.GetLocalPlayer()=={self.human},"Human changed");'
                    f'assert(Players[{self.human}]:IsHuman());'
                    f'assert(not GameConfiguration.IsAnyMultiplayer(),"Single player only")'
                )
                for p in self.players:
                    if not (0 <= p < 62) or p == self.human:
                        raise ValueError(f"Invalid non-human AI target: {p}")
                    t.execute(f'assert(Players[{p}] and not Players[{p}]:IsHuman(),"Refusing human/missing target")')
                if self.world_congress:
                    t.execute(
                        'local wc=assert(Game.GetWorldCongress());assert(not wc:IsInSession(),"Bind before World Congress opens")',
                        context="InGame",
                    )

            is_known_build = native_build in set(STEAM_BUILDS) | set(_RUNTIME_PROFILE_OVERRIDES)
            source = "'use strict';\nconst civaiPlayerOperationReturn=" + str(expected.get("player_operation_return_rva", 0x1B8A4A)) + ";\n"
            source += "const civaiHoldGreatPersonAwards=" + json.dumps(is_known_build) + ";\n"
            source += "const civaiTraceGreatPersonAward=" + json.dumps(os.environ.get("CIVAI_TRACE_GP") == "1") + ";\n"
            source += "const civaiHoldReligionChoices=" + json.dumps(is_known_build) + ";\n"
            source += "const civaiDiplomacyEnabled=" + json.dumps(bool(self.diplomacy)) + ";\n"
            source += read_asset_text("hooks/native_control.js")
            if self.diplomacy:
                source += "\n" + read_asset_text("hooks/native_diplomacy.js")
            if self.deals:
                source += "\n" + read_asset_text("hooks/native_deals.js")
            if self.world_congress:
                source += "\n" + read_asset_text("hooks/native_congress.js")
            source = remap_source(source, expected)
            self.profile_info["script_sha256"] = hashlib.sha256(source.encode("utf-8")).hexdigest()

            self.script = self.session.create_script(source)
            self.script.on("message", self._message)
            self.script.load()
            self.check()
            if self.deals:
                self.script.exports_sync.configuredeals(uuid.uuid4().hex, self.deal_negotiation)
            self.script.exports_sync.arm(self.players, self.human)
            self.check()

            if self.diplomacy:
                stmt_names = (
                    "DIPLOMATIC_DELEGATION",
                    "RESIDENT_EMBASSY",
                    "DECLARE_FRIEND",
                    "RENEW_ALLIANCE",
                    "DENOUNCE",
                    "WARNING_STOP_SPYING_ON_ME",
                    "WARNING_DONT_SETTLE_NEAR_ME",
                    "WARNING_STOP_CONVERTING_MY_CITIES",
                    "WARNING_STOP_DIGGING_UP_ARTIFACTS",
                    "WARNING_TOO_MANY_TROOPS_NEAR_BORDER",
                )
                lua_list = ",".join(json.dumps(s) for s in stmt_names)
                with Tuner() as t:
                    lines = t.execute(
                        "for _,s in ipairs({" + lua_list + '}) do print("CIVAI_DIPLO_HASH|"..s.."|"..DB.MakeHash(s)) end',
                        context="InGame",
                    )
                    hashes = {x.split("|")[1]: int(x.split("|")[2]) & 0xFFFFFFFF for x in lines if x.startswith("CIVAI_DIPLO_HASH|")}
                    if len(hashes) != len(stmt_names):
                        raise RuntimeError("Missing diplomacy statement hashes")
                    self.diplomacy_types_by_hash = {v: k for k, v in hashes.items()}
                    self.script.exports_sync.configurediplomacy(hashes, uuid.uuid4().hex)
                    self.check()
                    ids = ",".join(map(str, self.players + [self.human]))
                    t.execute(
                        "local ids={" + ids + "};for _,a in ipairs(ids) do for _,b in ipairs(ids) do "
                        "if a<b and Players[a]:GetDiplomacy():HasMet(b) then "
                        "local id=DiplomacyManager.FindOpenSessionID(a,b);if id then DiplomacyManager.GetSessionInfo(id) end end end end",
                        context="InGame",
                    )
                    self.check()
        except BaseException:
            self.close()
            raise

    def _verify_build(self, expected: dict[str, Any]) -> dict[str, Any]:
        probe = self.session.create_script(
            '''
const m=Process.getModuleByName("GameCore_XP2_FinalRelease.dll"),e=Process.getModuleByName("CivilizationVI.exe");
function entries(mod, rows) {
    return rows.map(({rva,hex})=>({rva, hex:Array.from(new Uint8Array(mod.base.add(rva).readByteArray(hex.length/2))).map(x=>x.toString(16).padStart(2,"0")).join("")}));
}
rpc.exports.profile=()=>({module:m.name,path:m.path,size:m.size,executable:e.name,executable_path:e.path,executable_image_size:e.size});
rpc.exports.entries=(moduleRows,executableRows)=>({module:entries(m,moduleRows),executable:entries(e,executableRows)});
'''
        )
        try:
            probe.load()
            actual = probe.exports_sync.profile()
            module = Path(actual["path"])
            actual["sha256"] = hashlib.sha256(module.read_bytes()).hexdigest()
            actual["file_size"] = module.stat().st_size
            if (actual["module"], actual["size"], actual["sha256"], actual["file_size"]) != (
                expected["module"],
                expected["image_size"],
                expected["sha256"],
                expected["file_size"],
            ):
                raise RuntimeError("Unsupported GameCore DLL for selected profile; hooks not loaded")
            actual["executable_sha256"] = hashlib.sha256(Path(actual["executable_path"]).read_bytes()).hexdigest()
            for key in ("executable", "executable_image_size", "executable_sha256"):
                if actual[key] != expected[key]:
                    raise RuntimeError("Unsupported CivilizationVI.exe for selected profile; hooks not loaded")
            pinned = {"module": expected.get("module_entries", []), "executable": expected.get("executable_entries", [])}
            if any(pinned.values()):
                observed = probe.exports_sync.entries(pinned["module"], pinned["executable"])
                if observed != pinned:
                    raise RuntimeError("In-memory entry bytes differ from verified profile; hooks not loaded")
                actual["entry_readback"] = observed
            return actual
        finally:
            if not probe.is_destroyed:
                bounded_cleanup_call(probe.unload)

    def _message(self, message: dict[str, Any], data: Any) -> None:
        self.messages.append(message)
        if message.get("type") == "error":
            self.errors.append(message)
        payload = message.get("payload") or {}
        if payload.get("event") == "external_deal_fault":
            self.errors.append(message)
        if payload.get("event") == "context_invalidated":
            self.invalidated = payload.get("reason")
        if self.log_dir is not None:
            with (self.log_dir / "native-events.jsonl").open("a", encoding="utf-8") as out:
                out.write(json.dumps(message, ensure_ascii=False) + "\n")

    def _detached(self, reason: Any, crash: Any = None) -> None:
        if not self.closing:
            self.invalidated = f"Native session detached: {reason}"

    def check(self) -> None:
        if self.invalidated:
            raise NativeContextChanged(self.invalidated)
        if self.errors:
            raise RuntimeError("Native hook error: " + str(self.errors[-1]))

    def status(self) -> dict[str, Any]:
        self.check()
        st = self.script.exports_sync.status()
        self.check()
        if st.get("invalidated") or st.get("local") != self.human:
            self.script.exports_sync.disarm()
            raise NativeContextChanged(st.get("invalidated") or "Local human player changed")
        return st

    def authorize(self, t: Tuner, player: int, action: dict[str, Any]) -> int:
        self.check()
        kind = action["kind"]
        if kind == "production":
            code = 'print("CIVAI_HASH|"..CityOperationTypes.BUILD)'
            entity = action["city_id"]
            ck: tuple[Any, ...] = (kind,)
        elif kind in {"unit_operation", "unit_command"}:
            table = "UnitOperations" if kind == "unit_operation" else "UnitCommands"
            code = f'print("CIVAI_HASH|"..assert(GameInfo.{table}[{json.dumps(action["operation"])}]).Hash)'
            entity = action["unit_id"]
            ck = (kind, action["operation"])
        elif kind == "city_command":
            code = f'print("CIVAI_HASH|"..assert(CityCommandTypes[{json.dumps(action["operation"])}]))'
            entity = action["city_id"]
            ck = (kind, action["operation"])
        elif kind == "set_government":
            code = f'print("CIVAI_HASH|"..assert(GameInfo.Governments[{json.dumps(action["item"])}]).Hash)'
            entity = player
            ck = (kind, action["item"])
        elif kind == "set_policies":
            code = None
            entity = player
            ck = (kind,)
        elif kind == "player_operation":
            code = f'print("CIVAI_HASH|"..assert(PlayerOperations[{json.dumps(action["operation"])}]))'
            entity = player
            ck = (kind, action["operation"])
        else:
            raise ValueError(f"Unsupported native request kind: {kind!r}")

        if ck in self._op_hash_cache:
            operation = self._op_hash_cache[ck]
        elif code is None:
            operation = 0
            self._op_hash_cache[ck] = operation
        else:
            lines = t.execute(code, context="InGame")
            operation = int(next(x.split("|", 1)[1] for x in lines if x.startswith("CIVAI_HASH|")))
            self._op_hash_cache[ck] = operation
        self.script.exports_sync.authorize(player, kind, entity, operation)
        return operation

    def clear_grant(self) -> None:
        if self.script and not self.script.is_destroyed:
            self.script.exports_sync.cleargrant()

    def allow_great_person(self, player: int, person: int) -> None:
        self.check()
        self.script.exports_sync.allowgreatperson(player, person)

    def pending_congress(self) -> list[dict[str, Any]]:
        self.check()
        res = self.script.exports_sync.pendingcongress() if self.world_congress else []
        self.check()
        return res

    def authorize_congress(self, t: Tuner, player: int, turn: int, action: dict[str, Any]) -> None:
        self.check()
        if not self.world_congress:
            raise RuntimeError("World Congress mode is disabled")
        operation = self.authorize(t, player, action)
        try:
            self.script.exports_sync.authorizecongress(player, turn, operation, [p["value"] for p in action["parameters"]])
            self.check()
        except BaseException:
            self.clear_grant()
            raise

    def congress_receipt(self) -> dict[str, Any] | None:
        self.check()
        res = self.script.exports_sync.congressreceipt()
        self.check()
        return res

    def finish_congress_request(self) -> None:
        self.check()
        self.script.exports_sync.finishcongressrequest()
        self.check()

    def pending_diplomacy(self) -> list[dict[str, Any]]:
        self.check()
        if not self.diplomacy:
            return []
        res = self.script.exports_sync.pendingdiplomacy()
        self.check()
        return res

    def authorize_diplomacy(self, player: int, kind: str, entity: int, operation: int, ticket: str | None = None, *, native_peer: bool = False) -> None:
        self.check()
        if not self.diplomacy:
            raise RuntimeError("Diplomacy mode disabled")
        if native_peer and not self.native_peer_delegations:
            raise RuntimeError("Native-peer delegations require verified Steam build")
        self.script.exports_sync.authorizediplomacy(player, kind, entity, int(operation) & 0xFFFFFFFF, ticket, bool(native_peer))
        self.check()

    def pending_deals(self) -> list[dict[str, Any]]:
        self.check()
        if not self.deals:
            return []
        res = self.script.exports_sync.pendingdeals()
        self.check()
        return res

    def offered_deal_quotes(self) -> list[dict[str, Any]]:
        self.check()
        if not self.deals:
            return []
        res = self.script.exports_sync.offereddealquotes()
        self.check()
        return res

    def authorize_deal_response(self, player: int, target: int, operation: int, ticket: str) -> None:
        self.check()
        if not self.deals:
            raise RuntimeError("External deals disabled")
        self.script.exports_sync.authorizedealresponse(player, target, operation, ticket)
        self.check()

    def authorize_deal_draft(self, player: int, target: int, operation: int, ticket: str | None, turn: int, destination: str = "bound") -> None:
        self.check()
        if not self.deal_negotiation:
            raise RuntimeError("External deal negotiation unavailable")
        self.script.exports_sync.authorizedealdraft(player, target, operation, ticket, turn, destination)
        self.check()

    def publish_deal_quote(self, t: Tuner, player: int, target: int, operation: int, ticket: str, turn: int) -> list[str]:
        self.check()
        self.script.exports_sync.authorizedealquote(player, target, operation, ticket, turn)
        try:
            out = t.execute('print("EXTERNAL_QUOTE_PUMP_RETURNED|"..Game.GetCurrentGameTurn())')
            if self.status()["grant"] is not None:
                raise RuntimeError("Quote authorization was not consumed")
            return out
        finally:
            self.clear_grant()

    def publish_human_deal_draft(self, t: Tuner, player: int, session_id: int, turn: int, operation: int, parent_ticket: str | None, item_count: int) -> list[str]:
        self.check()
        self.script.exports_sync.authorizehumandealdraft(player, session_id, turn, operation, parent_ticket, item_count)
        try:
            out = t.execute('print("EXTERNAL_HUMAN_DRAFT_PUMP_RETURNED|"..Game.GetCurrentGameTurn())')
            if self.status()["grant"] is not None:
                raise RuntimeError("Human draft authorization was not consumed")
            return out
        finally:
            self.clear_grant()

    def pump_diplomacy(self, t: Tuner, player: int, session_id: int) -> list[str]:
        self.authorize_diplomacy(player, "diplomacy_pump", session_id, 0)
        try:
            res = t.execute(f'print("DIPLOMACY_PUMP_RETURNED|{session_id}|"..Game.GetCurrentGameTurn())')
            if self.status()["grant"] is not None:
                raise RuntimeError("Diplomacy pump grant not consumed")
            return res
        finally:
            self.clear_grant()

    def release(self, player: int, generation: int) -> None:
        self.check()
        self.script.exports_sync.release(player, generation)
        self.check()

    def disarm_only(self) -> dict[str, Any]:
        """Immediately restore vanilla AI control without tearing down the Frida session."""
        if self.script and not self.script.is_destroyed:
            return self.script.exports_sync.disarm()
        return {"armed": False, "grant": None}

    def close(self) -> None:
        if self.session is None:
            return
        self.closing = True
        session = self.session
        try:
            if self.script and not self.script.is_destroyed:
                try:
                    self.script.exports_sync.disarm()
                except Exception:
                    pass
                try:
                    bounded_cleanup_call(self.script.unload)
                except Exception:
                    pass
            if not session.is_detached:
                try:
                    bounded_cleanup_call(session.detach)
                except Exception:
                    pass
        finally:
            self.session = None
            self.script = None
