"""Fixed, parameterized FireTuner preflight, dispatch, and settled-readback executors.

All game strategy, option menus, and verification rules stay exclusively on the Cloud Brain
server. The thin client validates parameter shapes, checks normal engine legality, dispatches
structured actions under Frida grants, performs bounded settle polling, and returns raw facts.
"""
from __future__ import annotations

import json
import sys
import time
from pathlib import Path
from typing import Any

from civ6_ai_client.local_queries import (
    GREAT_WORK_SLOTS_LUA,
    TRADE_ITEMS_LUA,
    _guard,
    detect_game_victory,
    human_side_status,
    integer,
    lua_string,
    lua_text,
    read_blob,
    snapshot_observe,
    ui_turn_lua,
)
from civ6_ai_client.tuner import Tuner


UI_CATCH_UP_READS = 6
UI_CATCH_UP_PAUSE = 0.05

_BATCH_UNIT_OPS = frozenset(
    {
        "UNITOPERATION_BUILD_IMPROVEMENT",
        "UNITOPERATION_RANGE_ATTACK",
        "UNITOPERATION_SKIP_TURN",
        "UNITOPERATION_FORTIFY",
        "UNITOPERATION_HEAL",
        "UNITOPERATION_ALERT",
        "UNITOPERATION_SLEEP",
    }
)
_BATCH_TERMINAL_OPS = frozenset({"UNITOPERATION_BUILD_IMPROVEMENT"})
_BATCH_UNIT_CMDS = frozenset({"UNITCOMMAND_PROMOTE", "UNITCOMMAND_WAKE"})
_BATCH_CITY_CMDS = frozenset({"SET_FOCUS", "RANGE_ATTACK"})
_BATCH_PLAYER_OPS = frozenset({"ASSIGN_GOVERNOR", "PROMOTE_GOVERNOR", "GIVE_INFLUENCE_TOKEN"})

_HASH_PARAMS = {
    "PARAM_TECH_TYPE": "Technologies",
    "PARAM_CIVIC_TYPE": "Civics",
    "PARAM_BELIEF_TYPE": "Beliefs",
    "PARAM_RELIGION_TYPE": "Religions",
    "PARAM_RESOURCE_TYPE": "Resources",
    "PARAM_BUILDING_TYPE": "Buildings",
}
_INDEX_PARAMS = {
    "PARAM_DISTRICT_TYPE": "Districts",
    "PARAM_GOVERNOR_TYPE": "Governors",
    "PARAM_GOVERNOR_PROMOTION_TYPE": "GovernorPromotions",
    "PARAM_BUILDING_SRC": "Buildings",
    "PARAM_BUILDING_DEST": "Buildings",
    "PARAM_COMMEMORATION_TYPE": "CommemorationTypes",
}
UI_ACTION_KINDS = frozenset({"unit_operation", "unit_command", "city_command", "production", "set_government", "set_policies", "player_operation"})
GREAT_PERSON_AWARDS = frozenset({"RECRUIT_GREAT_PERSON", "PATRONIZE_GREAT_PERSON"})
_ESPIONAGE_TARGET_OPS = frozenset({"UNITOPERATION_SPY_COUNTERSPY", "UNITOPERATION_SPY_TRAVEL_NEW_CITY"})
_PLAYER_EXCLUDED = frozenset({"EXECUTE_SCRIPT", "START_OBSERVER_MODE"})

_GUARD_FN_LUA = (
    "CIVAI_GUARD=function(gid,turn,pid,aid,hid,chk_act)\n"
    'assert(Game:GetProperty("CIVAI_TEST_ID")==gid,"Wrong test game")\n'
    'assert(Game.GetCurrentGameTurn()==turn,"Stale decision")\n'
    'local p=assert(Players[pid],"Missing player")\n'
    'assert(not p:IsHuman(),"Refusing to control a human")\n'
    'assert(not GameConfiguration.IsAnyMultiplayer(),"Single-player only")\n'
    'local k="CIVAI_ACTION_"..aid\n'
    'assert(not Game:GetProperty(k),"Duplicate action")\n'
    'Game:SetProperty(k,"dispatched")\n'
    'if hid~=nil then assert(Game.GetLocalPlayer()==hid,"Human player changed") end\n'
    'if chk_act then assert(p:IsTurnActive(),"Target turn is not active") end\n'
    "end\n"
    "CIVAI_GUARD_V=1\n"
)


def _param_lua(arg: dict[str, Any]) -> str:
    key, value = arg["key"], arg["value"]
    if type(value) is bool:
        return str(value).lower()
    if type(value) is int:
        return str(value)
    if key == "PARAM_YIELD_TYPE":
        return "assert(GameInfo.Yields[" + lua_string(value) + "]).Index"
    if key == "PARAM_INSERT_MODE":
        return "assert(PlayerOperations[" + lua_string(value) + "])"
    if key == "PARAM_UNIT_TYPE":
        return "assert(GameInfo.Units[" + lua_string(value) + "]).Hash"
    if key in _HASH_PARAMS:
        return "assert(GameInfo." + _HASH_PARAMS[key] + "[" + lua_string(value) + "]).Hash"
    if key in _INDEX_PARAMS:
        return "assert(GameInfo." + _INDEX_PARAMS[key] + "[" + lua_string(value) + "]).Index"
    if key == "PARAM_CITY_DEST" and isinstance(value, str):
        return lua_string(value)
    return json.dumps(value, ensure_ascii=False)


def _unit_param_lua(arg: dict[str, Any]) -> str:
    key, value = arg["key"], arg["value"]
    if key == "PARAM_DISTRICT_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Districts[" + lua_string(value) + "]).Hash"
    if key == "PARAM_IMPROVEMENT_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Improvements[" + lua_string(value) + "]).Index"
    if key == "PARAM_PROJECT_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Projects[" + lua_string(value) + "]).Hash"
    if key == "PARAM_BUILDING_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Buildings[" + lua_string(value) + "]).Hash"
    if key == "PARAM_RESOURCE_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Resources[" + lua_string(value) + "]).Index"
    if key == "PARAM_UNIT_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Units[" + lua_string(value) + "]).Hash"
    if key == "PARAM_WMD_TYPE" and isinstance(value, str):
        return "assert(GameInfo.WMDs[" + lua_string(value) + "]).Index"
    if key == "PARAM_PROMOTION_TYPE" and isinstance(value, str):
        return "assert(GameInfo.UnitPromotions[" + lua_string(value) + "]).Index"
    if key == "PARAM_MILITARY_FORMATION_TYPE" and isinstance(value, str):
        return "assert(MilitaryFormationTypes[" + lua_string(value) + "])"
    if key == "PARAM_FLAGS" and isinstance(value, str):
        return "assert(CityDestroyDirectives[" + lua_string(value) + "])"
    if key == "PARAM_YIELD_TYPE" and isinstance(value, str):
        return "assert(GameInfo.Yields[" + lua_string(value) + "]).Index"
    return _param_lua(arg)


def _city_cmd_param_lua(arg: dict[str, Any]) -> str:
    key, value = arg["key"], arg["value"]
    if type(value) is int:
        return str(value)
    if key == "PARAM_UNIT_TYPE":
        return "assert(GameInfo.Units[" + lua_string(value) + "]).Hash"
    if key == "PARAM_BUILDING_TYPE":
        return "assert(GameInfo.Buildings[" + lua_string(value) + "]).Hash"
    if key == "PARAM_DISTRICT_TYPE":
        return "assert(GameInfo.Districts[" + lua_string(value) + "]).Hash"
    if key == "PARAM_YIELD_TYPE":
        return "assert(GameInfo.Yields[" + lua_string(value) + "]).Index"
    if key == "PARAM_FLAGS" and isinstance(value, str):
        return "assert(CityDestroyDirectives[" + lua_string(value) + "])"
    if key == "PARAM_MILITARY_FORMATION_TYPE" and isinstance(value, str):
        return "assert(MilitaryFormationTypes[" + lua_string(value) + "])"
    return json.dumps(value, ensure_ascii=False)


def _production_params_lua(action: dict[str, Any]) -> str:
    mode = action.get("operation") or "EXCLUSIVE"
    if mode not in {"EXCLUSIVE", "APPEND", "REMOVE_AT", "SWAP", "MOVE_TO", "REPLACE_AT"}:
        raise ValueError(f"Unknown production mode: {mode!r}")
    code = f"params[CityOperationTypes.PARAM_INSERT_MODE]=CityOperationTypes.VALUE_{mode};\n"
    if mode in {"EXCLUSIVE", "APPEND", "REPLACE_AT"}:
        table, key = {
            "UNIT": ("Units", "PARAM_UNIT_TYPE"),
            "BUILDING": ("Buildings", "PARAM_BUILDING_TYPE"),
            "DISTRICT": ("Districts", "PARAM_DISTRICT_TYPE"),
            "PROJECT": ("Projects", "PARAM_PROJECT_TYPE"),
        }[action["item_type"]]
        code += f'local row=assert(GameInfo.{table}[{lua_string(action["item"])}]);params[CityOperationTypes.{key}]=row.Hash;\n'
    for p in action.get("parameters") or ():
        if p["key"] == "PARAM_MILITARY_FORMATION_TYPE" and isinstance(p["value"], str):
            code += f'params[CityOperationTypes.MILITARY_FORMATION_TYPE]=assert(MilitaryFormationTypes[{lua_string(p["value"])}]);\n'
        else:
            code += f'params[assert(CityOperationTypes[{lua_string(p["key"])}])]={integer(p["value"], "production parameter")};\n'
    return code


def _player_setup_lua(action: dict[str, Any], player: int) -> str:
    op = str(action["operation"])
    if op in _PLAYER_EXCLUDED:
        raise ValueError(f"Forbidden player operation: {op!r}")
    code = "local params={}\n"
    for arg in action.get("parameters") or ():
        code += "params[assert(PlayerOperations[" + lua_string(arg["key"]) + "])]=" + _param_lua(arg) + "\n"
    if op == "ASSIGN_GOVERNOR" and not any(p["key"] == "PARAM_PLAYER_ONE" for p in action.get("parameters") or ()):
        code += f"params[PlayerOperations.PARAM_PLAYER_ONE]={player}\n"
    return code + "local operation=assert(PlayerOperations[" + lua_string(op) + "])\n"


def _exec_guard(t: Tuner, state_meta: dict[str, Any], action_id: str) -> None:
    gid = lua_string(state_meta["game_id"])
    turn = integer(state_meta["turn"], "turn")
    pid = integer(state_meta["player_id"], "player_id")
    aid = lua_string(action_id)
    hid = str(integer(state_meta["human_player_id"], "human_player_id"))
    chk_act = "true" if state_meta.get("has_external_control", True) else "false"
    call = f"CIVAI_GUARD({gid},{turn},{pid},{aid},{hid},{chk_act})"
    lines = t.execute(f'if CIVAI_GUARD_V==1 then {call} else print("CIVAI_NEED_GUARD") end')
    if any(l == "CIVAI_NEED_GUARD" for l in lines):
        t.execute(_GUARD_FN_LUA + call)


def _ui_action_lua(a: dict[str, Any], player: int, human: int) -> str:
    kind = a["kind"]
    if kind == "player_operation":
        setup = _player_setup_lua(a, player)
        return (
            f'assert(Game.GetLocalPlayer()=={human},"Human changed");\n'
            + setup
            + f'assert(UI.CanStartPlayerOperation({player},operation,params,false),"Player operation rejected by game rules")\n'
            + f'UI.RequestPlayerOperation({player},operation,params);print("PLAYER_OPERATION_REQUEST_RETURNED")'
        )
    head = f'assert(Game.GetLocalPlayer()=={human},"Human local player changed")\n'
    if kind == "set_government":
        return head + (
            f'local culture=Players[{player}]:GetCulture();local row=assert(GameInfo.Governments[{lua_string(a["item"])}]);'
            f'assert(culture:CanChangeGovernment(row.Hash),"Government change rejected");'
            f'assert(culture:RequestChangeGovernment(row.Hash),"Government request rejected");print("GOVERNMENT_REQUEST_RETURNED")'
        )
    if kind == "set_policies":
        body = f"local culture=Players[{player}]:GetCulture();local clear={{}};local add={{}}\n"
        for c in a["policies"]:
            body += f"clear[#clear+1]={integer(c['slot'], 'policy_slot')}\n"
            if c.get("policy") is not None:
                body += f'add[{c["slot"]}]=assert(GameInfo.Policies[{lua_string(c["policy"])}]).Hash\n'
        return head + body + 'assert(culture:RequestPolicyChanges(clear,add),"Policy request rejected");print("POLICIES_REQUEST_RETURNED")'
    if kind == "city_command":
        cid = integer(a["city_id"], "city_id")
        target_lua = f"Players[{player}]:GetDistricts():FindID({cid})" if a.get("item_type") == "DISTRICT" else f"CityManager.GetCity({player},{cid})"
        body = f'local c=assert({target_lua});local command=assert(CityCommandTypes[{lua_string(a["operation"])}]);local params={{}}\n'
        for arg in a.get("parameters") or ():
            body += "params[assert(CityCommandTypes[" + lua_string(arg["key"]) + "])]=" + _city_cmd_param_lua(arg) + "\n"
        return head + body + 'assert(CityManager.CanStartCommand(c,command,params,false),"City command rejected by game rules");CityManager.RequestCommand(c,command,params);print("CITY_COMMAND_REQUEST_RETURNED")'
    if kind in {"unit_operation", "unit_command"}:
        uid = integer(a["unit_id"], "unit_id")
        cmd = kind == "unit_command"
        enum = "UnitCommandTypes" if cmd else "UnitOperationTypes"
        table = "UnitCommands" if cmd else "UnitOperations"
        method = "Command" if cmd else "Operation"
        body = f'local u=assert(UnitManager.GetUnit({player},{uid}),"Unit missing");local r=assert(GameInfo.{table}[{lua_string(a["operation"])}]);local params={{}}\n'
        for arg in a.get("parameters") or ():
            body += f"params[assert({enum}[{lua_string(arg['key'])}])]={_unit_param_lua(arg)}\n"
        if cmd:
            query = "UnitManager.CanStartCommand(u,r.Hash,params,false)"
        elif a["operation"] in _ESPIONAGE_TARGET_OPS:
            query = "true"
        else:
            query = "UnitManager.CanStartOperation(u,r.Hash,nil,params,false)"
        body += f'assert({query},"Unit request rejected by game rules")\n'
        body += f'UnitManager.Request{method}(u,r.Hash,params);print("UNIT_REQUEST_RETURNED|{a["operation"]}|{uid}")'
        return head + body
    cid = integer(a["city_id"], "city_id")
    return head + f'local c=assert(CityManager.GetCity({player},{cid}),"City missing");local params={{}}\n' + _production_params_lua(a) + """
assert(CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,false),"Production rejected by game rules")
CityManager.RequestOperation(c,CityOperationTypes.BUILD,params)
print("PRODUCTION_REQUEST_RETURNED")"""


def _action_lua(a: dict[str, Any], state_meta: dict[str, Any], action_id: str) -> str:
    kind = a["kind"]
    pid = integer(state_meta["player_id"], "player_id")
    turn = integer(state_meta["turn"], "turn")
    hid = integer(state_meta["human_player_id"], "human_player_id")
    gid = state_meta["game_id"]
    header = (
        f'assert(Game:GetProperty("CIVAI_TEST_ID")=={lua_string(gid)},"Wrong test game")\n'
        f'assert(Game.GetCurrentGameTurn()=={turn},"Stale decision")\n'
        f'local p=assert(Players[{pid}],"Missing player")\n'
        'assert(not p:IsHuman(),"Refusing to control a human")\n'
        'assert(not GameConfiguration.IsAnyMultiplayer(),"Single-player only")\n'
        f'local k={lua_string("CIVAI_ACTION_" + action_id)}\n'
        'assert(not Game:GetProperty(k),"Duplicate action")\n'
        'Game:SetProperty(k,"dispatched")\n'
        f'assert(Game.GetLocalPlayer()=={hid},"Human player changed")\n'
    )
    if state_meta.get("has_external_control", True):
        header += 'assert(p:IsTurnActive(),"Target turn is not active")\n'

    if kind == "set_research":
        body = f'''local r=assert(GameInfo.Technologies[{lua_string(a["tech"])}]);local te=p:GetTechs()
assert(te:CanResearch(r.Index) and not te:HasTech(r.Index),"Research no longer legal")
te:SetResearchingTech(r.Index)
assert(te:GetResearchingTech()==r.Index or te:HasTech(r.Index),"Research readback mismatch")
print("RESEARCH_VERIFIED|"..r.TechnologyType)'''
    elif kind == "set_civic":
        body = f'''local r=assert(GameInfo.Civics[{lua_string(a["civic"])}]);local cu=p:GetCulture()
assert(not cu:HasCivic(r.Index),"Civic already complete")
cu:SetProgressingCivic(r.Index)
assert(cu:GetProgressingCivic()==r.Index or cu:HasCivic(r.Index),"Civic readback mismatch")
print("CIVIC_VERIFIED|"..r.CivicType)'''
    elif kind == "declare_war":
        war_type = str(a.get("operation") or "SURPRISE_WAR")
        tp = integer(a["target_player"], "target_player")
        body = f'''local d=p:GetDiplomacy();local wt=assert(WarTypes[{lua_string(war_type)}],"Unknown war type");assert(d:CanDeclareWarOn({tp},wt),"War no longer legal")
d:DeclareWarOn({tp},wt,false)
assert(d:IsAtWarWith({tp}),"War readback mismatch")
print("WAR_VERIFIED|{tp}|"..{lua_string(war_type)})'''
    else:
        raise ValueError(f"Unsupported GameCore action dispatch: {kind!r}")
    return header + body + f'\nGame:SetProperty({lua_string("CIVAI_ACTION_" + action_id)},"returned")'


def _inspect_move_combined(t: Tuner, action: dict[str, Any], state_meta: dict[str, Any]) -> dict[str, Any] | None:
    params = {p["key"]: p["value"] for p in action.get("parameters") or ()}
    if set(params) - {"PARAM_X", "PARAM_Y", "PARAM_MODIFIERS"} or params.get("PARAM_MODIFIERS", 0) != 0:
        return None
    if any(type(params.get(k)) is not int for k in ("PARAM_X", "PARAM_Y")):
        raise ValueError("Movement coordinates must be integers")
    actor = integer(state_meta["player_id"], "actor")
    human = integer(state_meta["human_player_id"], "human")
    turn = integer(state_meta["turn"], "turn")
    uid = integer(action["unit_id"], "unit_id")
    if actor == human:
        raise ValueError("Explicit nonhuman request query required")
    p_lines = "\n".join(f'params[assert(UnitOperationTypes[{lua_string(v["key"])}])]={_unit_param_lua(v)}' for v in action["parameters"])
    code = _guard(state_meta["game_id"], human) + f'''assert({ui_turn_lua(turn, human)},"Turn changed");local p=assert(Players[{actor}]);if p:IsHuman() or not p:IsTurnActive() then error("Query actor is not an active computer civilization") end;
local u=assert(UnitManager.GetUnit({actor},{uid}));assert(u:GetOwner()=={actor});
local target=assert(Map.GetPlot({params["PARAM_X"]},{params["PARAM_Y"]}));
local info=UnitManager.GetMoveToPathEx(u,target:GetIndex());
assert(type(info)=="table" and type(info.plots)=="table","Missing normal movement path result");
local plen=#info.plots;local can=false;
if plen>0 then
 local row=assert(GameInfo.UnitOperations["UNITOPERATION_MOVE_TO"]);local params={{}};{p_lines}
 can=UnitManager.CanStartOperation(u,row.Hash,nil,params,false);assert(type(can)=="boolean","Missing normal request legality result")
end
print("CIVAI_JSON|"..CivAIEncode({{path_length=plen,can_start=can}}))'''
    ser = lua_text("serialization.lua")
    for attempt in range(UI_CATCH_UP_READS + 1):
        try:
            res = read_blob(t.execute(ser + code, context="InGame"))
            break
        except RuntimeError as error:
            if "not an active computer civilization" not in str(error):
                raise
            core = t.execute(f'print("CIVAI_CORE|"..Game.GetCurrentGameTurn().."|"..tostring(Players[{actor}]:IsTurnActive()).."|"..tostring(Players[{human}]:IsTurnActive()))')
            if core != [f"CIVAI_CORE|{turn}|true|false"] or attempt == UI_CATCH_UP_READS:
                raise
            time.sleep(UI_CATCH_UP_PAUSE)
    plen = res["path_length"]
    path = {"source": "UnitManager.GetMoveToPathEx", "path_length": plen, "blocked": plen == 0, "code": "ENGINE_NO_MOVE_PATH" if plen == 0 else None}
    if path["blocked"]:
        return path
    can = res["can_start"]
    return {"source": "UnitManager.CanStartOperation", "can_start": can, "blocked": not can, "code": None if can else "ENGINE_REQUEST_UNAVAILABLE", "movement_path": path}


def is_batchable_wave_action(action: dict[str, Any]) -> bool:
    if not isinstance(action, dict):
        return False
    kind, op = action.get("kind"), action.get("operation")
    if kind == "unit_operation":
        if action.get("target_unit_id") is not None or type(action.get("unit_id")) is not int:
            return False
        if op == "UNITOPERATION_MOVE_TO":
            params = {p["key"]: p["value"] for p in (action.get("parameters") or ()) if isinstance(p, dict) and "key" in p}
            return not (set(params) - {"PARAM_X", "PARAM_Y", "PARAM_MODIFIERS"}) and params.get("PARAM_MODIFIERS", 0) == 0 and type(params.get("PARAM_X")) is int and type(params.get("PARAM_Y")) is int
        return op in _BATCH_UNIT_OPS
    if kind == "unit_command":
        return op in _BATCH_UNIT_CMDS and type(action.get("unit_id")) is int
    if kind == "production":
        return (op or "EXCLUSIVE") in {"EXCLUSIVE", "APPEND"} and type(action.get("city_id")) is int and action.get("item_type") in {"UNIT", "BUILDING", "DISTRICT", "PROJECT"} and isinstance(action.get("item"), str)
    if kind == "city_command":
        return op in _BATCH_CITY_CMDS and type(action.get("city_id")) is int
    if kind == "player_operation":
        return op in _BATCH_PLAYER_OPS and isinstance(action.get("parameters"), list)
    return False


def inspect_wave_actions(t: Tuner, actions: list[dict[str, Any]], state_meta: dict[str, Any]) -> dict[int, dict[str, Any]]:
    if len(actions) < 2:
        return {}
    occupied = {tuple(xy) for xy in (state_meta.get("occupied_unit_xys") or ())}
    actor = integer(state_meta["player_id"], "actor")
    human = integer(state_meta["human_player_id"], "human")
    turn = integer(state_meta["turn"], "turn")
    if actor == human:
        return {}
    specs: list[tuple[str, int, Any, dict[str, Any]]] = []
    seen_units: set[int] = set()
    claimed_dests: set[tuple[int, int]] = set()
    seen_prod_cities: set[int] = set()
    seen_governors: set[str] = set()
    seen_prod = False
    for idx, act in enumerate(actions):
        if not is_batchable_wave_action(act):
            break
        kind, op = act.get("kind"), act.get("operation")
        if kind == "unit_operation":
            uid = act["unit_id"]
            if uid in seen_units:
                break
            seen_units.add(uid)
            if op == "UNITOPERATION_MOVE_TO":
                ps = {p["key"]: p["value"] for p in act["parameters"]}
                dest = (ps["PARAM_X"], ps["PARAM_Y"])
                if dest in occupied or dest in claimed_dests:
                    break
                claimed_dests.add(dest)
                specs.append(("move", idx, (uid, dest[0], dest[1], act["parameters"]), act))
            else:
                if op in _BATCH_TERMINAL_OPS:
                    claimed_dests.clear()
                    occupied.clear()
                specs.append(("unit_op", idx, (uid, op, act.get("parameters") or []), act))
        elif kind == "unit_command":
            uid = act["unit_id"]
            if uid in seen_units:
                break
            seen_units.add(uid)
            specs.append(("unit_cmd", idx, (uid, op, act.get("parameters") or []), act))
        elif kind == "production":
            cid = act["city_id"]
            if seen_prod or cid in seen_prod_cities:
                break
            seen_prod = True
            seen_prod_cities.add(cid)
            specs.append(("production", idx, (cid,), act))
        elif kind == "city_command":
            specs.append(("city_cmd", idx, (act["city_id"], op, act.get("item_type") == "DISTRICT", act.get("parameters") or []), act))
        elif kind == "player_operation":
            ps = {p["key"]: p["value"] for p in act["parameters"]}
            if op in {"ASSIGN_GOVERNOR", "PROMOTE_GOVERNOR"}:
                gt = ps.get("PARAM_GOVERNOR_TYPE")
                if not isinstance(gt, str) or gt in seen_governors:
                    break
                seen_governors.add(gt)
            elif op == "GIVE_INFLUENCE_TOKEN":
                break
            specs.append(("player_op", idx, (), act))
    if len(specs) < 2:
        return {}

    checks = []
    need_move_row = False
    emitted = []
    for cat, idx, meta, act in specs:
        if cat == "move":
            need_move_row = True
            uid, tx, ty, plist = meta
            p_lines = ";".join(f'params[assert(UnitOperationTypes[{lua_string(v["key"])}])]={_unit_param_lua(v)}' for v in plist)
            checks.append(
                f'do local u=UnitManager.GetUnit({actor},{uid});local target=Map.GetPlot({tx},{ty});'
                f'if u and u:GetOwner()=={actor} and target then local info=UnitManager.GetMoveToPathEx(u,target:GetIndex());'
                f'local plen=(type(info)=="table" and type(info.plots)=="table") and #info.plots or -1;local can=false;'
                f'if plen>0 then local params={{}}' + (f';{p_lines};' if p_lines else ';') + 'can=UnitManager.CanStartOperation(u,moveRow.Hash,nil,params,false) end;'
                f'out["{idx}"]={{path_length=plen,can_start=can}} end end'
            )
        elif cat == "unit_op":
            uid, op, plist = meta
            p_lines = ";".join(f'params[assert(UnitOperationTypes[{lua_string(v["key"])}])]={_unit_param_lua(v)}' for v in plist)
            p_stmt = (p_lines + ";") if p_lines else ""
            checks.append(
                f'do local u=UnitManager.GetUnit({actor},{uid});local row=GameInfo.UnitOperations[{lua_string(op)}];'
                f'if u and u:GetOwner()=={actor} and row then local params={{}};{p_stmt}'
                f'local can=UnitManager.CanStartOperation(u,row.Hash,nil,params,false);out["{idx}"]={{can_start=can}} end end'
            )
        elif cat == "unit_cmd":
            uid, op, plist = meta
            p_lines = ";".join(f'params[assert(UnitCommandTypes[{lua_string(v["key"])}])]={_unit_param_lua(v)}' for v in plist)
            p_stmt = (p_lines + ";") if p_lines else ""
            checks.append(
                f'do local u=UnitManager.GetUnit({actor},{uid});local row=GameInfo.UnitCommands[{lua_string(op)}];'
                f'if u and u:GetOwner()=={actor} and row then local params={{}};{p_stmt}'
                f'local can=UnitManager.CanStartCommand(u,row.Hash,params,false);out["{idx}"]={{can_start=can}} end end'
            )
        elif cat == "production":
            (cid,) = meta
            p_code = _production_params_lua(act).replace("\n", " ")
            checks.append(
                f'do local c=CityManager.GetCity({actor},{cid});if c and c:GetOwner()=={actor} then '
                f'local params={{}};{p_code}local can=CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,false);out["{idx}"]={{can_start=can}} end end'
            )
        elif cat == "city_cmd":
            cid, op, is_dist, plist = meta
            p_lines = ";".join(f'params[assert(CityCommandTypes[{lua_string(v["key"])}])]={_city_cmd_param_lua(v)}' for v in plist)
            p_stmt = (p_lines + ";") if p_lines else ""
            getter = f"local c=Players[{actor}]:GetDistricts():FindID({cid});if c then " if is_dist else f"local c=CityManager.GetCity({actor},{cid});if c and c:GetOwner()=={actor} then "
            checks.append(f'do {getter}local command=CityCommandTypes[{lua_string(op)}];if command then local params={{}};{p_stmt}local can=CityManager.CanStartCommand(c,command,params,false);out["{idx}"]={{can_start=can}} end end end')
        elif cat == "player_op":
            setup_stmts = ";".join(ln.strip().rstrip(";") for ln in _player_setup_lua(act, actor).splitlines() if ln.strip())
            checks.append(f'do {setup_stmts};local can=UI.CanStartPlayerOperation({actor},operation,params,false);out["{idx}"]={{can_start=can}} end')
        emitted.append((cat, idx))

    if len(emitted) < 2:
        return {}
    move_decl = 'local moveRow=assert(GameInfo.UnitOperations["UNITOPERATION_MOVE_TO"]);' if need_move_row else ""
    code = (
        lua_text("serialization.lua")
        + _guard(state_meta["game_id"], human)
        + f'assert({ui_turn_lua(turn, human)},"Turn changed");local p=assert(Players[{actor}]);'
        + f'if p:IsHuman() or not p:IsTurnActive() then error("Query actor is not an active computer civilization") end;\n'
        + f"{move_decl}local out={{}};\n"
        + "\n".join(checks)
        + '\nprint("CIVAI_JSON|"..CivAIEncode(out))'
    )
    res = None
    for attempt in range(UI_CATCH_UP_READS + 1):
        try:
            res = read_blob(t.execute(code, context="InGame"))
            break
        except RuntimeError as error:
            if "not an active computer civilization" not in str(error):
                raise
            core = t.execute(f'print("CIVAI_CORE|"..Game.GetCurrentGameTurn().."|"..tostring(Players[{actor}]:IsTurnActive()).."|"..tostring(Players[{human}]:IsTurnActive()))')
            if core != [f"CIVAI_CORE|{turn}|true|false"] or attempt == UI_CATCH_UP_READS:
                raise
            time.sleep(UI_CATCH_UP_PAUSE)
    if not isinstance(res, dict):
        return {}
    sources = {
        "move": "UnitManager.CanStartOperation",
        "unit_op": "UnitManager.CanStartOperation",
        "unit_cmd": "UnitManager.CanStartCommand",
        "production": "CityManager.CanStartOperation",
        "city_cmd": "CityManager.CanStartCommand",
        "player_op": "UI.CanStartPlayerOperation",
    }
    out: dict[int, dict[str, Any]] = {}
    for cat, idx in emitted:
        row = res.get(str(idx))
        if not isinstance(row, dict):
            continue
        can = row.get("can_start")
        if cat == "move":
            plen = row.get("path_length")
            if type(plen) is int and plen > 0 and can is True:
                out[idx] = {
                    "source": sources[cat],
                    "can_start": True,
                    "blocked": False,
                    "code": None,
                    "movement_path": {"source": "UnitManager.GetMoveToPathEx", "path_length": plen, "blocked": False, "code": None},
                    "batched_wave_preflight": True,
                }
        elif can is True:
            out[idx] = {"source": sources[cat], "can_start": True, "blocked": False, "code": None, "batched_wave_preflight": True}
    return out


def inspect_request(t: Tuner, action: dict[str, Any], state_meta: dict[str, Any]) -> dict[str, Any] | None:
    kind, op = action.get("kind"), action.get("operation")
    if kind == "unit_operation" and op == "UNITOPERATION_MOVE_TO":
        combined = _inspect_move_combined(t, action, state_meta)
        if combined is not None:
            return combined
    actor = integer(state_meta["player_id"], "actor")
    human = integer(state_meta["human_player_id"], "human")
    turn = integer(state_meta["turn"], "turn")
    ser = lua_text("serialization.lua")
    guard = _guard(state_meta["game_id"], human) + f'assert({ui_turn_lua(turn, human)},"Turn changed");local p=assert(Players[{actor}]);if p:IsHuman() or not p:IsTurnActive() then error("Query actor is not an active computer civilization") end;\n'

    def _run_ig(body: str) -> Any:
        for attempt in range(UI_CATCH_UP_READS + 1):
            try:
                return read_blob(t.execute(ser + guard + body, context="InGame"))
            except RuntimeError as err:
                if "not an active computer civilization" not in str(err):
                    raise
                core = t.execute(f'print("CIVAI_CORE|"..Game.GetCurrentGameTurn().."|"..tostring(Players[{actor}]:IsTurnActive()).."|"..tostring(Players[{human}]:IsTurnActive()))')
                if core != [f"CIVAI_CORE|{turn}|true|false"] or attempt == UI_CATCH_UP_READS:
                    raise
                time.sleep(UI_CATCH_UP_PAUSE)

    if kind == "unit_operation":
        uid = integer(action["unit_id"], "unit_id")
        if op in _ESPIONAGE_TARGET_OPS:
            return None
        p_lines = "\n".join(f'params[assert(UnitOperationTypes[{lua_string(v["key"])}])]={_unit_param_lua(v)}' for v in action.get("parameters") or ())
        p_sep = f"\n{p_lines}\n" if p_lines else "\n"
        res = _run_ig(f'local u=assert(UnitManager.GetUnit({actor},{uid}));local row=assert(GameInfo.UnitOperations[{lua_string(op)}]);local params={{}}{p_sep}local can=UnitManager.CanStartOperation(u,row.Hash,nil,params,false);print("CIVAI_JSON|"..CivAIEncode({{can_start=can}}))')
        can = res["can_start"]
        return {"source": "UnitManager.CanStartOperation", "can_start": can, "blocked": not can, "code": None if can else "ENGINE_REQUEST_UNAVAILABLE"}
    if kind == "unit_command":
        uid = integer(action["unit_id"], "unit_id")
        p_lines = "\n".join(f'params[assert(UnitCommandTypes[{lua_string(v["key"])}])]={_unit_param_lua(v)}' for v in action.get("parameters") or ())
        p_sep = f"\n{p_lines}\n" if p_lines else "\n"
        res = _run_ig(f'local u=assert(UnitManager.GetUnit({actor},{uid}));local row=assert(GameInfo.UnitCommands[{lua_string(op)}]);local params={{}}{p_sep}local can=UnitManager.CanStartCommand(u,row.Hash,params,false);print("CIVAI_JSON|"..CivAIEncode({{can_start=can}}))')
        can = res["can_start"]
        return {"source": "UnitManager.CanStartCommand", "can_start": can, "blocked": not can, "code": None if can else "ENGINE_REQUEST_UNAVAILABLE"}
    if kind == "production":
        cid = integer(action["city_id"], "city_id")
        res = _run_ig(f'local c=assert(CityManager.GetCity({actor},{cid}));local params={{}};\n{_production_params_lua(action)}\nlocal can=CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,false);print("CIVAI_JSON|"..CivAIEncode({{can_start=can}}))')
        can = res["can_start"]
        return {"source": "CityManager.CanStartOperation", "can_start": can, "blocked": not can, "code": None if can else "ENGINE_REQUEST_UNAVAILABLE"}
    if kind == "city_command":
        cid = integer(action["city_id"], "city_id")
        getter = f"Players[{actor}]:GetDistricts():FindID({cid})" if action.get("item_type") == "DISTRICT" else f"CityManager.GetCity({actor},{cid})"
        p_lines = "\n".join(f'params[assert(CityCommandTypes[{lua_string(v["key"])}])]={_city_cmd_param_lua(v)}' for v in action.get("parameters") or ())
        p_sep = f"\n{p_lines}\n" if p_lines else "\n"
        res = _run_ig(f'local c=assert({getter});local command=assert(CityCommandTypes[{lua_string(op)}]);local params={{}}{p_sep}local can=CityManager.CanStartCommand(c,command,params,false);print("CIVAI_JSON|"..CivAIEncode({{can_start=can}}))')
        can = res["can_start"]
        return {"source": "CityManager.CanStartCommand", "can_start": can, "blocked": not can, "code": None if can else "ENGINE_REQUEST_UNAVAILABLE"}
    if kind == "player_operation":
        setup = _player_setup_lua(action, actor)
        res = _run_ig(f'{setup}\nlocal can=UI.CanStartPlayerOperation({actor},operation,params,false);print("CIVAI_JSON|"..CivAIEncode({{can_start=can}}))')
        can = res["can_start"]
        return {"source": "UI.CanStartPlayerOperation", "can_start": can, "blocked": not can, "code": None if can else "ENGINE_REQUEST_UNAVAILABLE"}
    return None


def dispatch_single_action(
    t: Tuner,
    hooks,
    action: dict[str, Any],
    action_id: str,
    state_meta: dict[str, Any],
    *,
    watch_gp_works: bool = False,
    settle_polls: int = 0,
    settle_pause: float = 0.05,
    want_full_snapshot: bool = True,
) -> dict[str, Any]:
    """Execute one structured action under Frida grants and return raw engine output + optional readback."""
    player = integer(state_meta["player_id"], "player_id")
    human = integer(state_meta["human_player_id"], "human_player_id")
    kind = action["kind"]
    op = action.get("operation")
    ser = lua_text("serialization.lua")
    guard = _guard(state_meta["game_id"], human)

    gp_watching = kind == "unit_command" and op == "UNITCOMMAND_ACTIVATE_GREAT_PERSON"
    if gp_watching:
        uid = integer(action["unit_id"], "unit_id")
        clear = "if CivAIGreatPersonActivationListener then Events.UnitGreatPersonActivated.Remove(CivAIGreatPersonActivationListener);CivAIGreatPersonActivationListener=nil end\nif CivAIGreatWorkCreatedListener then Events.GreatWorkCreated.Remove(CivAIGreatWorkCreatedListener);CivAIGreatWorkCreatedListener=nil end\n"
        t.execute(
            guard
            + clear
            + ser
            + f"""
local events=CivAIArray(); CivAIGreatPersonActivationEvents=events
CivAIGreatPersonActivationListener=function(owner,unit,class,person) if owner=={player} and unit=={uid} then events[#events+1]={{owner=owner,unit=unit,class=class,person=person}} end end
Events.UnitGreatPersonActivated.Add(CivAIGreatPersonActivationListener)
if {str(bool(watch_gp_works)).lower()} then
 CivAIGreatWorkCreatedListener=function(owner,creator,x,y,building,work) if owner=={player} then events[#events+1]={{owner=owner,creator=creator,x=x,y=y,building=building,work=work}} end end
 Events.GreatWorkCreated.Add(CivAIGreatWorkCreatedListener)
end""",
            context="InGame",
        )

    activations = None
    try:
        if kind in UI_ACTION_KINDS:
            _exec_guard(t, state_meta, action_id)
            hooks.authorize(t, player, action)
            if op in GREAT_PERSON_AWARDS:
                person = next(p["value"] for p in action["parameters"] if p["key"] == "PARAM_GREAT_PERSON_INDIVIDUAL_TYPE")
                hooks.allow_great_person(player, person)
            try:
                output = t.execute(_ui_action_lua(action, player, human), context="InGame")
                if hooks.status()["grant"] is not None:
                    raise RuntimeError("Native request grant was not consumed")
            finally:
                hooks.clear_grant()
        else:
            output = t.execute(_action_lua(action, state_meta, action_id))

        if gp_watching:
            for attempt in range(6):
                if attempt > 0:
                    time.sleep(0.03)
                activations = read_blob(t.execute(guard + ser + 'print("CIVAI_JSON|"..CivAIEncode(CivAIGreatPersonActivationEvents))', context="InGame"))
                if isinstance(activations, list) and activations:
                    break
    finally:
        if gp_watching:
            try:
                t.execute(guard + "if CivAIGreatPersonActivationListener then Events.UnitGreatPersonActivated.Remove(CivAIGreatPersonActivationListener);CivAIGreatPersonActivationListener=nil end\nif CivAIGreatWorkCreatedListener then Events.GreatWorkCreated.Remove(CivAIGreatWorkCreatedListener);CivAIGreatWorkCreatedListener=nil end\nCivAIGreatPersonActivationEvents=nil", context="InGame")
            except Exception as exc:
                print(f"[cleanup warn] failed to remove GP listener: {exc}", file=sys.stderr, flush=True)

    snapshots: list[dict[str, Any]] = []
    if want_full_snapshot:
        snapshots.append(snapshot_observe(t, hooks, player))
        for _ in range(max(0, int(settle_polls))):
            time.sleep(settle_pause)
            snapshots.append(snapshot_observe(t, hooks, player))
    return {"output": output, "activations": activations, "snapshots": snapshots}


def dispatch_wave_batch(
    t: Tuner,
    hooks,
    items: list[dict[str, Any]],
    state_meta: dict[str, Any],
) -> dict[str, Any]:
    """Execute a contiguous wave of UI/GameCore actions in ONE WebSocket round-trip!

    Runs lazy batch preflight (`inspect_wave_actions`), invalidates production/mutating caches
    cleanly on the spot, dispatches each preflight-passing action, and returns receipts + a single
    wave-end raw snapshot (or lightweight probe when caller requests).
    """
    player = integer(state_meta["player_id"], "player_id")
    human = integer(state_meta["human_player_id"], "human_player_id")
    actions = [it["action"] for it in items]
    batched_preflights: dict[int, dict[str, Any]] | None = None
    occupied = {tuple(xy) for xy in (state_meta.get("occupied_unit_xys") or ())}
    results: list[dict[str, Any]] = []
    any_dispatched = False

    for idx, item in enumerate(items):
        action = item["action"]
        action_id = str(item["action_id"])
        kind, op = action.get("kind"), action.get("operation")
        preflight = None
        if is_batchable_wave_action(action):
            if batched_preflights is None:
                raw_batch = inspect_wave_actions(t, actions[idx:], state_meta | {"occupied_unit_xys": [list(xy) for xy in occupied]})
                batched_preflights = {idx + rel: pf for rel, pf in raw_batch.items()}
            preflight = batched_preflights.pop(idx, None)
        if preflight is None:
            preflight = inspect_request(t, action, state_meta)
        if preflight is not None and preflight.get("blocked"):
            results.append({"index": idx, "action_id": action_id, "dispatched": False, "preflight": preflight})
            batched_preflights = None
            continue

        remaining = actions[idx + 1 :]
        if (
            kind in {"set_government", "set_policies"}
            or (kind == "player_operation" and op not in _BATCH_PLAYER_OPS)
            or (kind == "city_command" and op not in {"SET_FOCUS", "RANGE_ATTACK"})
            or op in {"UNITOPERATION_FOUND_CITY", "UNITOPERATION_BUILD_IMPROVEMENT", "PURCHASE", "RECRUIT_GREAT_PERSON", "PATRONIZE_GREAT_PERSON", "LEVY_MILITARY", "UNITOPERATION_TELEPORT_TO_CITY"}
        ):
            batched_preflights = None
        elif kind == "production" and batched_preflights:
            for rem_i, rem_a in enumerate(remaining, start=idx + 1):
                if isinstance(rem_a, dict) and rem_a.get("kind") == "production":
                    batched_preflights.pop(rem_i, None)

        if kind == "unit_operation" and op == "UNITOPERATION_MOVE_TO":
            ps = {p["key"]: p["value"] for p in action.get("parameters") or ()}
            if "PARAM_X" in ps and "PARAM_Y" in ps:
                occupied.add((ps["PARAM_X"], ps["PARAM_Y"]))

        dis = dispatch_single_action(
            t,
            hooks,
            action,
            action_id,
            state_meta,
            watch_gp_works=bool(item.get("watch_gp_works")),
            settle_polls=0,
            want_full_snapshot=False,
        )
        any_dispatched = True
        results.append({"index": idx, "action_id": action_id, "dispatched": True, "preflight": preflight, "output": dis["output"], "activations": dis["activations"]})

    # Let async PURCHASE/FOUND/POLITICS/GP actions settle cleanly (at most 50ms when needed) and observe once!
    final_snapshot = None
    if any_dispatched:
        if any(
            it["action"].get("operation") in {"UNITOPERATION_FOUND_CITY", "UNITCOMMAND_ACTIVATE_GREAT_PERSON", "PATRONIZE_GREAT_PERSON", "PURCHASE"}
            or it["action"].get("kind") in {"set_government", "set_policies"}
            for it, res in zip(items, results)
            if res.get("dispatched")
        ):
            time.sleep(0.08)
        final_snapshot = snapshot_observe(t, hooks, player)
    return {"results": results, "final_snapshot": final_snapshot}


def execute_diplo_or_congress(t: Tuner, hooks, subop: str, params: dict[str, Any]) -> Any:
    ser = lua_text("serialization.lua")
    if subop == "diplomacy_request_session":
        actor = integer(params["actor"], "actor")
        target = integer(params["target"], "target")
        kind = str(params["kind"])
        action_type = str(params["action_type"])
        native_peer = bool(params.get("native_peer"))
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        _exec_guard(t, params["state_meta"], str(params["action_id"]))
        lines = t.execute(
            f'assert(Players[{actor}]:GetDiplomacy():IsDiplomaticActionValid({json.dumps(action_type)},{target},true),"Diplomacy request no longer legal");'
            f'print("CIVAI_HASH|"..DB.MakeHash({json.dumps(kind)}))',
            context="InGame",
        )
        op_hash = int(next(x.split("|", 1)[1] for x in lines if x.startswith("CIVAI_HASH|")))
        hooks.authorize_diplomacy(actor, "diplomacy_request", target, op_hash, native_peer=native_peer)
        try:
            output = t.execute(
                f'assert(DiplomacyManager.RequestSession({actor},{target},{json.dumps(kind)}),"Diplomacy request rejected");'
                f'print("CIVAI_SESSION|"..assert(DiplomacyManager.FindOpenSessionID({actor},{target})))',
                context="InGame",
            )
            if hooks.status()["grant"] is not None:
                raise RuntimeError("Diplomacy request grant not consumed")
        finally:
            hooks.clear_grant()
        session = int(next(x.split("|", 1)[1] for x in output if x.startswith("CIVAI_SESSION|")))
        pump_out = hooks.pump_diplomacy(t, actor, session)
        if native_peer:
            t.execute(
                f'if DiplomacyManager.IsSessionIDOpen({session}) then pcall(DiplomacyManager.CloseSession,{session}) end',
                context="InGame",
            )
        return {"session": session, "output": output + pump_out}

    if subop == "diplomacy_add_response":
        actor = integer(params["actor"], "actor")
        human = integer(params["human"], "human")
        session = integer(params["session_id"], "session_id")
        op_name = str(params["operation"])
        if op_name not in {"POSITIVE", "NEGATIVE"}:
            raise ValueError("Invalid diplomacy response operation")
        ticket = str(params["ticket"])
        _exec_guard(t, params["state_meta"], str(params["action_id"]))
        lines = t.execute(f'print("CIVAI_HASH|"..DB.MakeHash({json.dumps(op_name)}))', context="InGame")
        op_hash = int(next(x.split("|", 1)[1] for x in lines if x.startswith("CIVAI_HASH|")))
        hooks.authorize_diplomacy(actor, "diplomacy_response", session, op_hash, ticket)
        try:
            output = t.execute(
                f'assert(not Players[{actor}]:IsHuman());assert(Game.GetLocalPlayer()=={human});'
                f'assert(DiplomacyManager.IsSessionIDOpen({session}),"Session closed");'
                f'assert(DiplomacyManager.AddResponse({session},{actor},{json.dumps(op_name)}),"Reply rejected");'
                'print("DIPLOMACY_RESPONSE_RETURNED")',
                context="InGame",
            )
            if hooks.status()["grant"] is not None:
                raise RuntimeError("Diplomacy response grant not consumed")
        finally:
            hooks.clear_grant()
        return {"output": output + hooks.pump_diplomacy(t, actor, session)}

    if subop == "deal_send_response":
        actor = integer(params["actor"], "actor")
        target = integer(params["target"], "target")
        human = integer(params["human"], "human")
        op_name = str(params["operation"])
        if op_name not in {"ACCEPTED", "REJECTED", "CLOSED"}:
            raise ValueError("Invalid deal response operation")
        is_quote = bool(params.get("is_quote"))
        op_int = integer(params["operation_int"], "operation_int")
        ticket = str(params["ticket"])
        turn = integer(params["turn"], "turn")
        expected_items_json = json.dumps(params["items"], ensure_ascii=False, separators=(",", ":"), sort_keys=True)
        _exec_guard(t, params["state_meta"], str(params["action_id"]))
        if is_quote:
            code = f'''assert(not Players[{actor}]:IsHuman());local d=assert(DealManager.GetWorkingDeal(DealDirection.INCOMING,{actor},{target}));assert(d:IsValid());assert(CivAIEncode(CivAITradeItems(d))=={json.dumps(expected_items_json)},"Quote terms changed");DealManager.CopyIncomingToOutgoingWorkingDeal({actor},{target});assert(DealManager.AreWorkingDealsEqual({actor},{target}))'''
            out = t.execute(ser + TRADE_ITEMS_LUA + code, context="InGame")
            return {"output": out + hooks.publish_deal_quote(t, actor, target, op_int, ticket, turn)}
        hooks.authorize_deal_response(actor, target, op_int, ticket)
        code = f'''assert(not Players[{actor}]:IsHuman() and Game.GetLocalPlayer()=={human});local d=assert(DealManager.GetWorkingDeal(DealDirection.INCOMING,{actor},{target}));assert(d:IsValid());assert(CivAIEncode(CivAITradeItems(d))=={json.dumps(expected_items_json)},"Deal terms changed")
DealManager.CopyIncomingToOutgoingWorkingDeal({actor},{target});assert(DealManager.AreWorkingDealsEqual({actor},{target}));assert(DealManager.SendWorkingDeal(DealProposalAction.{op_name},{actor},{target})==1,"Deal reply was rejected");print("EXTERNAL_DEAL_RESPONSE_RETURNED")'''
        try:
            out = t.execute(ser + TRADE_ITEMS_LUA + code, context="InGame")
            if hooks.status()["grant"] is not None:
                raise RuntimeError("Deal reply grant was not consumed")
        finally:
            hooks.clear_grant()
        return {"output": out}

    if subop == "deal_build_and_send_draft":
        actor = integer(params["actor"], "actor")
        target = integer(params["target"], "target")
        human = integer(params["human"], "human")
        op_name = str(params["operation"])
        op_int = integer(params["operation_int"], "operation_int")
        turn = integer(params["turn"], "turn")
        peace = bool(params.get("peace"))
        human_draft = bool(params.get("human_draft"))
        destination = "human" if human_draft else str(params.get("destination", "bound"))
        parent_ticket = params.get("parent_ticket")
        append_stmts = str(params["append_lua"])
        # Note: instead of accepting arbitrary Lua from remote server, let's build append_lua strictly from structured terms locally!
        raise ValueError("Use structured deal_build_and_send_draft_v2")

    if subop == "deal_build_and_send_draft_v2":
        actor = integer(params["actor"], "actor")
        target = integer(params["target"], "target")
        human = integer(params["human"], "human")
        op_name = str(params["operation"])
        if op_name not in {"PROPOSED", "ADJUSTED", "DEMANDED"}:
            raise ValueError("Invalid deal draft operation")
        op_int = integer(params["operation_int"], "operation_int")
        turn = integer(params["turn"], "turn")
        peace = bool(params.get("peace"))
        human_draft = bool(params.get("human_draft"))
        destination = "human" if human_draft else str(params.get("destination", "bound"))
        parent_ticket = params.get("parent_ticket")
        session_id = params.get("session_id")
        terms_list = list(params.get("terms") or [])

        # Build 100% structured parameterized Civ 6 DealManager Lua strictly from integer/validated fields!
        code = ser + TRADE_ITEMS_LUA + f"""
assert(not Players[{actor}]:IsHuman() and Players[{target}]:IsHuman()=={str(human_draft).lower()} and Game.GetLocalPlayer()=={human})
assert(DealProposalAction.{op_name}=={op_int})
DealManager.ClearWorkingDeal(DealDirection.OUTGOING,{actor},{target})
local draft=assert(DealManager.GetWorkingDeal(DealDirection.OUTGOING,{actor},{target}))
assert(#CivAITradeItems(draft)==0,"Working draft not empty")
"""
        if peace:
            code += f"""
assert(Players[{actor}]:GetDiplomacy():IsAtWarWith({target}) and Players[{actor}]:GetDiplomacy():CanMakePeaceWith({target}))
local item=assert(draft:AddItemOfType(DealItemTypes.AGREEMENTS,{actor}))
item:SetSubType(DealAgreementTypes.MAKE_PEACE);item:SetLocked(true);draft:Validate()
"""
        for term in terms_list:
            t_type = integer(term["type"], "term_type")
            t_sub = integer(term["subtype"], "term_subtype")
            t_from = integer(term["from"], "term_from")
            t_amt = integer(term["amount"], "term_amount")
            t_dur = integer(term["duration"], "term_duration")
            t_vt = integer(term["value_type"], "term_value_type")
            recipient = target if t_from == actor else actor
            if term.get("occupation_default"):
                former = recipient if t_sub == 0 else t_from
                code += f'local cityItem=assert(draft:FindItemByValueType(DealItemTypes.CITIES,1,{t_vt},{former}),"Missing cession clause");\n'
                if t_sub == 0:
                    code += "assert(not cityItem:IsLocked());draft:RemoveItemByID(cityItem:GetID())\n"
            elif t_type == -746262857:  # CITIES
                code += f'local item=assert(draft:AddItemOfType(DealItemTypes.CITIES,{t_from},{recipient},{t_sub},{t_vt}));item:SetSubType({t_sub});item:SetValueType({t_vt});assert(item:IsValid(draft),"Engine rejected city transfer")\n'
            elif t_type == 2069453869:  # GREATWORK
                code += f"local item=assert(draft:AddItemOfType(DealItemTypes.GREATWORK,{t_from}));item:SetSubType({t_sub});item:SetValueType({t_vt})\n"
            elif t_type == -1950382900:  # AGREEMENTS
                code += f"local item=assert(draft:AddItemOfType(DealItemTypes.AGREEMENTS,{t_from}));item:SetSubType({t_sub})\n"
                if t_dur > 0:
                    code += f"item:SetDuration({t_dur})\n"
                if t_vt != -1:
                    code += f"item:SetValueType({t_vt})\n"
                if t_sub == 1764885355:  # ALLIANCE
                    code += "item:SetLocked(true)\n"
                if term.get("war_type") is not None:
                    code += f'item:SetParameterValue("WarType",{integer(term["war_type"], "war_type")})\n'
            elif t_type == -1069574269:  # RESOURCES
                code += f'local item=assert(draft:AddItemOfType(DealItemTypes.RESOURCES,{t_from}));item:SetDuration({t_dur});item:SetValueType({t_vt});assert(item:GetMaxAmount()>={t_amt},"Max changed");item:SetAmount({t_amt});assert(item:IsValid(),"Invalid term")\n'
            elif t_type == -1992090236:  # FAVOR
                code += f'local item=assert(draft:AddItemOfType(DealItemTypes.FAVOR,{t_from}));item:SetDuration({t_dur});assert(item:GetMaxAmount()>={t_amt},"Max changed");item:SetAmount({t_amt});assert(item:IsValid(),"Invalid term")\n'
            elif t_type == 99290615:  # GOLD
                code += f'local item=assert(draft:AddItemOfType(DealItemTypes.GOLD,{t_from}));item:SetDuration({t_dur});assert(item:GetMaxAmount()>={t_amt},"Max changed");item:SetAmount({t_amt});assert(item:IsValid(),"Invalid term")\n'
            else:
                raise ValueError(f"Unsupported DealItemType hash: {t_type}")
        code += 'draft:Validate()\nassert(draft:IsValid(),"Normal engine rejected draft");print("CIVAI_JSON|"..CivAIEncode(CivAITradeItems(draft)))'
        encoded = read_blob(t.execute(code, context="InGame"))
        return {"encoded_items": encoded}

    if subop == "deal_commit_draft":
        actor = integer(params["actor"], "actor")
        target = integer(params["target"], "target")
        op_name = str(params["operation"])
        op_int = integer(params["operation_int"], "operation_int")
        turn = integer(params["turn"], "turn")
        human_draft = bool(params.get("human_draft"))
        destination = "human" if human_draft else str(params.get("destination", "bound"))
        parent_ticket = params.get("parent_ticket")
        item_count = integer(params["item_count"], "item_count")
        peace = bool(params.get("peace"))
        _exec_guard(t, params["state_meta"], str(params["action_id"]))
        if human_draft:
            if parent_ticket:
                sid = integer(params["session_id"], "session_id")
                return {"output": hooks.publish_human_deal_draft(t, actor, sid, turn, op_int, parent_ticket, item_count)}
            stmt_hash = 0x134CA13E if op_name == "DEMANDED" else 0x84E9DC8A
            stmt_name = "MAKE_DEMAND" if op_name == "DEMANDED" else "MAKE_DEAL"
            hooks.authorize_diplomacy(actor, "diplomacy_request", target, stmt_hash)
            try:
                sid = read_blob(
                    t.execute(
                        ser
                        + f"""
assert(Game.GetLocalPlayer()=={target} and Players[{target}]:IsHuman() and not Players[{actor}]:IsHuman())
local rel=Players[{actor}]:GetDiplomacy();assert(Players[{actor}]:IsTurnActive() and rel:HasMet({target}))
assert(rel:IsAtWarWith({target})=={str(peace).lower()})
if {str(peace).lower()} then assert(rel:CanMakePeaceWith({target})) end
assert(DiplomacyManager.FindOpenSessionID({actor},{target})==nil and not DealManager.HasPendingDeal({actor},{target}))
assert(DiplomacyManager.RequestSession({actor},{target},"{stmt_name}"),"Trade session request failed")
print("CIVAI_JSON|"..CivAIEncode({{id=assert(DiplomacyManager.FindOpenSessionID({actor},{target}))}}))""",
                        context="InGame",
                    )
                )["id"]
                if hooks.status()["grant"] is not None:
                    raise RuntimeError("Trade session grant not consumed")
            finally:
                hooks.clear_grant()
            return {"output": hooks.publish_human_deal_draft(t, actor, sid, turn, op_int, None, item_count)}
        hooks.authorize_deal_draft(actor, target, op_int, parent_ticket, turn, destination)
        try:
            out = t.execute(f'assert(DealManager.SendWorkingDeal(DealProposalAction.{op_name},{actor},{target})==1,"Draft send rejected");print("EXTERNAL_DEAL_DRAFT_RETURNED")', context="InGame")
            return {"output": out}
        finally:
            hooks.clear_grant()

    if subop == "congress_submit":
        actor = integer(params["player"], "player")
        human = integer(params["human"], "human")
        turn = integer(params["turn"], "turn")
        segment = integer(params["segment"], "segment")
        gid = params["game_id"]
        action = params["action"]
        guard = (
            _guard(gid, human)
            + f"""
local actorID={actor};local player=assert(Players[actorID])
assert(player:IsAlive() and player:IsMajor() and not player:IsHuman() and not player:IsTurnActive(),"Expected living nonhuman Congress participant")
assert(Game.GetCurrentGameTurn()=={turn} and Players[{human}]:IsTurnActive(),"Congress turn changed")
local wc=assert(Game.GetWorldCongress());assert(wc:IsInSession() and Game.GetCurrentTurnSegment()=={segment},"Voting phase closed")
"""
        )
        lua = guard + _player_setup_lua(action, actor)
        hooks.authorize_congress(t, actor, turn, action)
        try:
            lines = t.execute(
                lua + f"local canStart = UI.CanStartPlayerOperation(actorID,operation,params,false);print('CONGRESS_STANDARD_UI_CAN_START|'..tostring(canStart));UI.RequestPlayerOperation(actorID,operation,params);print('CONGRESS_REQUEST_RETURNED')",
                context="InGame",
            )
        finally:
            hooks.clear_grant()
        return {"lines": lines}

    raise ValueError(f"Forbidden diplo/congress subop: {subop!r}")


def execute_test_human_op(t: Tuner, op: str, params: dict[str, Any]) -> dict[str, Any]:
    """Strictly opt-in (--allow-test-human-advance + CivAI_ marked game only) test human helpers."""
    gid = str(params["game_id"])
    if not gid.startswith("CivAI_"):
        raise ValueError("test.human_op requires an explicit CivAI_ test save game_id")
    human = integer(params["human"], "human")
    turn = integer(params["turn"], "turn")
    guard = f'assert(Game:GetProperty("CIVAI_TEST_ID")=={json.dumps(gid)});assert(Game.GetLocalPlayer()=={human});assert(Players[{human}]:IsHuman());assert(not GameConfiguration.IsAnyMultiplayer());'

    if op == "advance_human_turn":
        lines = t.execute(
            guard
            + f'if Game.GetCurrentGameTurn()~={turn} then print("TEST_HUMAN_UI_TURN_LAG|"..tostring(Game.GetCurrentGameTurn())); return end;'
            + f'if Players[{human}]:IsTurnActive() then UI.RequestAction(ActionTypes.ACTION_ENDTURN,{{REASON="UserForced"}}); print("TEST_HUMAN_ENDTURN") else print("TEST_HUMAN_ALREADY_ENDED") end',
            context="InGame",
        )
        return {"lines": lines}

    if op == "submit_commemoration":
        lines = t.execute(
            guard
            + f"""
if Game.GetCurrentGameTurn()~={turn} or not Players[{human}]:IsTurnActive() then print("TEST_HUMAN_COMMEMORATE_NONE"); return end
local era = Game.GetEras and Game.GetEras() or nil
local allowed = era and era:GetPlayerNumAllowedCommemorations({human}) or 0
if type(allowed)~='number' or allowed<=0 then print("TEST_HUMAN_COMMEMORATE_NONE"); return end
local picked = {{}}
for _, c in ipairs(era:GetPlayerCommemorateChoices({human}) or {{}}) do
  if #picked >= allowed then break end
  local p = {{[PlayerOperations.PARAM_COMMEMORATION_TYPE]=c}}
  if UI.CanStartPlayerOperation({human}, PlayerOperations.COMMEMORATE, p, false) then
    UI.RequestPlayerOperation({human}, PlayerOperations.COMMEMORATE, p)
    local info = GameInfo.CommemorationTypes[c]
    picked[#picked+1] = info and info.CommemorationType or tostring(c)
  end
end
if #picked > 0 then
  UI.RequestAction(ActionTypes.ACTION_ENDTURN, {{REASON="UserForced"}})
  print("TEST_HUMAN_COMMEMORATION_SUBMITTED|"..table.concat(picked, ","))
else
  print("TEST_HUMAN_COMMEMORATE_NONE")
end""",
            context="InGame",
        )
        return {"lines": lines}

    if op == "submit_ballot":
        seg = params.get("segment")
        seg_check = f" or Game.GetCurrentTurnSegment()~={integer(seg, 'segment')}" if seg is not None and int(seg) >= 0 else ""
        lines = t.execute(
            guard
            + f"""
local wc=Game.GetWorldCongress()
if not wc or not wc:IsInSession(){seg_check} then print("TEST_HUMAN_BALLOT_NOT_IN_SESSION"); return end
if not Players[{human}]:IsTurnActive() then print("TEST_HUMAN_BALLOT_NOT_ACTIVE"); return end
UI.RequestPlayerOperation({human},PlayerOperations.WORLD_CONGRESS_SUBMIT_TURN,{{}})
UI.RequestAction(ActionTypes.ACTION_ENDTURN,{{REASON="UserForced"}})
print("TEST_HUMAN_BALLOT_SUBMITTED")""",
            context="InGame",
        )
        return {"lines": lines}

    if op == "close_human_session":
        sid = integer(params["session_id"], "session_id")
        if params.get("is_deal"):
            t.execute(guard + 'OnRefuseDeal(true);print("CIVAI_TEST_HUMAN_REFUSED_DEAL")', context="DiplomacyDealView")
        else:
            t.execute(
                guard
                + f'if DiplomacyManager.IsSessionIDOpen({sid}) then pcall(DiplomacyManager.AddResponse,{sid},{human},"NEGATIVE"); pcall(DiplomacyManager.CloseSession,{sid}) end; if type(ExitConversationMode)=="function" then pcall(ExitConversationMode,true) end; if type(OnClose)=="function" and (not ContextPtr:IsHidden()) then pcall(OnClose) end; if type(Close)=="function" and (not ContextPtr:IsHidden()) then pcall(Close) end',
                context="DiplomacyActionView",
            )
        return {"ok": True}

    if op == "close_human_popup":
        ctx = str(params["context"])
        if ctx not in {
            "NaturalWonderPopup",
            "BoostUnlockedPopup",
            "TechCivicCompletedPopup",
            "WonderBuiltPopup",
            "EraCompletePopup",
            "EraReviewPopup",
            "NaturalDisasterPopup",
            "ProjectBuiltPopup",
            "AdvisorPopup",
            "WorldCongressIntro",
            "EventPopup",
            "WorldCrisisPopup",
            "RockBandMoviePopup",
            "RockBandPopup",
            "GreatWorkShowcase",
            "GlobalResourcePopup",
            "DiplomacyActionView",
        }:
            raise ValueError("Unsupported popup context")
        lines = t.execute(guard + 'if type(OnClose)=="function" then OnClose() elseif type(Close)=="function" then Close() else UIManager:DequeuePopup(ContextPtr) end', context=ctx)
        return {"lines": lines}

    if op == "continue_after_victory":
        lines = t.execute(
            guard
            + f"""
assert(Players[{human}]:IsAlive(),"Human player was defeated; One More Turn unavailable")
if ContextPtr and not ContextPtr:IsHidden() then
  if type(OnFadeAbort)=="function" then pcall(OnFadeAbort) end
  if type(OnMovieExitOrFinished)=="function" then pcall(OnMovieExitOrFinished) end
  if type(OnBack)=="function" then
    OnBack()
    print("TEST_HUMAN_ONE_MORE_TURN")
  else
    UIManager:DequeuePopup(ContextPtr)
    if UI and UI.ReleasePauseEvent then pcall(UI.ReleasePauseEvent) end
    print("TEST_HUMAN_ENDGAME_DEQUEUED")
  end
else
  print("TEST_HUMAN_ENDGAME_ALREADY_HIDDEN")
end""",
            context="EndGameMenu",
        )
        return {"lines": lines}

    if op == "save_checkpoint":
        name = str(params["name"])
        if not name.startswith("CivAI_") or "/" in name or "\\" in name:
            raise ValueError("Checkpoint name must start with CivAI_")
        save_path = Path.home() / "Documents" / "My Games" / "Sid Meier's Civilization VI" / "Saves" / "Single" / (name + ".Civ6Save")
        if save_path.exists():
            raise RuntimeError("Checkpoint already exists; refusing overwrite")
        t.execute(guard + f'Network.SaveGame({{Name={json.dumps(name)},Location=SaveLocations.LOCAL_STORAGE,Type=SaveTypes.SINGLE_PLAYER,FileType=SaveFileTypes.GAME_STATE}});print("CHECKPOINT_REQUEST_RETURNED")', context="InGame")
        deadline = time.monotonic() + 10
        while not save_path.exists() and time.monotonic() < deadline:
            time.sleep(0.2)
        if not save_path.exists():
            raise RuntimeError("Save request returned without file")
        return {"name": name, "path": str(save_path), "bytes": save_path.stat().st_size}

    raise ValueError(f"Unknown test.human_op: {op!r}")
