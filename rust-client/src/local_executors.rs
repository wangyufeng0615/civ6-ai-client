//! Fixed, parameterized FireTuner preflight, dispatch, diplomacy/deal/congress, and opt-in
//! test-human executors with 100% behavioral parity to `local_executors.py`.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use crate::local_queries::{
    guard_lua, lua_string, lua_text, read_blob, req_i32, req_i64, req_str, snapshot_observe_ex,
    ui_turn_lua, SnapshotOptions, TRADE_ITEMS_LUA,
};
use crate::native_hooks::NativeHooksApi;
use crate::tuner::TunerExec;
use crate::updater::canonical_manifest_bytes;

const UI_CATCH_UP_READS: usize = 6;
const UI_CATCH_UP_PAUSE: Duration = Duration::from_millis(50);

const BATCH_UNIT_OPS: &[&str] = &[
    "UNITOPERATION_BUILD_IMPROVEMENT",
    "UNITOPERATION_RANGE_ATTACK",
    "UNITOPERATION_SKIP_TURN",
    "UNITOPERATION_FORTIFY",
    "UNITOPERATION_HEAL",
    "UNITOPERATION_ALERT",
    "UNITOPERATION_SLEEP",
];
const BATCH_TERMINAL_OPS: &[&str] = &["UNITOPERATION_BUILD_IMPROVEMENT"];
const BATCH_UNIT_CMDS: &[&str] = &["UNITCOMMAND_PROMOTE", "UNITCOMMAND_WAKE"];
const BATCH_CITY_CMDS: &[&str] = &["SET_FOCUS", "RANGE_ATTACK"];
const BATCH_PLAYER_OPS: &[&str] = &["ASSIGN_GOVERNOR", "PROMOTE_GOVERNOR", "GIVE_INFLUENCE_TOKEN"];

const UI_ACTION_KINDS: &[&str] = &[
    "unit_operation",
    "unit_command",
    "city_command",
    "production",
    "set_government",
    "set_policies",
    "player_operation",
];
const GREAT_PERSON_AWARDS: &[&str] = &["RECRUIT_GREAT_PERSON", "PATRONIZE_GREAT_PERSON"];
pub(crate) const ESPIONAGE_TARGET_OPS: &[&str] = &[
    "UNITOPERATION_SPY_BREACH_DAM",
    "UNITOPERATION_SPY_COUNTERSPY",
    "UNITOPERATION_SPY_DISRUPT_ROCKETRY",
    "UNITOPERATION_SPY_FABRICATE_SCANDAL",
    "UNITOPERATION_SPY_FOMENT_UNREST",
    "UNITOPERATION_SPY_GAIN_SOURCES",
    "UNITOPERATION_SPY_GREAT_WORK_HEIST",
    "UNITOPERATION_SPY_LISTENING_POST",
    "UNITOPERATION_SPY_NEUTRALIZE_GOVERNOR",
    "UNITOPERATION_SPY_RECRUIT_PARTISANS",
    "UNITOPERATION_SPY_SABOTAGE_PRODUCTION",
    "UNITOPERATION_SPY_SIPHON_FUNDS",
    "UNITOPERATION_SPY_STEAL_TECH_BOOST",
    "UNITOPERATION_SPY_TRAVEL_NEW_CITY",
];

/// Normalize the 8 Civ 6 `UnitCommands` that older servers may still send with legacy
/// `UNITOPERATION_*` names (and/or `kind="unit_operation"`). Verified against `DebugGameplay.sqlite`:
/// all 8 exist only in `UnitCommands` and not in `UnitOperations`.
pub(crate) fn normalize_unit_action<'a>(kind: &'a str, op: &'a str) -> (&'a str, &'a str) {
    if kind != "unit_operation" && kind != "unit_command" {
        return (kind, op);
    }
    let aliased = match op {
        "UNITOPERATION_PROJECT_PRODUCTION" => Some("UNITCOMMAND_PROJECT_PRODUCTION"),
        "UNITOPERATION_WONDER_PRODUCTION" => Some("UNITCOMMAND_WONDER_PRODUCTION"),
        "UNITOPERATION_DISTRICT_PRODUCTION" => Some("UNITCOMMAND_DISTRICT_PRODUCTION"),
        "UNITOPERATION_BUILDING_PRODUCTION" => Some("UNITCOMMAND_BUILDING_PRODUCTION"),
        "UNITOPERATION_CONDEMN_HERETIC" => Some("UNITCOMMAND_CONDEMN_HERETIC"),
        "UNITOPERATION_PLUNDER_TRADE_ROUTE" => Some("UNITCOMMAND_PLUNDER_TRADE_ROUTE"),
        "UNITOPERATION_AIRLIFT" => Some("UNITCOMMAND_AIRLIFT"),
        "UNITOPERATION_PARADROP" => Some("UNITCOMMAND_PARADROP"),
        _ => None,
    };
    if let Some(cmd) = aliased {
        return ("unit_command", cmd);
    }
    if kind == "unit_operation" && op.starts_with("UNITCOMMAND_") {
        return ("unit_command", op);
    }
    (kind, op)
}
const PLAYER_EXCLUDED: &[&str] = &["EXECUTE_SCRIPT", "START_OBSERVER_MODE"];

const GUARD_FN_LUA: &str = concat!(
    "CIVAI_GUARD=function(gid,turn,pid,aid,hid,chk_act)\n",
    "assert(Game:GetProperty(\"CIVAI_TEST_ID\")==gid,\"Wrong test game\")\n",
    "assert(Game.GetCurrentGameTurn()==turn,\"Stale decision\")\n",
    "local p=assert(Players[pid],\"Missing player\")\n",
    "assert(not p:IsHuman(),\"Refusing to control a human\")\n",
    "assert(not GameConfiguration.IsAnyMultiplayer(),\"Single-player only\")\n",
    "local k=\"CIVAI_ACTION_\"..aid\n",
    "assert(not Game:GetProperty(k),\"Duplicate action\")\n",
    "Game:SetProperty(k,\"dispatched\")\n",
    "if hid~=nil then assert(Game.GetLocalPlayer()==hid,\"Human player changed\") end\n",
    "if chk_act then assert(p:IsTurnActive(),\"Target turn is not active\") end\n",
    "end\n",
    "CIVAI_GUARD_V=1\n"
);

fn hash_param_table(key: &str) -> Option<&'static str> {
    match key {
        "PARAM_TECH_TYPE" => Some("Technologies"),
        "PARAM_CIVIC_TYPE" => Some("Civics"),
        "PARAM_BELIEF_TYPE" => Some("Beliefs"),
        "PARAM_RELIGION_TYPE" => Some("Religions"),
        "PARAM_RESOURCE_TYPE" => Some("Resources"),
        "PARAM_BUILDING_TYPE" => Some("Buildings"),
        _ => None,
    }
}

fn index_param_table(key: &str) -> Option<&'static str> {
    match key {
        "PARAM_DISTRICT_TYPE" => Some("Districts"),
        "PARAM_GOVERNOR_TYPE" => Some("Governors"),
        "PARAM_GOVERNOR_PROMOTION_TYPE" => Some("GovernorPromotions"),
        "PARAM_BUILDING_SRC" => Some("Buildings"),
        "PARAM_BUILDING_DEST" => Some("Buildings"),
        "PARAM_COMMEMORATION_TYPE" => Some("CommemorationTypes"),
        _ => None,
    }
}

pub fn param_lua(arg: &Value) -> Result<String, String> {
    let key = req_str(arg.get("key"), "arg.key")?;
    let val = arg.get("value").unwrap_or(&Value::Null);
    if let Some(b) = val.as_bool() {
        return Ok(if b { "true".into() } else { "false".into() });
    }
    if let Some(n) = val.as_i64() {
        return Ok(n.to_string());
    }
    let val_str = val.as_str().unwrap_or("");
    if key == "PARAM_YIELD_TYPE" {
        return Ok(format!("assert(GameInfo.Yields[{}]).Index", lua_string(val_str)));
    }
    if key == "PARAM_INSERT_MODE" {
        return Ok(format!("assert(PlayerOperations[{}])", lua_string(val_str)));
    }
    if key == "PARAM_UNIT_TYPE" {
        return Ok(format!("assert(GameInfo.Units[{}]).Hash", lua_string(val_str)));
    }
    if let Some(tbl) = hash_param_table(key) {
        return Ok(format!("assert(GameInfo.{tbl}[{}]).Hash", lua_string(val_str)));
    }
    if let Some(tbl) = index_param_table(key) {
        return Ok(format!("assert(GameInfo.{tbl}[{}]).Index", lua_string(val_str)));
    }
    if key == "PARAM_CITY_DEST" && val.is_string() {
        return Ok(lua_string(val_str));
    }
    serde_json::to_string(val).map_err(|e| format!("param json encode: {e}"))
}

pub fn unit_param_lua(arg: &Value) -> Result<String, String> {
    let key = req_str(arg.get("key"), "arg.key")?;
    if let Some(val_str) = arg.get("value").and_then(|v| v.as_str()) {
        match key {
            "PARAM_DISTRICT_TYPE" => {
                return Ok(format!("assert(GameInfo.Districts[{}]).Hash", lua_string(val_str)))
            }
            "PARAM_IMPROVEMENT_TYPE" => {
                return Ok(format!("assert(GameInfo.Improvements[{}]).Hash", lua_string(val_str)))
            }
            "PARAM_PROJECT_TYPE" => {
                return Ok(format!("assert(GameInfo.Projects[{}]).Hash", lua_string(val_str)))
            }
            "PARAM_BUILDING_TYPE" => {
                return Ok(format!("assert(GameInfo.Buildings[{}]).Hash", lua_string(val_str)))
            }
            "PARAM_RESOURCE_TYPE" => {
                return Ok(format!("assert(GameInfo.Resources[{}]).Index", lua_string(val_str)))
            }
            "PARAM_UNIT_TYPE" => {
                return Ok(format!("assert(GameInfo.Units[{}]).Hash", lua_string(val_str)))
            }
            "PARAM_WMD_TYPE" => {
                return Ok(format!("assert(GameInfo.WMDs[{}]).Index", lua_string(val_str)))
            }
            "PARAM_PROMOTION_TYPE" => {
                return Ok(format!(
                    "assert(GameInfo.UnitPromotions[{}]).Index",
                    lua_string(val_str)
                ))
            }
            "PARAM_MILITARY_FORMATION_TYPE" => {
                return Ok(format!(
                    "assert(MilitaryFormationTypes[{}])",
                    lua_string(val_str)
                ))
            }
            "PARAM_FLAGS" => {
                return Ok(format!(
                    "assert(CityDestroyDirectives[{}])",
                    lua_string(val_str)
                ))
            }
            "PARAM_YIELD_TYPE" => {
                return Ok(format!("assert(GameInfo.Yields[{}]).Index", lua_string(val_str)))
            }
            _ => {}
        }
    }
    param_lua(arg)
}

fn city_cmd_param_lua(arg: &Value) -> Result<String, String> {
    let key = req_str(arg.get("key"), "arg.key")?;
    let val = arg.get("value").unwrap_or(&Value::Null);
    if let Some(n) = val.as_i64() {
        return Ok(n.to_string());
    }
    let s = val.as_str().unwrap_or("");
    match key {
        "PARAM_UNIT_TYPE" => Ok(format!("assert(GameInfo.Units[{}]).Hash", lua_string(s))),
        "PARAM_BUILDING_TYPE" => Ok(format!("assert(GameInfo.Buildings[{}]).Hash", lua_string(s))),
        "PARAM_DISTRICT_TYPE" => Ok(format!("assert(GameInfo.Districts[{}]).Hash", lua_string(s))),
        "PARAM_YIELD_TYPE" => Ok(format!("assert(GameInfo.Yields[{}]).Index", lua_string(s))),
        "PARAM_FLAGS" => Ok(format!("assert(CityDestroyDirectives[{}])", lua_string(s))),
        "PARAM_MILITARY_FORMATION_TYPE" => {
            Ok(format!("assert(MilitaryFormationTypes[{}])", lua_string(s)))
        }
        _ => serde_json::to_string(val).map_err(|e| format!("city_cmd param: {e}")),
    }
}

fn production_params_lua(action: &Value) -> Result<String, String> {
    let mode = action
        .get("operation")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("EXCLUSIVE");
    if !matches!(
        mode,
        "EXCLUSIVE" | "APPEND" | "REMOVE_AT" | "SWAP" | "MOVE_TO" | "REPLACE_AT"
    ) {
        return Err(format!("Unknown production mode: {mode:?}"));
    }
    let mut code = format!("params[CityOperationTypes.PARAM_INSERT_MODE]=CityOperationTypes.VALUE_{mode};\n");
    if matches!(mode, "EXCLUSIVE" | "APPEND" | "REPLACE_AT") {
        let item_type = req_str(action.get("item_type"), "item_type")?;
        let (table, key) = match item_type {
            "UNIT" => ("Units", "PARAM_UNIT_TYPE"),
            "BUILDING" => ("Buildings", "PARAM_BUILDING_TYPE"),
            "DISTRICT" => ("Districts", "PARAM_DISTRICT_TYPE"),
            "PROJECT" => ("Projects", "PARAM_PROJECT_TYPE"),
            other => return Err(format!("Unknown item_type: {other:?}")),
        };
        let item = req_str(action.get("item"), "item")?;
        code.push_str(&format!(
            "local row=assert(GameInfo.{table}[{}]);params[CityOperationTypes.{key}]=row.Hash;\n",
            lua_string(item)
        ));
    }
    if let Some(params) = action.get("parameters").and_then(|v| v.as_array()) {
        for p in params {
            let pk = req_str(p.get("key"), "param.key")?;
            if pk == "PARAM_MILITARY_FORMATION_TYPE" {
                if let Some(sv) = p.get("value").and_then(|v| v.as_str()) {
                    code.push_str(&format!(
                        "params[CityOperationTypes.MILITARY_FORMATION_TYPE]=assert(MilitaryFormationTypes[{}]);\n",
                        lua_string(sv)
                    ));
                    continue;
                }
            }
            let iv = req_i64(p.get("value"), "production parameter")?;
            code.push_str(&format!(
                "params[assert(CityOperationTypes[{}])]={iv};\n",
                lua_string(pk)
            ));
        }
    }
    Ok(code)
}

fn player_setup_lua(action: &Value, player: i64) -> Result<String, String> {
    let op = req_str(action.get("operation"), "operation")?;
    if PLAYER_EXCLUDED.contains(&op) {
        return Err(format!("Forbidden player operation: {op:?}"));
    }
    let mut code = "local params={}\n".to_string();
    let mut has_player_one = false;
    if let Some(params) = action.get("parameters").and_then(|v| v.as_array()) {
        for arg in params {
            let k = req_str(arg.get("key"), "arg.key")?;
            if k == "PARAM_PLAYER_ONE" {
                has_player_one = true;
            }
            code.push_str(&format!(
                "params[assert(PlayerOperations[{}])]={}\n",
                lua_string(k),
                param_lua(arg)?
            ));
        }
    }
    if op == "ASSIGN_GOVERNOR" && !has_player_one {
        code.push_str(&format!("params[PlayerOperations.PARAM_PLAYER_ONE]={player}\n"));
    }
    code.push_str(&format!(
        "local operation=assert(PlayerOperations[{}])\n",
        lua_string(op)
    ));
    Ok(code)
}

fn exec_guard(t: &mut dyn TunerExec, state_meta: &Value, action_id: &str) -> Result<(), String> {
    let gid = lua_string(req_str(state_meta.get("game_id"), "game_id")?);
    let turn = req_i64(state_meta.get("turn"), "turn")?;
    let pid = req_i64(state_meta.get("player_id"), "player_id")?;
    let aid = lua_string(action_id);
    let hid = req_i64(state_meta.get("human_player_id"), "human_player_id")?;
    let chk_act = if state_meta
        .get("has_external_control")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        "true"
    } else {
        "false"
    };
    let call = format!("CIVAI_GUARD({gid},{turn},{pid},{aid},{hid},{chk_act})");
    let lines = t.execute_gc(&format!(
        "if CIVAI_GUARD_V==1 then {call} else print(\"CIVAI_NEED_GUARD\") end"
    ))?;
    if lines.iter().any(|l| l == "CIVAI_NEED_GUARD") {
        t.execute_gc(&format!("{GUARD_FN_LUA}{call}"))?;
    }
    Ok(())
}

fn ui_action_lua(a: &Value, player: i64, human: i64) -> Result<String, String> {
    let kind = req_str(a.get("kind"), "action.kind")?;
    if kind == "player_operation" {
        let setup = player_setup_lua(a, player)?;
        return Ok(format!(
            "assert(Game.GetLocalPlayer()=={human},\"Human changed\");\n{setup}assert((UI.CanStartPlayerOperation({player},operation,params,true))==true,\"Player operation rejected by game rules\")\nUI.RequestPlayerOperation({player},operation,params);print(\"PLAYER_OPERATION_REQUEST_RETURNED\")"
        ));
    }
    let head = format!("assert(Game.GetLocalPlayer()=={human},\"Human local player changed\")\n");
    if kind == "set_government" {
        let item = req_str(a.get("item"), "item")?;
        return Ok(format!(
            "{head}local culture=Players[{player}]:GetCulture();local row=assert(GameInfo.Governments[{}]);assert(culture:CanChangeGovernment(row.Hash),\"Government change rejected\");assert(culture:RequestChangeGovernment(row.Hash),\"Government request rejected\");print(\"GOVERNMENT_REQUEST_RETURNED\")",
            lua_string(item)
        ));
    }
    if kind == "set_policies" {
        let mut body = format!("local culture=Players[{player}]:GetCulture();local clear={{}};local add={{}}\n");
        let pols = a
            .get("policies")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "Missing policies array".to_string())?;
        for c in pols {
            let slot = req_i64(c.get("slot"), "policy_slot")?;
            body.push_str(&format!("clear[#clear+1]={slot}\n"));
            if let Some(pol) = c.get("policy").and_then(|v| v.as_str()) {
                body.push_str(&format!(
                    "add[{slot}]=assert(GameInfo.Policies[{}]).Hash\n",
                    lua_string(pol)
                ));
            }
        }
        return Ok(format!(
            "{head}{body}assert(culture:RequestPolicyChanges(clear,add),\"Policy request rejected\");print(\"POLICIES_REQUEST_RETURNED\")"
        ));
    }
    if kind == "city_command" {
        let cid = req_i64(a.get("city_id"), "city_id")?;
        let op = req_str(a.get("operation"), "operation")?;
        let target_lua = if a.get("item_type").and_then(|v| v.as_str()) == Some("DISTRICT") {
            format!("Players[{player}]:GetDistricts():FindID({cid})")
        } else {
            format!("CityManager.GetCity({player},{cid})")
        };
        let mut body = format!(
            "local c=assert({target_lua});local command=assert(CityCommandTypes[{}]);local params={{}}\n",
            lua_string(op)
        );
        if let Some(params) = a.get("parameters").and_then(|v| v.as_array()) {
            for arg in params {
                let k = req_str(arg.get("key"), "arg.key")?;
                if op == "PURCHASE" && k == "PARAM_BUILDING_TYPE" {
                    if let Some(bs) = arg.get("value").and_then(|v| v.as_str()) {
                        body.push_str(&format!(
                            "local _pb=assert(GameInfo.Buildings[{}]);assert(not _pb.IsWonder and not _pb.InternalOnly and _pb.PrereqDistrict~=nil,\"City purchase rejected by game rules: wonder or building without PrereqDistrict\")\n",
                            lua_string(bs)
                        ));
                    }
                } else if op == "PURCHASE" && k == "PARAM_DISTRICT_TYPE" {
                    if let Some(ds) = arg.get("value").and_then(|v| v.as_str()) {
                        body.push_str(&format!(
                            "local _pd=assert(GameInfo.Districts[{}]);assert(not _pd.InternalOnly,\"City purchase rejected by game rules: internal-only district\")\n",
                            lua_string(ds)
                        ));
                    }
                } else if op == "PURCHASE" && k == "PARAM_UNIT_TYPE" {
                    if let Some(us) = arg.get("value").and_then(|v| v.as_str()) {
                        body.push_str(&format!(
                            "local _pu=assert(GameInfo.Units[{}]);assert(_pu.CanTrain or _pu.MustPurchase or _pu.PurchaseYield~=nil,\"City purchase rejected by game rules: non-purchasable unit\")\n",
                            lua_string(us)
                        ));
                    }
                }
                body.push_str(&format!(
                    "params[assert(CityCommandTypes[{}])]={}\n",
                    lua_string(k),
                    city_cmd_param_lua(arg)?
                ));
            }
        }
        return Ok(format!(
            "{head}{body}assert((CityManager.CanStartCommand(c,command,params,true))==true,\"City command rejected by game rules\");CityManager.RequestCommand(c,command,params);print(\"CITY_COMMAND_REQUEST_RETURNED\")"
        ));
    }
    if kind == "unit_operation" || kind == "unit_command" {
        let uid = req_i64(a.get("unit_id"), "unit_id")?;
        let raw_op = req_str(a.get("operation"), "operation")?;
        let (norm_kind, op) = normalize_unit_action(kind, raw_op);
        let is_cmd = norm_kind == "unit_command";
        let (enum_name, table, method) = if is_cmd {
            ("UnitCommandTypes", "UnitCommands", "Command")
        } else {
            ("UnitOperationTypes", "UnitOperations", "Operation")
        };
        let mut body = format!(
            "local u=assert(UnitManager.GetUnit({player},{uid}),\"Unit missing\");local r=assert(GameInfo.{table}[{}]);local params={{}}\n",
            lua_string(op)
        );
        if let Some(params) = a.get("parameters").and_then(|v| v.as_array()) {
            for arg in params {
                let k = req_str(arg.get("key"), "arg.key")?;
                body.push_str(&format!(
                    "params[assert({enum_name}[{}])]={}\n",
                    lua_string(k),
                    unit_param_lua(arg)?
                ));
            }
        }
        let query = if is_cmd {
            "(UnitManager.CanStartCommand(u,r.Hash,params,true))==true"
        } else if ESPIONAGE_TARGET_OPS.contains(&op) {
            "true"
        } else {
            "(UnitManager.CanStartOperation(u,r.Hash,nil,params,true))==true"
        };
        body.push_str(&format!(
            "assert({query},\"Unit request rejected by game rules\")\nUnitManager.Request{method}(u,r.Hash,params);print(\"UNIT_REQUEST_RETURNED|{op}|{uid}\")"
        ));
        return Ok(format!("{head}{body}"));
    }
    let cid = req_i64(a.get("city_id"), "city_id")?;
    let p_lua = production_params_lua(a)?;
    Ok(format!(
        "{head}local c=assert(CityManager.GetCity({player},{cid}),\"City missing\");local params={{}}\n{p_lua}\nassert((CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,true))==true,\"Production rejected by game rules\")\nCityManager.RequestOperation(c,CityOperationTypes.BUILD,params)\nprint(\"PRODUCTION_REQUEST_RETURNED\")"
    ))
}

/// Soft-check variant of `ui_action_lua` used inside multi-item `flush_fast_chunk`.
/// Instead of aborting the whole Lua batch with a hard `assert` when an earlier item in the same
/// chunk mutates game state (fog of war, ZOC, goody hut spawn, embarkation/chokepoint change),
/// each item checks legality independently and emits `CIVAI_BATCH_SKIP|<REASON>` without consuming
/// its one-shot native grant, allowing all remaining valid items in the chunk to finish cleanly.
fn ui_action_lua_soft(a: &Value, player: i64, human: i64) -> Result<String, String> {
    let kind = req_str(a.get("kind"), "action.kind")?;
    let head = format!(
        "assert(not Players[{player}]:IsHuman(),\"Refusing to control a human\");assert(Game.GetLocalPlayer()=={human},\"Human player changed\")\n"
    );
    if kind == "city_command" {
        let cid = req_i64(a.get("city_id"), "city_id")?;
        let op = req_str(a.get("operation"), "operation")?;
        let target_lua = if a.get("item_type").and_then(|v| v.as_str()) == Some("DISTRICT") {
            format!("Players[{player}]:GetDistricts():FindID({cid})")
        } else {
            format!("CityManager.GetCity({player},{cid})")
        };
        let mut body = format!(
            "local c={target_lua};if not c then print(\"CIVAI_BATCH_SKIP|CITY_MISSING\") else local command=assert(CityCommandTypes[{}]);local params={{}}\n",
            lua_string(op)
        );
        let mut purchase_guard_cond = "true".to_string();
        if let Some(params) = a.get("parameters").and_then(|v| v.as_array()) {
            for arg in params {
                let k = req_str(arg.get("key"), "arg.key")?;
                if op == "PURCHASE" && k == "PARAM_BUILDING_TYPE" {
                    if let Some(bs) = arg.get("value").and_then(|v| v.as_str()) {
                        body.push_str(&format!(
                            "local _pb=GameInfo.Buildings[{}]\n",
                            lua_string(bs)
                        ));
                        purchase_guard_cond = "(_pb~=nil and not _pb.IsWonder and not _pb.InternalOnly and _pb.PrereqDistrict~=nil)".to_string();
                    }
                } else if op == "PURCHASE" && k == "PARAM_DISTRICT_TYPE" {
                    if let Some(ds) = arg.get("value").and_then(|v| v.as_str()) {
                        body.push_str(&format!(
                            "local _pd=GameInfo.Districts[{}]\n",
                            lua_string(ds)
                        ));
                        purchase_guard_cond = "(_pd~=nil and not _pd.InternalOnly)".to_string();
                    }
                } else if op == "PURCHASE" && k == "PARAM_UNIT_TYPE" {
                    if let Some(us) = arg.get("value").and_then(|v| v.as_str()) {
                        body.push_str(&format!(
                            "local _pu=GameInfo.Units[{}]\n",
                            lua_string(us)
                        ));
                        purchase_guard_cond = "(_pu~=nil and (_pu.CanTrain or _pu.MustPurchase or _pu.PurchaseYield~=nil))".to_string();
                    }
                }
                body.push_str(&format!(
                    "params[assert(CityCommandTypes[{}])]={}\n",
                    lua_string(k),
                    city_cmd_param_lua(arg)?
                ));
            }
        }
        return Ok(format!(
            "{head}{body}if {purchase_guard_cond} and (CityManager.CanStartCommand(c,command,params,true))==true then CityManager.RequestCommand(c,command,params);print(\"CITY_COMMAND_REQUEST_RETURNED\") else print(\"CIVAI_BATCH_SKIP|RULE_REJECTED\") end end"
        ));
    }
    if kind == "unit_operation" || kind == "unit_command" {
        let uid = req_i64(a.get("unit_id"), "unit_id")?;
        let raw_op = req_str(a.get("operation"), "operation")?;
        let (norm_kind, op) = normalize_unit_action(kind, raw_op);
        let is_cmd = norm_kind == "unit_command";
        let (enum_name, table, method) = if is_cmd {
            ("UnitCommandTypes", "UnitCommands", "Command")
        } else {
            ("UnitOperationTypes", "UnitOperations", "Operation")
        };
        let mut body = format!(
            "local u=UnitManager.GetUnit({player},{uid});if not u then print(\"CIVAI_BATCH_SKIP|UNIT_MISSING\") else local r=assert(GameInfo.{table}[{}]);local params={{}}\n",
            lua_string(op)
        );
        if let Some(params) = a.get("parameters").and_then(|v| v.as_array()) {
            for arg in params {
                let k = req_str(arg.get("key"), "arg.key")?;
                body.push_str(&format!(
                    "params[assert({enum_name}[{}])]={}\n",
                    lua_string(k),
                    unit_param_lua(arg)?
                ));
            }
        }
        let query = if is_cmd {
            "(UnitManager.CanStartCommand(u,r.Hash,params,true))==true"
        } else if ESPIONAGE_TARGET_OPS.contains(&op) {
            "true"
        } else {
            "(UnitManager.CanStartOperation(u,r.Hash,nil,params,true))==true"
        };
        body.push_str(&format!(
            "if {query} then UnitManager.Request{method}(u,r.Hash,params);print(\"UNIT_REQUEST_RETURNED|{op}|{uid}\") else print(\"CIVAI_BATCH_SKIP|RULE_REJECTED\") end end"
        ));
        return Ok(format!("{head}{body}"));
    }
    if kind == "production" {
        let cid = req_i64(a.get("city_id"), "city_id")?;
        let p_lua = production_params_lua(a)?;
        return Ok(format!(
            "{head}local c=CityManager.GetCity({player},{cid});if not c then print(\"CIVAI_BATCH_SKIP|CITY_MISSING\") else local params={{}}\n{p_lua}\nif (CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,true))==true then CityManager.RequestOperation(c,CityOperationTypes.BUILD,params);print(\"PRODUCTION_REQUEST_RETURNED\") else print(\"CIVAI_BATCH_SKIP|RULE_REJECTED\") end end"
        ));
    }
    ui_action_lua(a, player, human)
}

fn action_lua(a: &Value, state_meta: &Value, action_id: &str) -> Result<String, String> {
    let kind = req_str(a.get("kind"), "action.kind")?;
    let pid = req_i64(state_meta.get("player_id"), "player_id")?;
    let turn = req_i64(state_meta.get("turn"), "turn")?;
    let hid = req_i64(state_meta.get("human_player_id"), "human_player_id")?;
    let gid = req_str(state_meta.get("game_id"), "game_id")?;
    let ak = lua_string(&format!("CIVAI_ACTION_{action_id}"));
    let mut header = format!(
        "assert(Game:GetProperty(\"CIVAI_TEST_ID\")=={},\"Wrong test game\")\nassert(Game.GetCurrentGameTurn()=={turn},\"Stale decision\")\nlocal p=assert(Players[{pid}],\"Missing player\")\nassert(not p:IsHuman(),\"Refusing to control a human\")\nassert(not GameConfiguration.IsAnyMultiplayer(),\"Single-player only\")\nlocal k={ak}\nassert(not Game:GetProperty(k),\"Duplicate action\")\nGame:SetProperty(k,\"dispatched\")\nassert(Game.GetLocalPlayer()=={hid},\"Human player changed\")\n",
        lua_string(gid)
    );
    if state_meta
        .get("has_external_control")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        header.push_str("assert(p:IsTurnActive(),\"Target turn is not active\")\n");
    }
    let body = match kind {
        "set_research" => {
            let tech = req_str(a.get("tech"), "tech")?;
            format!(
                "local r=assert(GameInfo.Technologies[{}]);local te=p:GetTechs()\nassert(te:CanResearch(r.Index) and not te:HasTech(r.Index),\"Research no longer legal\")\nte:SetResearchingTech(r.Index)\nassert(te:GetResearchingTech()==r.Index or te:HasTech(r.Index),\"Research readback mismatch\")\nprint(\"RESEARCH_VERIFIED|\"..r.TechnologyType)",
                lua_string(tech)
            )
        }
        "set_civic" => {
            let civic = req_str(a.get("civic"), "civic")?;
            format!(
                "local r=assert(GameInfo.Civics[{}]);local cu=p:GetCulture()\nassert(not cu:HasCivic(r.Index),\"Civic already complete\")\ncu:SetProgressingCivic(r.Index)\nassert(cu:GetProgressingCivic()==r.Index or cu:HasCivic(r.Index),\"Civic readback mismatch\")\nprint(\"CIVIC_VERIFIED|\"..r.CivicType)",
                lua_string(civic)
            )
        }
        "declare_war" => {
            let war_type = a
                .get("operation")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("SURPRISE_WAR");
            let tp = req_i64(a.get("target_player"), "target_player")?;
            format!(
                "local d=p:GetDiplomacy();local wt=assert(WarTypes[{}],\"Unknown war type\");assert(d:CanDeclareWarOn({tp},wt),\"War no longer legal\")\nd:DeclareWarOn({tp},wt,false)\nassert(d:IsAtWarWith({tp}),\"War readback mismatch\")\nprint(\"WAR_VERIFIED|{tp}|\"..{})",
                lua_string(war_type),
                lua_string(war_type)
            )
        }
        other => return Err(format!("Unsupported GameCore action dispatch: {other:?}")),
    };
    Ok(format!("{header}{body}\nGame:SetProperty({ak},\"returned\")"))
}

fn run_ig_with_catchup(
    t: &mut dyn TunerExec,
    code: &str,
    actor: i64,
    human: i64,
    turn: i64,
) -> Result<Value, String> {
    for attempt in 0..=UI_CATCH_UP_READS {
        match t.execute(code, "InGame") {
            Ok(lines) => return read_blob(&lines),
            Err(err) => {
                if !err.contains("not an active computer civilization") {
                    return Err(err);
                }
                let core = t.execute_gc(&format!(
                    r#"print("CIVAI_CORE|"..Game.GetCurrentGameTurn().."|"..tostring(Players[{actor}]:IsTurnActive()).."|"..tostring((Players[{human}] and Players[{human}]:IsTurnActive()) or false))"#
                ))?;
                if core != vec![format!("CIVAI_CORE|{turn}|true|false")]
                    || attempt == UI_CATCH_UP_READS
                {
                    return Err(err);
                }
                thread::sleep(UI_CATCH_UP_PAUSE);
            }
        }
    }
    Err("UI catch-up retries exhausted".to_string())
}

fn inspect_move_combined(
    t: &mut dyn TunerExec,
    action: &Value,
    state_meta: &Value,
) -> Result<Option<Value>, String> {
    let mut pmap: HashMap<&str, &Value> = HashMap::new();
    let plist = action
        .get("parameters")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for p in &plist {
        if let Some(k) = p.get("key").and_then(|v| v.as_str()) {
            pmap.insert(k, p.get("value").unwrap_or(&Value::Null));
        }
    }
    if pmap
        .keys()
        .any(|k| !matches!(*k, "PARAM_X" | "PARAM_Y" | "PARAM_MODIFIERS"))
        || pmap
            .get("PARAM_MODIFIERS")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            != 0
    {
        return Ok(None);
    }
    let px = pmap
        .get("PARAM_X")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "Movement coordinates must be integers".to_string())?;
    let py = pmap
        .get("PARAM_Y")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "Movement coordinates must be integers".to_string())?;

    let actor = req_i64(state_meta.get("player_id"), "actor")?;
    let human = req_i64(state_meta.get("human_player_id"), "human")?;
    let turn = req_i64(state_meta.get("turn"), "turn")?;
    let uid = req_i64(action.get("unit_id"), "unit_id")?;
    if actor == human {
        return Err("Explicit nonhuman request query required".to_string());
    }
    let mut p_lines = Vec::new();
    for v in &plist {
        let k = req_str(v.get("key"), "param.key")?;
        p_lines.push(format!(
            "params[assert(UnitOperationTypes[{}])]={}",
            lua_string(k),
            unit_param_lua(v)?
        ));
    }
    let ser = lua_text("serialization.lua")?;
    let guard = guard_lua(req_str(state_meta.get("game_id"), "game_id")?, human)?;
    let code = format!(
        r#"{ser}{guard}assert({},"Turn changed");local p=assert(Players[{actor}]);if p:IsHuman() or not p:IsTurnActive() then error("Query actor is not an active computer civilization") end;
local u=assert(UnitManager.GetUnit({actor},{uid}));assert(u:GetOwner()=={actor});
local target=assert(Map.GetPlot({px},{py}));
local info=UnitManager.GetMoveToPathEx(u,target:GetIndex());
assert(type(info)=="table" and type(info.plots)=="table","Missing normal movement path result");
local plen=#info.plots;local can=false;
if plen>0 then
 local row=assert(GameInfo.UnitOperations["UNITOPERATION_MOVE_TO"]);local params={{}};{}
 can=(UnitManager.CanStartOperation(u,row.Hash,nil,params,true));assert(type(can)=="boolean","Missing normal request legality result")
end
print("CIVAI_JSON|"..CivAIEncode({{path_length=plen,can_start=can}}))"#,
        ui_turn_lua(turn, human),
        p_lines.join("\n")
    );
    let res = run_ig_with_catchup(t, &code, actor, human, turn)?;
    let plen = res.get("path_length").and_then(|v| v.as_i64()).unwrap_or(0);
    let path = json!({
        "source": "UnitManager.GetMoveToPathEx",
        "path_length": plen,
        "blocked": plen == 0,
        "code": if plen == 0 { json!("ENGINE_NO_MOVE_PATH") } else { Value::Null },
    });
    if plen == 0 {
        return Ok(Some(path));
    }
    let can = res
        .get("can_start")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(Some(json!({
        "source": "UnitManager.CanStartOperation",
        "can_start": can,
        "blocked": !can,
        "code": if can { Value::Null } else { json!("ENGINE_REQUEST_UNAVAILABLE") },
        "movement_path": path,
    })))
}

pub fn is_batchable_wave_action(action: &Value) -> bool {
    let Some(obj) = action.as_object() else {
        return false;
    };
    let raw_kind = obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let raw_op = obj.get("operation").and_then(|v| v.as_str());
    let (kind, op) = match raw_op {
        Some(o) => {
            let (nk, no) = normalize_unit_action(raw_kind, o);
            (nk, Some(no))
        }
        None => (raw_kind, None),
    };
    match kind {
        "unit_operation" => {
            if obj.get("target_unit_id").map(|v| !v.is_null()).unwrap_or(false)
                || obj.get("unit_id").and_then(|v| v.as_i64()).is_none()
            {
                return false;
            }
            if op == Some("UNITOPERATION_MOVE_TO") {
                let mut pmap: HashMap<&str, &Value> = HashMap::new();
                if let Some(arr) = obj.get("parameters").and_then(|v| v.as_array()) {
                    for p in arr {
                        if let Some(k) = p.get("key").and_then(|v| v.as_str()) {
                            pmap.insert(k, p.get("value").unwrap_or(&Value::Null));
                        }
                    }
                }
                return !pmap
                    .keys()
                    .any(|k| !matches!(*k, "PARAM_X" | "PARAM_Y" | "PARAM_MODIFIERS"))
                    && pmap
                        .get("PARAM_MODIFIERS")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        == 0
                    && pmap.get("PARAM_X").and_then(|v| v.as_i64()).is_some()
                    && pmap.get("PARAM_Y").and_then(|v| v.as_i64()).is_some();
            }
            op.map(|o| BATCH_UNIT_OPS.contains(&o)).unwrap_or(false)
        }
        "unit_command" => {
            op.map(|o| BATCH_UNIT_CMDS.contains(&o)).unwrap_or(false)
                && obj.get("unit_id").and_then(|v| v.as_i64()).is_some()
        }
        "production" => {
            matches!(op.unwrap_or("EXCLUSIVE"), "EXCLUSIVE" | "APPEND")
                && obj.get("city_id").and_then(|v| v.as_i64()).is_some()
                && matches!(
                    obj.get("item_type").and_then(|v| v.as_str()),
                    Some("UNIT" | "BUILDING" | "DISTRICT" | "PROJECT")
                )
                && obj.get("item").and_then(|v| v.as_str()).is_some()
        }
        "city_command" => {
            op.map(|o| BATCH_CITY_CMDS.contains(&o)).unwrap_or(false)
                && obj.get("city_id").and_then(|v| v.as_i64()).is_some()
        }
        "player_operation" => {
            op.map(|o| BATCH_PLAYER_OPS.contains(&o)).unwrap_or(false)
                && obj.get("parameters").map(|v| v.is_array()).unwrap_or(false)
        }
        _ => false,
    }
}

pub fn inspect_wave_actions(
    t: &mut dyn TunerExec,
    actions: &[Value],
    state_meta: &Value,
) -> Result<HashMap<usize, Value>, String> {
    if actions.len() < 2 {
        return Ok(HashMap::new());
    }
    let mut occupied: HashSet<(i64, i64)> = HashSet::new();
    if let Some(arr) = state_meta.get("occupied_unit_xys").and_then(|v| v.as_array()) {
        for xy in arr {
            if let Some(pair) = xy.as_array() {
                if pair.len() == 2 {
                    if let (Some(x), Some(y)) = (pair[0].as_i64(), pair[1].as_i64()) {
                        occupied.insert((x, y));
                    }
                }
            }
        }
    }
    let actor = req_i64(state_meta.get("player_id"), "actor")?;
    let human = req_i64(state_meta.get("human_player_id"), "human")?;
    let turn = req_i64(state_meta.get("turn"), "turn")?;
    if actor == human {
        return Ok(HashMap::new());
    }

    enum Spec<'a> {
        Move(usize, i64, i64, i64, &'a [Value]),
        UnitOp(usize, i64, &'a str, &'a [Value]),
        UnitCmd(usize, i64, &'a str, &'a [Value]),
        Production(usize, i64, &'a Value),
        CityCmd(usize, i64, &'a str, bool, &'a [Value]),
        PlayerOp(usize, &'a Value),
    }

    let mut specs: Vec<Spec<'_>> = Vec::new();
    let mut seen_units: HashSet<i64> = HashSet::new();
    let mut claimed_dests: HashSet<(i64, i64)> = HashSet::new();
    let mut seen_prod_cities: HashSet<i64> = HashSet::new();
    let mut seen_governors: HashSet<String> = HashSet::new();
    let mut seen_prod = false;

    for (idx, act) in actions.iter().enumerate() {
        if !is_batchable_wave_action(act) {
            break;
        }
        let raw_kind = act.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let raw_op = act.get("operation").and_then(|v| v.as_str()).unwrap_or("");
        let (kind, op) = normalize_unit_action(raw_kind, raw_op);
        let empty_slice: &[Value] = &[];
        let params_slice = act
            .get("parameters")
            .and_then(|v| v.as_array())
            .map(|v| v.as_slice())
            .unwrap_or(empty_slice);
        match kind {
            "unit_operation" => {
                let uid = act["unit_id"].as_i64().unwrap();
                if !seen_units.insert(uid) {
                    break;
                }
                if op == "UNITOPERATION_MOVE_TO" {
                    let mut px = None;
                    let mut py = None;
                    for p in params_slice {
                        match p.get("key").and_then(|v| v.as_str()) {
                            Some("PARAM_X") => px = p.get("value").and_then(|v| v.as_i64()),
                            Some("PARAM_Y") => py = p.get("value").and_then(|v| v.as_i64()),
                            _ => {}
                        }
                    }
                    let (Some(x), Some(y)) = (px, py) else { break };
                    if occupied.contains(&(x, y)) || claimed_dests.contains(&(x, y)) {
                        break;
                    }
                    claimed_dests.insert((x, y));
                    specs.push(Spec::Move(idx, uid, x, y, params_slice));
                } else {
                    if BATCH_TERMINAL_OPS.contains(&op) {
                        claimed_dests.clear();
                        occupied.clear();
                    }
                    specs.push(Spec::UnitOp(idx, uid, op, params_slice));
                }
            }
            "unit_command" => {
                let uid = act["unit_id"].as_i64().unwrap();
                if !seen_units.insert(uid) {
                    break;
                }
                specs.push(Spec::UnitCmd(idx, uid, op, params_slice));
            }
            "production" => {
                let cid = act["city_id"].as_i64().unwrap();
                if seen_prod || !seen_prod_cities.insert(cid) {
                    break;
                }
                seen_prod = true;
                specs.push(Spec::Production(idx, cid, act));
            }
            "city_command" => {
                let cid = act["city_id"].as_i64().unwrap();
                let is_dist = act.get("item_type").and_then(|v| v.as_str()) == Some("DISTRICT");
                specs.push(Spec::CityCmd(idx, cid, op, is_dist, params_slice));
            }
            "player_operation" => {
                if op == "ASSIGN_GOVERNOR" || op == "PROMOTE_GOVERNOR" {
                    let gt = params_slice.iter().find_map(|p| {
                        (p.get("key").and_then(|v| v.as_str()) == Some("PARAM_GOVERNOR_TYPE"))
                            .then(|| p.get("value").and_then(|v| v.as_str()))
                            .flatten()
                    });
                    let Some(gt_s) = gt else { break };
                    if !seen_governors.insert(gt_s.to_string()) {
                        break;
                    }
                } else if op == "GIVE_INFLUENCE_TOKEN" {
                    break;
                }
                specs.push(Spec::PlayerOp(idx, act));
            }
            _ => break,
        }
    }

    if specs.len() < 2 {
        return Ok(HashMap::new());
    }

    let mut checks = Vec::new();
    let mut need_move_row = false;
    let mut emitted: Vec<(&'static str, usize)> = Vec::new();
    for spec in specs {
        match spec {
            Spec::Move(idx, uid, tx, ty, plist) => {
                need_move_row = true;
                let mut pl = Vec::new();
                for v in plist {
                    pl.push(format!(
                        "params[assert(UnitOperationTypes[{}])]={}",
                        lua_string(req_str(v.get("key"), "k")?),
                        unit_param_lua(v)?
                    ));
                }
                let p_stmt = if pl.is_empty() {
                    String::new()
                } else {
                    format!("{};", pl.join(";"))
                };
                checks.push(format!(
                    r#"do local u=UnitManager.GetUnit({actor},{uid});local target=Map.GetPlot({tx},{ty});if u and u:GetOwner()=={actor} and target then local info=UnitManager.GetMoveToPathEx(u,target:GetIndex());local plen=(type(info)=="table" and type(info.plots)=="table") and #info.plots or -1;local can=false;if plen>0 then local params={{}};{p_stmt}can=(UnitManager.CanStartOperation(u,moveRow.Hash,nil,params,true)==true) end;out["{idx}"]={{path_length=plen,can_start=can,dest_plot=target:GetIndex(),path_plots=(plen>0 and can) and info.plots or nil}} end end"#
                ));
                emitted.push(("move", idx));
            }
            Spec::UnitOp(idx, uid, op, plist) => {
                let mut pl = Vec::new();
                for v in plist {
                    pl.push(format!(
                        "params[assert(UnitOperationTypes[{}])]={}",
                        lua_string(req_str(v.get("key"), "k")?),
                        unit_param_lua(v)?
                    ));
                }
                let p_stmt = if pl.is_empty() {
                    String::new()
                } else {
                    format!("{};", pl.join(";"))
                };
                checks.push(format!(
                    r#"do local u=UnitManager.GetUnit({actor},{uid});local row=GameInfo.UnitOperations[{}];if u and u:GetOwner()=={actor} and row then local params={{}};{p_stmt}local can=(UnitManager.CanStartOperation(u,row.Hash,nil,params,true)==true);out["{idx}"]={{can_start=can}} end end"#,
                    lua_string(op)
                ));
                emitted.push(("unit_op", idx));
            }
            Spec::UnitCmd(idx, uid, op, plist) => {
                let mut pl = Vec::new();
                for v in plist {
                    pl.push(format!(
                        "params[assert(UnitCommandTypes[{}])]={}",
                        lua_string(req_str(v.get("key"), "k")?),
                        unit_param_lua(v)?
                    ));
                }
                let p_stmt = if pl.is_empty() {
                    String::new()
                } else {
                    format!("{};", pl.join(";"))
                };
                checks.push(format!(
                    r#"do local u=UnitManager.GetUnit({actor},{uid});local row=GameInfo.UnitCommands[{}];if u and u:GetOwner()=={actor} and row then local params={{}};{p_stmt}local can=(UnitManager.CanStartCommand(u,row.Hash,params,true)==true);out["{idx}"]={{can_start=can}} end end"#,
                    lua_string(op)
                ));
                emitted.push(("unit_cmd", idx));
            }
            Spec::Production(idx, cid, act) => {
                let p_code = production_params_lua(act)?.replace('\n', " ");
                checks.push(format!(
                    r#"do local c=CityManager.GetCity({actor},{cid});if c and c:GetOwner()=={actor} then local params={{}};{p_code}local can=(CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,true)==true);out["{idx}"]={{can_start=can}} end end"#
                ));
                emitted.push(("production", idx));
            }
            Spec::CityCmd(idx, cid, op, is_dist, plist) => {
                let mut pl = Vec::new();
                for v in plist {
                    pl.push(format!(
                        "params[assert(CityCommandTypes[{}])]={}",
                        lua_string(req_str(v.get("key"), "k")?),
                        city_cmd_param_lua(v)?
                    ));
                }
                let p_stmt = if pl.is_empty() {
                    String::new()
                } else {
                    format!("{};", pl.join(";"))
                };
                let getter = if is_dist {
                    format!("local c=Players[{actor}]:GetDistricts():FindID({cid});if c then ")
                } else {
                    format!("local c=CityManager.GetCity({actor},{cid});if c and c:GetOwner()=={actor} then ")
                };
                checks.push(format!(
                    r#"do {getter}local command=CityCommandTypes[{}];if command then local params={{}};{p_stmt}local can=(CityManager.CanStartCommand(c,command,params,true)==true);out["{idx}"]={{can_start=can}} end end end"#,
                    lua_string(op)
                ));
                emitted.push(("city_cmd", idx));
            }
            Spec::PlayerOp(idx, act) => {
                let setup_stmts = player_setup_lua(act, actor)?
                    .lines()
                    .map(|l| l.trim().trim_end_matches(';'))
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join(";");
                checks.push(format!(
                    r#"do {setup_stmts};local can=(UI.CanStartPlayerOperation({actor},operation,params,true)==true);out["{idx}"]={{can_start=can}} end"#
                ));
                emitted.push(("player_op", idx));
            }
        }
    }

    if emitted.len() < 2 {
        return Ok(HashMap::new());
    }
    let move_decl = if need_move_row {
        r#"local moveRow=assert(GameInfo.UnitOperations["UNITOPERATION_MOVE_TO"]);"#
    } else {
        ""
    };
    let ser = lua_text("serialization.lua")?;
    let guard = guard_lua(req_str(state_meta.get("game_id"), "game_id")?, human)?;
    let code = format!(
        "{ser}{guard}assert({},\"Turn changed\");local p=assert(Players[{actor}]);if p:IsHuman() or not p:IsTurnActive() then error(\"Query actor is not an active computer civilization\") end;\n{move_decl}local out={{}};\n{}\nprint(\"CIVAI_JSON|\"..CivAIEncode(out))",
        ui_turn_lua(turn, human),
        checks.join("\n")
    );
    let res = run_ig_with_catchup(t, &code, actor, human, turn)?;
    let Some(res_obj) = res.as_object() else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::new();
    let mut claimed_dest_plots: HashSet<i64> = HashSet::new();
    for (cat, idx) in emitted {
        let src = match cat {
            "move" | "unit_op" => "UnitManager.CanStartOperation",
            "unit_cmd" => "UnitManager.CanStartCommand",
            "production" => "CityManager.CanStartOperation",
            "city_cmd" => "CityManager.CanStartCommand",
            _ => "UI.CanStartPlayerOperation",
        };
        if let Some(row) = res_obj.get(&idx.to_string()).and_then(|v| v.as_object()) {
            let can = row.get("can_start").and_then(|v| v.as_bool()) == Some(true);
            if cat == "move" {
                let plen = row.get("path_length").and_then(|v| v.as_i64()).unwrap_or(0);
                if plen > 0 && can {
                    let path_intersects_earlier_dest = row
                        .get("path_plots")
                        .and_then(|v| v.as_array())
                        .map(|plots| {
                            plots
                                .iter()
                                .filter_map(|p| p.as_i64())
                                .any(|pidx| claimed_dest_plots.contains(&pidx))
                        })
                        .unwrap_or(false);
                    if path_intersects_earlier_dest {
                        // Earlier move's destination lies on this move's path: stop batched preflight
                        // here so earlier moves flush first and this move is live-inspected afterward.
                        break;
                    }
                    if let Some(dp) = row.get("dest_plot").and_then(|v| v.as_i64()) {
                        claimed_dest_plots.insert(dp);
                    }
                    out.insert(
                        idx,
                        json!({
                            "source": src,
                            "can_start": true,
                            "blocked": false,
                            "code": null,
                            "movement_path": {
                                "source": "UnitManager.GetMoveToPathEx",
                                "path_length": plen,
                                "blocked": false,
                                "code": null,
                            },
                            "batched_wave_preflight": true,
                        }),
                    );
                }
            } else if can {
                out.insert(
                    idx,
                    json!({
                        "source": src,
                        "can_start": true,
                        "blocked": false,
                        "code": null,
                        "batched_wave_preflight": true,
                    }),
                );
            }
        }
    }
    Ok(out)
}

pub fn inspect_request(
    t: &mut dyn TunerExec,
    action: &Value,
    state_meta: &Value,
) -> Result<Value, String> {
    let raw_kind = action.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let raw_op = action.get("operation").and_then(|v| v.as_str()).unwrap_or("");
    let (kind, op) = normalize_unit_action(raw_kind, raw_op);
    if kind == "unit_operation" && op == "UNITOPERATION_MOVE_TO" {
        if let Some(combined) = inspect_move_combined(t, action, state_meta)? {
            return Ok(combined);
        }
    }
    let actor = req_i64(state_meta.get("player_id"), "actor")?;
    let human = req_i64(state_meta.get("human_player_id"), "human")?;
    let turn = req_i64(state_meta.get("turn"), "turn")?;
    let ser = lua_text("serialization.lua")?;
    let guard = format!(
        "{}assert({},\"Turn changed\");local p=assert(Players[{actor}]);if p:IsHuman() or not p:IsTurnActive() then error(\"Query actor is not an active computer civilization\") end;\n",
        guard_lua(req_str(state_meta.get("game_id"), "game_id")?, human)?,
        ui_turn_lua(turn, human)
    );

    let (source, body) = match kind {
        "unit_operation" => {
            if ESPIONAGE_TARGET_OPS.contains(&op) {
                return Ok(Value::Null);
            }
            let uid = req_i64(action.get("unit_id"), "unit_id")?;
            let mut pl = Vec::new();
            if let Some(arr) = action.get("parameters").and_then(|v| v.as_array()) {
                for v in arr {
                    pl.push(format!(
                        "params[assert(UnitOperationTypes[{}])]={}",
                        lua_string(req_str(v.get("key"), "k")?),
                        unit_param_lua(v)?
                    ));
                }
            }
            let p_stmt = if pl.is_empty() {
                String::new()
            } else {
                format!("{}\n", pl.join("\n"))
            };
            (
                "UnitManager.CanStartOperation",
                format!(
                    "local u=assert(UnitManager.GetUnit({actor},{uid}))\nlocal row=assert(GameInfo.UnitOperations[{}])\nlocal params={{}}\n{p_stmt}local can=(UnitManager.CanStartOperation(u,row.Hash,nil,params,true)==true)\nprint(\"CIVAI_JSON|\"..CivAIEncode({{can_start=can}}))",
                    lua_string(op)
                ),
            )
        }
        "unit_command" => {
            let uid = req_i64(action.get("unit_id"), "unit_id")?;
            let mut pl = Vec::new();
            if let Some(arr) = action.get("parameters").and_then(|v| v.as_array()) {
                for v in arr {
                    pl.push(format!(
                        "params[assert(UnitCommandTypes[{}])]={}",
                        lua_string(req_str(v.get("key"), "k")?),
                        unit_param_lua(v)?
                    ));
                }
            }
            let p_stmt = if pl.is_empty() {
                String::new()
            } else {
                format!("{}\n", pl.join("\n"))
            };
            (
                "UnitManager.CanStartCommand",
                format!(
                    "local u=assert(UnitManager.GetUnit({actor},{uid}))\nlocal row=assert(GameInfo.UnitCommands[{}])\nlocal params={{}}\n{p_stmt}local can=(UnitManager.CanStartCommand(u,row.Hash,params,true)==true)\nprint(\"CIVAI_JSON|\"..CivAIEncode({{can_start=can}}))",
                    lua_string(op)
                ),
            )
        }
        "production" => {
            let cid = req_i64(action.get("city_id"), "city_id")?;
            (
                "CityManager.CanStartOperation",
                format!(
                    "local c=assert(CityManager.GetCity({actor},{cid}))\nlocal params={{}}\n{}\nlocal can=(CityManager.CanStartOperation(c,CityOperationTypes.BUILD,params,true)==true)\nprint(\"CIVAI_JSON|\"..CivAIEncode({{can_start=can}}))",
                    production_params_lua(action)?
                ),
            )
        }
        "city_command" => {
            let cid = req_i64(action.get("city_id"), "city_id")?;
            let getter = if action.get("item_type").and_then(|v| v.as_str()) == Some("DISTRICT") {
                format!("Players[{actor}]:GetDistricts():FindID({cid})")
            } else {
                format!("CityManager.GetCity({actor},{cid})")
            };
            let mut pl = Vec::new();
            let mut purchase_guard = "true".to_string();
            if let Some(arr) = action.get("parameters").and_then(|v| v.as_array()) {
                for v in arr {
                    let k = req_str(v.get("key"), "k")?;
                    if op == "PURCHASE" && k == "PARAM_BUILDING_TYPE" {
                        if let Some(bs) = v.get("value").and_then(|val| val.as_str()) {
                            pl.push(format!("local _pb=GameInfo.Buildings[{}]", lua_string(bs)));
                            purchase_guard = "(_pb~=nil and not _pb.IsWonder and not _pb.InternalOnly and _pb.PrereqDistrict~=nil)".to_string();
                        }
                    } else if op == "PURCHASE" && k == "PARAM_DISTRICT_TYPE" {
                        if let Some(ds) = v.get("value").and_then(|val| val.as_str()) {
                            pl.push(format!("local _pd=GameInfo.Districts[{}]", lua_string(ds)));
                            purchase_guard = "(_pd~=nil and not _pd.InternalOnly)".to_string();
                        }
                    } else if op == "PURCHASE" && k == "PARAM_UNIT_TYPE" {
                        if let Some(us) = v.get("value").and_then(|val| val.as_str()) {
                            pl.push(format!("local _pu=GameInfo.Units[{}]", lua_string(us)));
                            purchase_guard = "(_pu~=nil and (_pu.CanTrain or _pu.MustPurchase or _pu.PurchaseYield~=nil))".to_string();
                        }
                    }
                    pl.push(format!(
                        "params[assert(CityCommandTypes[{}])]={}",
                        lua_string(k),
                        city_cmd_param_lua(v)?
                    ));
                }
            }
            let p_stmt = if pl.is_empty() {
                String::new()
            } else {
                format!("{}\n", pl.join("\n"))
            };
            (
                "CityManager.CanStartCommand",
                format!(
                    "local c=assert({getter})\nlocal command=assert(CityCommandTypes[{}])\nlocal params={{}}\n{p_stmt}local can=({purchase_guard} and CityManager.CanStartCommand(c,command,params,true)==true)\nprint(\"CIVAI_JSON|\"..CivAIEncode({{can_start=can}}))",
                    lua_string(op)
                ),
            )
        }
        "player_operation" => (
            "UI.CanStartPlayerOperation",
            format!(
                "{}\nlocal can=(UI.CanStartPlayerOperation({actor},operation,params,true)==true);print(\"CIVAI_JSON|\"..CivAIEncode({{can_start=can}}))",
                player_setup_lua(action, actor)?
            ),
        ),
        _ => return Ok(Value::Null),
    };
    let res = run_ig_with_catchup(t, &format!("{ser}{guard}{body}"), actor, human, turn)?;
    let can = res
        .get("can_start")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(json!({
        "source": source,
        "can_start": can,
        "blocked": !can,
        "code": if can { Value::Null } else { json!("ENGINE_REQUEST_UNAVAILABLE") },
    }))
}

pub fn dispatch_single_action(
    t: &mut dyn TunerExec,
    hooks: &mut (dyn NativeHooksApi + 'static),
    action: &Value,
    action_id: &str,
    state_meta: &Value,
    watch_gp_works: bool,
    settle_polls: usize,
    want_full_snapshot: bool,
) -> Result<Value, String> {
    dispatch_single_action_ex(
        t,
        hooks,
        action,
        action_id,
        state_meta,
        watch_gp_works,
        settle_polls,
        want_full_snapshot,
        SnapshotOptions {
            for_interrupt: false,
            snap_mode: "fast_wave",
            delta_map: false,
            known_map_seq: 0,
        },
    )
}

pub fn dispatch_single_action_ex(
    t: &mut dyn TunerExec,
    hooks: &mut (dyn NativeHooksApi + 'static),
    action: &Value,
    action_id: &str,
    state_meta: &Value,
    watch_gp_works: bool,
    settle_polls: usize,
    want_full_snapshot: bool,
    snap_opts: SnapshotOptions<'_>,
) -> Result<Value, String> {
    let player = req_i32(state_meta.get("player_id"), "player_id")?;
    let human = req_i64(state_meta.get("human_player_id"), "human_player_id")?;
    let kind = req_str(action.get("kind"), "action.kind")?;
    let op = action.get("operation").and_then(|v| v.as_str()).unwrap_or("");
    let ser = lua_text("serialization.lua")?;
    let guard = guard_lua(req_str(state_meta.get("game_id"), "game_id")?, human)?;

    let gp_watching = kind == "unit_command" && op == "UNITCOMMAND_ACTIVATE_GREAT_PERSON";
    if gp_watching {
        let uid = req_i64(action.get("unit_id"), "unit_id")?;
        let clear = "if CivAIGreatPersonActivationListener then Events.UnitGreatPersonActivated.Remove(CivAIGreatPersonActivationListener);CivAIGreatPersonActivationListener=nil end\nif CivAIGreatWorkCreatedListener then Events.GreatWorkCreated.Remove(CivAIGreatWorkCreatedListener);CivAIGreatWorkCreatedListener=nil end\n";
        let watch_b = if watch_gp_works { "true" } else { "false" };
        t.execute(
            &format!(
                r#"{guard}{clear}{ser}
local events=CivAIArray(); CivAIGreatPersonActivationEvents=events
CivAIGreatPersonActivationListener=function(owner,unit,class,person) if owner=={player} and unit=={uid} then events[#events+1]={{owner=owner,unit=unit,class=class,person=person}} end end
Events.UnitGreatPersonActivated.Add(CivAIGreatPersonActivationListener)
if {watch_b} then
 CivAIGreatWorkCreatedListener=function(owner,creator,x,y,building,work) if owner=={player} then events[#events+1]={{owner=owner,creator=creator,x=x,y=y,building=building,work=work}} end end
 Events.GreatWorkCreated.Add(CivAIGreatWorkCreatedListener)
end"#
            ),
            "InGame",
        )?;
    }

    let exec_res = (|| -> Result<(Vec<String>, Value), String> {
        let output = if UI_ACTION_KINDS.contains(&kind) {
            exec_guard(t, state_meta, action_id)?;
            hooks.authorize(t, player, action)?;
            if GREAT_PERSON_AWARDS.contains(&op) {
                let person = action
                    .get("parameters")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|p| {
                            (p.get("key").and_then(|v| v.as_str())
                                == Some("PARAM_GREAT_PERSON_INDIVIDUAL_TYPE"))
                            .then(|| p.get("value").and_then(|v| v.as_i64()))
                            .flatten()
                        })
                    })
                    .ok_or_else(|| "Missing PARAM_GREAT_PERSON_INDIVIDUAL_TYPE".to_string())?;
                hooks.allow_great_person(player, person as i32)?;
            }
            let res = (|| {
                let out = t.execute(&ui_action_lua(action, player as i64, human)?, "InGame")?;
                let st = hooks.status()?;
                if !st.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                    return Err("Native request grant was not consumed".to_string());
                }
                Ok(out)
            })();
            let _ = hooks.clear_grant();
            res?
        } else {
            t.execute_gc(&action_lua(action, state_meta, action_id)?)?
        };
        let activations = if gp_watching {
            let mut ev = Value::Null;
            for attempt in 0..6 {
                if attempt > 0 {
                    thread::sleep(Duration::from_millis(30));
                }
                ev = read_blob(&t.execute(
                    &format!(
                        r#"{guard}{ser}print("CIVAI_JSON|"..CivAIEncode(CivAIGreatPersonActivationEvents))"#
                    ),
                    "InGame",
                )?)?;
                if ev.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                    break;
                }
            }
            ev
        } else {
            Value::Null
        };
        Ok((output, activations))
    })();

    if gp_watching {
        let _ = t.execute(
            &format!(
                "{guard}if CivAIGreatPersonActivationListener then Events.UnitGreatPersonActivated.Remove(CivAIGreatPersonActivationListener);CivAIGreatPersonActivationListener=nil end\nif CivAIGreatWorkCreatedListener then Events.GreatWorkCreated.Remove(CivAIGreatWorkCreatedListener);CivAIGreatWorkCreatedListener=nil end\nCivAIGreatPersonActivationEvents=nil"
            ),
            "InGame",
        );
    }

    let (output, activations) = exec_res?;
    let mut snapshots = Vec::new();
    if want_full_snapshot {
        if settle_polls > 0 {
            let sleep_ms = (settle_polls.min(3) as u64) * 50;
            thread::sleep(Duration::from_millis(sleep_ms));
        }
        snapshots.push(snapshot_observe_ex(t, Some(hooks), player, snap_opts)?);
    }
    Ok(json!({"output": output, "activations": activations, "snapshots": snapshots}))
}

/// Max independent requests sent to the engine in one Lua call (well under the native 64-grant cap).
const FAST_CHUNK_MAX: usize = 24;

struct FastItem {
    index: usize,
    action_id: String,
    action: Value,
    preflight: Value,
}

struct PendingFollowup {
    parent_index: usize,
    kind: String,
    action_id: String,
    action: Value,
    expect_xy: Option<(i64, i64)>,
    unit_id: Option<i64>,
    watch_gp_works: bool,
    expect_max_damage: i64,
    max_wait_ms: u64,
}

fn parse_pending_followup(parent_index: usize, item: &Value) -> Option<PendingFollowup> {
    let f = item.get("followup")?.as_object()?;
    let kind = f.get("kind")?.as_str()?.trim().to_string();
    if !matches!(
        kind.as_str(),
        "unit_after_move"
            | "found_city_build"
            | "appoint_assign_governor"
            | "gp_after_move"
            | "queue_append_build"
            | "safe_post_move_skip"
    ) {
        return None;
    }
    let action_id = f.get("action_id")?.as_str()?.trim().to_string();
    if action_id.is_empty() {
        return None;
    }
    let action = f.get("action")?.clone();
    if !action.is_object() {
        return None;
    }
    let expect_xy = f.get("expect_xy").and_then(|v| v.as_array()).and_then(|a| {
        if a.len() == 2 {
            Some((a[0].as_i64()?, a[1].as_i64()?))
        } else {
            None
        }
    });
    let unit_id = f.get("unit_id").and_then(|v| v.as_i64());
    let watch_gp_works = f
        .get("watch_gp_works")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let expect_max_damage = f
        .get("expect_max_damage")
        .and_then(|v| v.as_i64())
        .unwrap_or(100);
    let max_wait_ms = f
        .get("max_wait_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(240)
        .clamp(40, 350);
    Some(PendingFollowup {
        parent_index,
        kind,
        action_id,
        action,
        expect_xy,
        unit_id,
        watch_gp_works,
        expect_max_damage,
        max_wait_ms,
    })
}

/// Poll GameCore readiness for `unit_after_move`, `gp_after_move`, and `found_city_build` followups
/// in ONE batched Lua call, including a 2-hex ambush safety scan around every moved unit destination.
fn probe_gc_followups(
    t: &mut dyn TunerExec,
    player: i32,
    followups: &[&PendingFollowup],
) -> Result<HashMap<usize, (String, Option<i64>)>, String> {
    let mut checks = Vec::new();
    for f in followups {
        match f.kind.as_str() {
            "unit_after_move" | "gp_after_move" => {
                let (Some(uid), Some((ex, ey))) = (f.unit_id, f.expect_xy) else {
                    continue;
                };
                checks.push(format!(
                    r#"do local u=p:GetUnits():FindID({uid})
if not u or u:IsDead() or u:IsDelayedDeath() then out["{idx}"]={{s="UNIT_MISSING"}}
elseif u:GetX()~={ex} or u:GetY()~={ey} then out["{idx}"]={{s="WAITING"}}
elseif (u:GetMovesRemaining() or 0)<=0 then out["{idx}"]={{s="NO_MOVES"}}
else
 local danger=false
 for dx=-2,2 do for dy=-2,2 do
  local px,py={ex}+dx,{ey}+dy
  local pl=Map.GetPlot(px,py)
  if pl and Map.GetPlotDistance({ex},{ey},px,py)<=2 and vis and vis:IsVisible(px,py) then
   local us=Map.GetUnitsAt(pl)
   if us then
    for eu in us:Units() do
     local eo=eu:GetOwner()
     if eo~=nil and eo~={player} and (eo==63 or (dip and dip:IsAtWarWith(eo))) then danger=true; break end
    end
   end
  end
  if danger then break end
 end if danger then break end end
 out["{idx}"]={{s=danger and "HOSTILE_NEAR_DEST" or "READY"}}
end end"#,
                    idx = f.parent_index
                ));
            }
            "safe_post_move_skip" => {
                let (Some(uid), Some((ex, ey))) = (f.unit_id, f.expect_xy) else {
                    continue;
                };
                let max_dmg = f.expect_max_damage;
                checks.push(format!(
                    r#"do local u=p:GetUnits():FindID({uid})
if not u or u:IsDead() or u:IsDelayedDeath() then out["{idx}"]={{s="UNIT_MISSING"}}
elseif u:GetX()~={ex} or u:GetY()~={ey} then out["{idx}"]={{s="WAITING"}}
elseif (u:GetMovesRemaining() or 0)<=0 then out["{idx}"]={{s="NO_MOVES"}}
elseif (u:GetDamage() or 0)>{max_dmg} then out["{idx}"]={{s="DAMAGED"}}
elseif u.GetExperience and u:GetExperience() and u:GetExperience().CanPromote and u:GetExperience():CanPromote() then out["{idx}"]={{s="CAN_PROMOTE"}}
else
 local danger=false
 for dx=-2,2 do for dy=-2,2 do
  local px,py={ex}+dx,{ey}+dy
  local pl=Map.GetPlot(px,py)
  if pl and Map.GetPlotDistance({ex},{ey},px,py)<=2 and vis and vis:IsVisible(px,py) then
   local impIdx=pl:GetImprovementType()
   if impIdx>=0 then
    local impRow=GameInfo.Improvements[impIdx]
    if impRow and (impRow.ImprovementType=="IMPROVEMENT_GOODY_HUT" or impRow.ImprovementType=="IMPROVEMENT_BARBARIAN_CAMP") then danger=true; break end
   end
   local cAt=Cities.GetCityInPlot(px,py)
   if cAt and cAt:GetOwner()~={player} and dip and dip:IsAtWarWith(cAt:GetOwner()) then danger=true; break end
   local us=Map.GetUnitsAt(pl)
   if us then
    for eu in us:Units() do
     local eo=eu:GetOwner()
     if eo~=nil and eo~={player} and (eo==63 or (dip and dip:IsAtWarWith(eo))) then danger=true; break end
    end
   end
  end
  if danger then break end
 end if danger then break end end
 out["{idx}"]={{s=danger and "HOSTILE_NEAR_DEST" or "READY"}}
end end"#,
                    idx = f.parent_index
                ));
            }
            "found_city_build" => {
                let Some((ex, ey)) = f.expect_xy else {
                    continue;
                };
                checks.push(format!(
                    r#"do local c=Cities.GetCityInPlot({ex},{ey})
if c and c:GetOwner()=={player} then
 local bq=c:GetBuildQueue()
 local cur=bq and bq:CurrentlyBuilding() or nil
 if not cur or cur=="" or cur=="NONE" then out["{idx}"]={{s="READY",cid=c:GetID()}}
 else out["{idx}"]={{s="ALREADY_BUILDING",cid=c:GetID()}} end
else out["{idx}"]={{s="WAITING"}} end end"#,
                    idx = f.parent_index
                ));
            }
            "queue_append_build" => {
                let Some(cid) = f.action.get("city_id").and_then(|v| v.as_i64()) else {
                    continue;
                };
                checks.push(format!(
                    r#"do local c=CityManager.GetCity({player},{cid})
if c and c:GetOwner()=={player} then
 local bq=c:GetBuildQueue()
 local cur=bq and bq:CurrentlyBuilding() or nil
 if cur and cur~="" and cur~="NONE" then out["{idx}"]={{s="READY",cid={cid}}}
 else out["{idx}"]={{s="WAITING"}} end
else out["{idx}"]={{s="CITY_MISSING"}} end end"#,
                    idx = f.parent_index
                ));
            }
            _ => {}
        }
    }
    if checks.is_empty() {
        return Ok(HashMap::new());
    }
    let ser = lua_text("serialization.lua")?;
    let code = format!(
        "{ser}\nlocal p=assert(Players[{player}]);local vis=PlayersVisibility[{player}];local dip=p:GetDiplomacy();local out={{}}\n{}\nprint(\"CIVAI_JSON|\"..CivAIEncode(out))",
        checks.join("\n")
    );
    let blob = read_blob(&t.execute_gc(&code)?)?;
    let mut out = HashMap::new();
    if let Some(obj) = blob.as_object() {
        for (k, v) in obj {
            if let Ok(pidx) = k.parse::<usize>() {
                let status = v
                    .get("s")
                    .and_then(|s| s.as_str())
                    .unwrap_or("WAITING")
                    .to_string();
                let cid = v.get("cid").and_then(|c| c.as_i64());
                out.insert(pidx, (status, cid));
            }
        }
    }
    Ok(out)
}

fn execute_pending_followups(
    t: &mut dyn TunerExec,
    hooks: &mut (dyn NativeHooksApi + 'static),
    state_meta: &Value,
    player: i32,
    followups: Vec<PendingFollowup>,
    results: &mut [Value],
    snap_opts: SnapshotOptions<'_>,
) -> Result<bool, String> {
    let dispatched_parents: HashSet<usize> = results
        .iter()
        .filter(|r| r.get("dispatched").and_then(|v| v.as_bool()) == Some(true))
        .filter_map(|r| r.get("index").and_then(|v| v.as_u64()).map(|n| n as usize))
        .collect();
    let active: Vec<PendingFollowup> = followups
        .into_iter()
        .filter(|f| dispatched_parents.contains(&f.parent_index))
        .collect();
    if active.is_empty() {
        return Ok(false);
    }

    let mut statuses: HashMap<usize, (String, Option<i64>)> = HashMap::new();
    let gc_indices: Vec<usize> = active
        .iter()
        .enumerate()
        .filter(|(_, f)| f.kind != "appoint_assign_governor")
        .map(|(i, _)| i)
        .collect();
    if !gc_indices.is_empty() {
        let max_wait = active
            .iter()
            .filter(|f| f.kind != "appoint_assign_governor")
            .map(|f| f.max_wait_ms)
            .max()
            .unwrap_or(240);
        let deadline = Instant::now() + Duration::from_millis(max_wait);
        loop {
            let waiting_refs: Vec<&PendingFollowup> = gc_indices
                .iter()
                .map(|&i| &active[i])
                .filter(|f| {
                    statuses
                        .get(&f.parent_index)
                        .map(|(s, _)| s == "WAITING")
                        .unwrap_or(true)
                })
                .collect();
            if waiting_refs.is_empty() {
                break;
            }
            let probed = probe_gc_followups(t, player, &waiting_refs)?;
            for (k, v) in probed {
                statuses.insert(k, v);
            }
            let any_waiting = gc_indices.iter().any(|&i| {
                statuses
                    .get(&active[i].parent_index)
                    .map(|(s, _)| s == "WAITING")
                    .unwrap_or(true)
            });
            if !any_waiting || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    let mut any_f2_dispatched = false;
    for mut f in active {
        let mut f2_res = json!({"dispatched": false, "action_id": f.action_id, "kind": f.kind});
        let ready = if f.kind == "appoint_assign_governor" {
            let mut ok_pf = false;
            let mut last_pf = Value::Null;
            for attempt in 0..5 {
                if attempt > 0 {
                    thread::sleep(Duration::from_millis(35));
                }
                if let Ok(pf) = inspect_request(t, &f.action, state_meta) {
                    let blocked = pf.get("blocked").and_then(|v| v.as_bool()).unwrap_or(false);
                    last_pf = pf;
                    if !blocked {
                        ok_pf = true;
                        break;
                    }
                }
            }
            if !ok_pf {
                f2_res["skipped_reason"] = json!("GOVERNOR_NOT_READY");
                f2_res["preflight"] = last_pf;
            }
            ok_pf
        } else {
            let (st, cid_opt) = statuses
                .get(&f.parent_index)
                .cloned()
                .unwrap_or_else(|| ("TIMEOUT".to_string(), None));
            if st != "READY" {
                f2_res["skipped_reason"] = json!(st);
                false
            } else {
                if f.kind == "found_city_build" {
                    if let (Some(cid), Some(aobj)) = (cid_opt, f.action.as_object_mut()) {
                        aobj.insert("city_id".into(), json!(cid));
                    } else {
                        f2_res["skipped_reason"] = json!("MISSING_CITY_ID");
                        // attach skipped below
                        if let Some(parent) = results.iter_mut().find(|r| {
                            r.get("index").and_then(|v| v.as_u64()) == Some(f.parent_index as u64)
                        }) {
                            if let Some(po) = parent.as_object_mut() {
                                po.insert("followup_result".into(), f2_res);
                            }
                        }
                        continue;
                    }
                }
                match inspect_request(t, &f.action, state_meta) {
                    Ok(pf) if !pf.get("blocked").and_then(|v| v.as_bool()).unwrap_or(false) => true,
                    Ok(pf) => {
                        f2_res["skipped_reason"] = json!("RULE_REJECTED");
                        f2_res["preflight"] = pf;
                        false
                    }
                    Err(e) => {
                        f2_res["skipped_reason"] = json!(format!("INSPECT_ERR:{e}"));
                        false
                    }
                }
            }
        };

        if ready {
            match dispatch_single_action_ex(
                t,
                hooks,
                &f.action,
                &f.action_id,
                state_meta,
                f.watch_gp_works,
                0,
                false,
                snap_opts,
            ) {
                Ok(dis) => {
                    any_f2_dispatched = true;
                    f2_res["dispatched"] = json!(true);
                    f2_res["action"] = f.action;
                    f2_res["output"] = dis["output"].clone();
                    f2_res["activations"] = dis["activations"].clone();
                }
                Err(err)
                    if err.contains("rejected by game rules")
                        || err.contains("grants were not all consumed")
                        || err.contains("Native request grant was not consumed")
                        || err.contains("Unit missing")
                        || err.contains("City missing") =>
                {
                    f2_res["skipped_reason"] = json!(format!("EXEC_REJECTED:{err}"));
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(parent) = results
            .iter_mut()
            .find(|r| r.get("index").and_then(|v| v.as_u64()) == Some(f.parent_index as u64))
        {
            if let Some(po) = parent.as_object_mut() {
                po.insert("followup_result".into(), f2_res);
            }
        }
    }
    Ok(any_f2_dispatched)
}

/// Single-entity UI requests whose legality never depends on a settle wait or a GP event listener.
/// Anything else (founding, purchases, governments, policies, player ops, GP activation) keeps the
/// one-request-per-call path.
fn is_fast_batch_action(action: &Value) -> bool {
    let raw_kind = action.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let raw_op = action.get("operation").and_then(|v| v.as_str()).unwrap_or("");
    let (kind, op) = normalize_unit_action(raw_kind, raw_op);
    match kind {
        "unit_operation" => !ESPIONAGE_TARGET_OPS.contains(&op),
        "unit_command" => op != "UNITCOMMAND_ACTIVATE_GREAT_PERSON",
        "city_command" => op == "SET_FOCUS",
        "production" => true,
        _ => false,
    }
}

/// Dispatch queued fast actions in one guarded GameCore call + one InGame call, using one-shot
/// native grants (one per request). Each item re-checks legality live in-engine before requesting;
/// if an earlier move in the same chunk changed map state (fog/ZOC/embarkation/chokepoint), only the
/// affected item soft-skips without aborting the remaining valid items in the chunk, and native
/// grant accounting still strictly verifies `grants_left == skipped_count`.
fn flush_fast_chunk(
    t: &mut dyn TunerExec,
    hooks: &mut (dyn NativeHooksApi + 'static),
    state_meta: &Value,
    player: i32,
    chunk: &mut Vec<FastItem>,
    results: &mut Vec<Value>,
) -> Result<bool, String> {
    if chunk.is_empty() {
        return Ok(false);
    }
    let items: Vec<FastItem> = std::mem::take(chunk);
    if items.len() == 1 {
        let it = &items[0];
        let dis = dispatch_single_action(t, hooks, &it.action, &it.action_id, state_meta, false, 0, false)?;
        results.push(json!({
            "index": it.index,
            "action_id": it.action_id,
            "dispatched": true,
            "preflight": it.preflight,
            "output": dis["output"],
            "activations": dis["activations"],
        }));
        return Ok(true);
    }
    let human = req_i64(state_meta.get("human_player_id"), "human_player_id")?;
    let gid = lua_string(req_str(state_meta.get("game_id"), "game_id")?);
    let turn = req_i64(state_meta.get("turn"), "turn")?;
    let chk_act = if state_meta
        .get("has_external_control")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        "true"
    } else {
        "false"
    };
    let mut guards = format!("if CIVAI_GUARD_V~=1 then\n{GUARD_FN_LUA}end\n");
    let mut body = String::new();
    for (k, it) in items.iter().enumerate() {
        guards.push_str(&format!(
            "CIVAI_GUARD({gid},{turn},{player},{},{human},{chk_act})\n",
            lua_string(&it.action_id)
        ));
        body.push_str(&format!("print(\"CIVAI_BATCH_ITEM|{k}\")\ndo\n"));
        body.push_str(&ui_action_lua_soft(&it.action, player as i64, human)?);
        body.push_str("\nend\n");
    }
    let chunk_t0 = std::time::Instant::now();
    t.execute_gc(&guards)?;
    let actions: Vec<Value> = items.iter().map(|it| it.action.clone()).collect();
    hooks.authorize_batch(t, player, &actions)?;
    let exec = (|| -> Result<(Vec<Vec<String>>, Vec<Option<String>>), String> {
        let out = t.execute(&body, "InGame")?;
        let mut per_item: Vec<Vec<String>> = vec![Vec::new(); items.len()];
        let mut cur: Option<usize> = None;
        for line in out {
            if let Some(k) = line
                .strip_prefix("CIVAI_BATCH_ITEM|")
                .and_then(|v| v.trim().parse::<usize>().ok())
            {
                cur = Some(k);
                continue;
            }
            match cur {
                Some(k) if k < per_item.len() => per_item[k].push(line),
                _ => return Err(format!("Unattributed batch output line: {line:?}")),
            }
        }
        let skipped: Vec<Option<String>> = per_item
            .iter()
            .map(|lines| {
                lines
                    .iter()
                    .find_map(|l| l.strip_prefix("CIVAI_BATCH_SKIP|").map(|r| r.trim().to_string()))
            })
            .collect();
        let skipped_count = skipped.iter().filter(|s| s.is_some()).count() as u64;
        let st = hooks.status()?;
        let left = st.get("grants_left").and_then(|v| v.as_u64()).unwrap_or(0);
        if left != skipped_count || !st.get("grant").map(|v| v.is_null()).unwrap_or(true) {
            return Err(format!(
                "Native batch grants were not all consumed ({left} left, expected {skipped_count} skipped)"
            ));
        }
        Ok((per_item, skipped))
    })();
    let _ = hooks.clear_grant();
    let (per_item, skipped) = exec?;
    let skipped_count = skipped.iter().filter(|s| s.is_some()).count();
    crate::diag::append_log(&format!(
        "[perf] fast_chunk p{player} n={} skipped={} ms={}",
        items.len(),
        skipped_count,
        chunk_t0.elapsed().as_millis()
    ));
    let mut chunk_dispatched = false;
    for ((it, output), skip_reason) in items.iter().zip(per_item).zip(skipped) {
        if let Some(reason) = skip_reason {
            let src = it
                .preflight
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("MidBatchGuard");
            results.push(json!({
                "index": it.index,
                "action_id": it.action_id,
                "dispatched": false,
                "preflight": {
                    "source": src,
                    "can_start": false,
                    "blocked": true,
                    "code": format!("MID_BATCH_{reason}"),
                    "reason": format!("Skipped mid-batch after earlier move changed legality ({reason})"),
                    "mid_batch_skipped": true,
                },
                "output": output,
                "activations": Value::Null,
            }));
        } else {
            chunk_dispatched = true;
            results.push(json!({
                "index": it.index,
                "action_id": it.action_id,
                "dispatched": true,
                "preflight": it.preflight,
                "output": output,
                "activations": Value::Null,
            }));
        }
    }
    Ok(chunk_dispatched)
}

pub fn dispatch_wave_batch(
    t: &mut dyn TunerExec,
    hooks: &mut (dyn NativeHooksApi + 'static),
    items: &[Value],
    state_meta: &Value,
) -> Result<Value, String> {
    dispatch_wave_batch_ex(
        t,
        hooks,
        items,
        state_meta,
        SnapshotOptions {
            for_interrupt: false,
            snap_mode: "fast_wave",
            delta_map: false,
            known_map_seq: 0,
        },
    )
}

pub fn dispatch_wave_batch_ex(
    t: &mut dyn TunerExec,
    hooks: &mut (dyn NativeHooksApi + 'static),
    items: &[Value],
    state_meta: &Value,
    snap_opts: SnapshotOptions<'_>,
) -> Result<Value, String> {
    let player = req_i32(state_meta.get("player_id"), "player_id")?;
    let _human = req_i64(state_meta.get("human_player_id"), "human_player_id")?;
    let actions: Vec<Value> = items
        .iter()
        .map(|it| it.get("action").cloned().unwrap_or(Value::Null))
        .collect();
    let mut batched_preflights: Option<HashMap<usize, Value>> = None;
    let mut occupied: HashSet<(i64, i64)> = HashSet::new();
    if let Some(arr) = state_meta.get("occupied_unit_xys").and_then(|v| v.as_array()) {
        for xy in arr {
            if let Some(p) = xy.as_array() {
                if p.len() == 2 {
                    if let (Some(x), Some(y)) = (p[0].as_i64(), p[1].as_i64()) {
                        occupied.insert((x, y));
                    }
                }
            }
        }
    }

    let mut results = Vec::new();
    let mut any_dispatched = false;
    // Only actions requiring a settle window reset the clock. Preflights,
    // independent commands and probes already give the game time to settle.
    let started = Instant::now();
    let mut last_settle = None;
    let mut settle_wait = Duration::ZERO;
    let mut chunk: Vec<FastItem> = Vec::new();
    let mut pending_followups: Vec<PendingFollowup> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let action = item.get("action").unwrap_or(&Value::Null);
        let action_id = req_str(item.get("action_id"), "action_id")?;
        if let Some(pfu) = parse_pending_followup(idx, item) {
            pending_followups.push(pfu);
        }
        let kind = action.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let op = action.get("operation").and_then(|v| v.as_str()).unwrap_or("");

        let needs_live_inspect = !is_batchable_wave_action(action)
            || batched_preflights
                .as_ref()
                .map(|bp| !bp.contains_key(&idx))
                .unwrap_or(true);
        if needs_live_inspect && !chunk.is_empty() {
            // Live preflight must see the effects of every earlier action in this wave.
            any_dispatched |= flush_fast_chunk(t, hooks, state_meta, player, &mut chunk, &mut results)?;
        }
        let mut preflight = Value::Null;
        if is_batchable_wave_action(action) {
            // The previous safe prefix can end at a path dependency, a
            // production change, or an unbatchable command. Once drained,
            // inspect the next independent prefix against the live board.
            if batched_preflights.as_ref().is_none_or(HashMap::is_empty) {
                let mut meta_copy = state_meta.as_object().cloned().unwrap_or_default();
                meta_copy.insert(
                    "occupied_unit_xys".into(),
                    Value::Array(occupied.iter().map(|(x, y)| json!([x, y])).collect()),
                );
                let raw_batch = inspect_wave_actions(t, &actions[idx..], &Value::Object(meta_copy))?;
                let shifted: HashMap<usize, Value> =
                    raw_batch.into_iter().map(|(rel, pf)| (idx + rel, pf)).collect();
                batched_preflights = Some(shifted);
            }
            if let Some(ref mut bp) = batched_preflights {
                if let Some(v) = bp.remove(&idx) {
                    preflight = v;
                }
            }
        }
        if preflight.is_null() {
            preflight = inspect_request(t, action, state_meta)?;
        }
        if preflight
            .get("blocked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            results.push(json!({
                "index": idx,
                "action_id": action_id,
                "dispatched": false,
                "preflight": preflight,
            }));
            batched_preflights = None;
            continue;
        }

        let invalidate_all = matches!(kind, "set_government" | "set_policies" | "great_work_move")
            || (kind == "player_operation" && !BATCH_PLAYER_OPS.contains(&op))
            || (kind == "city_command" && op != "SET_FOCUS")
            || matches!(
                op,
                "UNITOPERATION_FOUND_CITY"
                    | "UNITOPERATION_BUILD_IMPROVEMENT"
                    | "UNITOPERATION_RANGE_ATTACK"
                    | "UNITOPERATION_AIR_ATTACK"
                    | "RANGE_ATTACK"
                    | "PURCHASE"
                    | "RECRUIT_GREAT_PERSON"
                    | "PATRONIZE_GREAT_PERSON"
                    | "REJECT_GREAT_PERSON"
                    | "LEVY_MILITARY"
                    | "RETURN_LEVIED_MILITARY"
                    | "UNLOCK_POLICIES"
                    | "UNITCOMMAND_UPGRADE"
                    | "FOUND_PANTHEON"
                    | "COMMEMORATE"
                    | "ASSIGN_GOVERNOR"
                    | "PROMOTE_GOVERNOR"
                    | "APPOINT_GOVERNOR"
                    | "GIVE_INFLUENCE_TOKEN"
                    | "MOVE_GREAT_WORK"
                    | "UNITOPERATION_TELEPORT_TO_CITY"
            );
        if invalidate_all {
            batched_preflights = None;
        } else if kind == "production" {
            if let Some(ref mut bp) = batched_preflights {
                for (rel_i, rem_a) in actions[idx + 1..].iter().enumerate() {
                    if rem_a.get("kind").and_then(|v| v.as_str()) == Some("production") {
                        bp.remove(&(idx + 1 + rel_i));
                    }
                }
            }
        }

        if kind == "unit_operation" && op == "UNITOPERATION_MOVE_TO" {
            if let Some(arr) = action.get("parameters").and_then(|v| v.as_array()) {
                let mut px = None;
                let mut py = None;
                for p in arr {
                    match p.get("key").and_then(|v| v.as_str()) {
                        Some("PARAM_X") => px = p.get("value").and_then(|v| v.as_i64()),
                        Some("PARAM_Y") => py = p.get("value").and_then(|v| v.as_i64()),
                        _ => {}
                    }
                }
                if let (Some(x), Some(y)) = (px, py) {
                    occupied.insert((x, y));
                }
            }
        }

        let watch_gp = item
            .get("watch_gp_works")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !invalidate_all && !watch_gp && is_fast_batch_action(action) {
            chunk.push(FastItem {
                index: idx,
                action_id: action_id.to_string(),
                action: action.clone(),
                preflight,
            });
            if chunk.len() >= FAST_CHUNK_MAX {
                any_dispatched |= flush_fast_chunk(t, hooks, state_meta, player, &mut chunk, &mut results)?;
            }
            continue;
        }
        if !chunk.is_empty() {
            any_dispatched |= flush_fast_chunk(t, hooks, state_meta, player, &mut chunk, &mut results)?;
        }
        let dis = match dispatch_single_action(
            t,
            hooks,
            action,
            action_id,
            state_meta,
            watch_gp,
            0,
            false,
        ) {
            Ok(v) => v,
            Err(err)
                if err.contains("rejected by game rules")
                    || err.contains("grants were not all consumed")
                    || err.contains("Native request grant was not consumed")
                    || err.contains("Unit missing")
                    || err.contains("City missing") =>
            {
                batched_preflights = None;
                results.push(json!({
                    "index": idx,
                    "action_id": action_id,
                    "dispatched": false,
                    "preflight": {
                        "source": "MidBatchExec",
                        "can_start": false,
                        "blocked": true,
                        "code": "MID_BATCH_ENGINE_REJECTED",
                        "reason": err,
                        "mid_batch_skipped": true,
                    },
                }));
                continue;
            }
            Err(err) => return Err(err),
        };
        any_dispatched = true;
        if matches!(
            op,
            "UNITOPERATION_FOUND_CITY"
                | "UNITCOMMAND_ACTIVATE_GREAT_PERSON"
                | "RECRUIT_GREAT_PERSON"
                | "PATRONIZE_GREAT_PERSON"
                | "REJECT_GREAT_PERSON"
                | "PURCHASE"
                | "UNLOCK_POLICIES"
                | "UNITCOMMAND_UPGRADE"
                | "FOUND_PANTHEON"
                | "COMMEMORATE"
                | "ASSIGN_GOVERNOR"
                | "PROMOTE_GOVERNOR"
                | "APPOINT_GOVERNOR"
                | "GIVE_INFLUENCE_TOKEN"
                | "MOVE_GREAT_WORK"
                | "LEVY_MILITARY"
        ) || matches!(kind, "set_government" | "set_policies" | "great_work_move")
        {
            last_settle = Some(Instant::now());
        }
        results.push(json!({
            "index": idx,
            "action_id": action_id,
            "dispatched": true,
            "preflight": preflight,
            "output": dis["output"],
            "activations": dis["activations"],
        }));
    }

    if !chunk.is_empty() {
        any_dispatched |= flush_fast_chunk(t, hooks, state_meta, player, &mut chunk, &mut results)?;
    }
    let dispatch_time = started.elapsed();
    let followup_count = pending_followups.len();
    if !pending_followups.is_empty() && any_dispatched {
        let f2_did = execute_pending_followups(
            t,
            hooks,
            state_meta,
            player,
            pending_followups,
            &mut results,
            snap_opts,
        )?;
        if f2_did {
            last_settle = Some(Instant::now());
        }
    }
    results.sort_by_key(|r| r.get("index").and_then(|v| v.as_u64()).unwrap_or(u64::MAX));

    let before_snapshot = started.elapsed();
    if let Some(last) = last_settle {
        settle_wait = remaining_settle(last.elapsed());
        if !settle_wait.is_zero() {
            thread::sleep(settle_wait);
        }
    }
    let snap_start = Instant::now();
    let final_snapshot = if any_dispatched {
        snapshot_observe_ex(t, Some(hooks), player, snap_opts)?
    } else {
        Value::Null
    };
    if std::env::var_os("CIV6_AI_PERF_TRACE").is_some() {
        crate::diag::append_log(&format!(
            "[perf] wave p{player} n={} dispatch_us={} followups={} followup_us={} settle_us={} snapshot_us={}",
            items.len(), dispatch_time.as_micros(), followup_count,
            (before_snapshot - dispatch_time).as_micros(), settle_wait.as_micros(), snap_start.elapsed().as_micros()
        ));
    }
    Ok(json!({"results": results, "final_snapshot": final_snapshot}))
}

fn remaining_settle(elapsed: Duration) -> Duration {
    Duration::from_millis(80).saturating_sub(elapsed)
}

pub fn execute_diplo_or_congress(
    t: &mut dyn TunerExec,
    hooks: &mut dyn NativeHooksApi,
    subop: &str,
    params: &Value,
) -> Result<Value, String> {
    let ser = lua_text("serialization.lua")?;

    match subop {
        "diplomacy_request_session" => {
            let actor = req_i32(params.get("actor"), "actor")?;
            let target = req_i64(params.get("target"), "target")?;
            let kind = req_str(params.get("kind"), "kind")?;
            let action_type = req_str(params.get("action_type"), "action_type")?;
            let native_peer = params
                .get("native_peer")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let _guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            exec_guard(
                t,
                params.get("state_meta").unwrap_or(&Value::Null),
                req_str(params.get("action_id"), "action_id")?,
            )?;
            let lines = t.execute(
                &format!(
                    r#"assert(Players[{actor}]:GetDiplomacy():IsDiplomaticActionValid({},{target},true),"Diplomacy request no longer legal");print("CIVAI_HASH|"..DB.MakeHash({}))"#,
                    lua_string(action_type),
                    lua_string(kind)
                ),
                "InGame",
            )?;
            let h_raw = lines
                .iter()
                .find_map(|l| l.strip_prefix("CIVAI_HASH|"))
                .ok_or_else(|| "Missing CIVAI_HASH".to_string())?;
            let op_hash = (h_raw
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("bad hash: {e}"))? as u64
                & 0xFFFF_FFFF) as u32;
            hooks.authorize_diplomacy(actor, "diplomacy_request", target, op_hash, None, native_peer)?;
            let res = (|| {
                let output = t.execute(
                    &format!(
                        r#"assert(DiplomacyManager.RequestSession({actor},{target},{}),"Diplomacy request rejected");print("CIVAI_SESSION|"..assert(DiplomacyManager.FindOpenSessionID({actor},{target})))"#,
                        lua_string(kind)
                    ),
                    "InGame",
                )?;
                if !hooks.status()?.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                    return Err("Diplomacy request grant not consumed".to_string());
                }
                Ok(output)
            })();
            let _ = hooks.clear_grant();
            let mut output = res?;
            let session = output
                .iter()
                .find_map(|l| l.strip_prefix("CIVAI_SESSION|"))
                .ok_or_else(|| "Missing CIVAI_SESSION".to_string())?
                .trim()
                .parse::<i32>()
                .map_err(|e| format!("invalid session id: {e}"))?;
            output.extend(hooks.pump_diplomacy(t, actor, session)?);
            Ok(json!({"session": session, "output": output}))
        }

        "diplomacy_add_response" => {
            let actor = req_i32(params.get("actor"), "actor")?;
            let human = req_i64(params.get("human"), "human")?;
            let session = req_i32(params.get("session_id"), "session_id")?;
            let op_name = req_str(params.get("operation"), "operation")?;
            if !matches!(op_name, "POSITIVE" | "NEGATIVE") {
                return Err("Invalid diplomacy response operation".to_string());
            }
            let ticket = req_str(params.get("ticket"), "ticket")?;
            exec_guard(
                t,
                params.get("state_meta").unwrap_or(&Value::Null),
                req_str(params.get("action_id"), "action_id")?,
            )?;
            let lines = t.execute(
                &format!(r#"print("CIVAI_HASH|"..DB.MakeHash({}))"#, lua_string(op_name)),
                "InGame",
            )?;
            let h_raw = lines
                .iter()
                .find_map(|l| l.strip_prefix("CIVAI_HASH|"))
                .ok_or_else(|| "Missing CIVAI_HASH".to_string())?;
            let op_hash = (h_raw
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("bad hash: {e}"))? as u64
                & 0xFFFF_FFFF) as u32;
            hooks.authorize_diplomacy(
                actor,
                "diplomacy_response",
                session as i64,
                op_hash,
                Some(ticket),
                false,
            )?;
            let res = (|| {
                let output = t.execute(
                    &format!(
                        r#"assert(not Players[{actor}]:IsHuman());assert(Game.GetLocalPlayer()=={human});assert(DiplomacyManager.IsSessionIDOpen({session}),"Session closed");assert(DiplomacyManager.AddResponse({session},{actor},{}),"Reply rejected");print("DIPLOMACY_RESPONSE_RETURNED")"#,
                        lua_string(op_name)
                    ),
                    "InGame",
                )?;
                if !hooks.status()?.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                    return Err("Diplomacy response grant not consumed".to_string());
                }
                Ok(output)
            })();
            let _ = hooks.clear_grant();
            let mut output = res?;
            output.extend(hooks.pump_diplomacy(t, actor, session)?);
            Ok(json!({"output": output}))
        }

        "deal_send_response" => {
            let actor = req_i32(params.get("actor"), "actor")?;
            let target = req_i32(params.get("target"), "target")?;
            let human = req_i64(params.get("human"), "human")?;
            let op_name = req_str(params.get("operation"), "operation")?;
            if !matches!(op_name, "ACCEPTED" | "REJECTED" | "CLOSED" | "EQUALIZE_FAILED") {
                return Err("Invalid deal response operation".to_string());
            }
            let is_quote = params
                .get("is_quote")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let force_fallback = params
                .get("force_fallback")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                && matches!(op_name, "REJECTED" | "EQUALIZE_FAILED");
            let op_int = req_i64(params.get("operation_int"), "operation_int")? as u32;
            let ticket = req_str(params.get("ticket"), "ticket")?;
            let turn = req_i32(params.get("turn"), "turn")?;
            // Canonical sorted-key compact JSON matching CivAIEncode
            let items_val = params.get("items").unwrap_or(&Value::Null);
            let canonical_items = canonical_json_str(items_val)?;
            exec_guard(
                t,
                params.get("state_meta").unwrap_or(&Value::Null),
                req_str(params.get("action_id"), "action_id")?,
            )?;
            if is_quote {
                let code = if force_fallback {
                    format!(
                        r#"{ser}{TRADE_ITEMS_LUA}assert(not Players[{actor}]:IsHuman());assert(DealManager.GetWorkingDeal(DealDirection.INCOMING,{actor},{target}));DealManager.CopyIncomingToOutgoingWorkingDeal({actor},{target});assert(DealManager.AreWorkingDealsEqual({actor},{target}))"#
                    )
                } else {
                    format!(
                        r#"{ser}{TRADE_ITEMS_LUA}assert(not Players[{actor}]:IsHuman());local d=assert(DealManager.GetWorkingDeal(DealDirection.INCOMING,{actor},{target}));assert(d:IsValid());assert(CivAIEncode(CivAITradeItems(d))=={},"Quote terms changed");DealManager.CopyIncomingToOutgoingWorkingDeal({actor},{target});assert(DealManager.AreWorkingDealsEqual({actor},{target}))"#,
                        lua_string(&canonical_items)
                    )
                };
                let mut out = t.execute(&code, "InGame")?;
                out.extend(hooks.publish_deal_quote(t, actor, target, op_int, ticket, turn)?);
                return Ok(json!({"output": out}));
            }
            hooks.authorize_deal_response(actor, target, op_int, ticket)?;
            let code = if force_fallback {
                format!(
                    r#"{ser}{TRADE_ITEMS_LUA}assert(not Players[{actor}]:IsHuman() and Game.GetLocalPlayer()=={human});assert(DealManager.GetWorkingDeal(DealDirection.INCOMING,{actor},{target}));DealManager.CopyIncomingToOutgoingWorkingDeal({actor},{target});assert(DealManager.AreWorkingDealsEqual({actor},{target}));assert(DealManager.SendWorkingDeal(DealProposalAction.{op_name},{actor},{target})==1,"Deal reply was rejected");print("EXTERNAL_DEAL_RESPONSE_RETURNED")"#
                )
            } else {
                format!(
                    r#"{ser}{TRADE_ITEMS_LUA}assert(not Players[{actor}]:IsHuman() and Game.GetLocalPlayer()=={human});local d=assert(DealManager.GetWorkingDeal(DealDirection.INCOMING,{actor},{target}));assert(d:IsValid());assert(CivAIEncode(CivAITradeItems(d))=={},"Deal terms changed")
DealManager.CopyIncomingToOutgoingWorkingDeal({actor},{target});assert(DealManager.AreWorkingDealsEqual({actor},{target}));assert(DealManager.SendWorkingDeal(DealProposalAction.{op_name},{actor},{target})==1,"Deal reply was rejected");print("EXTERNAL_DEAL_RESPONSE_RETURNED")"#,
                    lua_string(&canonical_items)
                )
            };
            let res = (|| {
                let out = t.execute(&code, "InGame")?;
                if !hooks.status()?.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                    return Err("Deal reply grant was not consumed".to_string());
                }
                Ok(out)
            })();
            let _ = hooks.clear_grant();
            Ok(json!({"output": res?}))
        }

        "deal_build_and_send_draft" => {
            Err("Use structured deal_build_and_send_draft_v2".to_string())
        }

        "deal_build_and_send_draft_v2" => {
            let actor = req_i64(params.get("actor"), "actor")?;
            let target = req_i64(params.get("target"), "target")?;
            let human = req_i64(params.get("human"), "human")?;
            let op_name = req_str(params.get("operation"), "operation")?;
            if !matches!(op_name, "PROPOSED" | "ADJUSTED" | "DEMANDED") {
                return Err("Invalid deal draft operation".to_string());
            }
            let op_int = req_i64(params.get("operation_int"), "operation_int")?;
            let peace = params.get("peace").and_then(|v| v.as_bool()).unwrap_or(false);
            let human_draft = params
                .get("human_draft")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let hd_str = if human_draft { "true" } else { "false" };

            let mut code = format!(
                r#"{ser}{TRADE_ITEMS_LUA}
assert(not Players[{actor}]:IsHuman() and Players[{target}]:IsHuman()=={hd_str} and Game.GetLocalPlayer()=={human})
assert(DealProposalAction.{op_name}=={op_int})
DealManager.ClearWorkingDeal(DealDirection.OUTGOING,{actor},{target})
local draft=assert(DealManager.GetWorkingDeal(DealDirection.OUTGOING,{actor},{target}))
assert(#CivAITradeItems(draft)==0,"Working draft not empty")
"#
            );
            if peace {
                code.push_str(&format!(
                    r#"
assert(Players[{actor}]:GetDiplomacy():IsAtWarWith({target}) and Players[{actor}]:GetDiplomacy():CanMakePeaceWith({target}))
local item=assert(draft:AddItemOfType(DealItemTypes.AGREEMENTS,{actor}))
item:SetSubType(DealAgreementTypes.MAKE_PEACE);item:SetLocked(true);draft:Validate()
"#
                ));
            }
            if let Some(terms) = params.get("terms").and_then(|v| v.as_array()) {
                for term in terms {
                    let t_type = req_i64(term.get("type"), "term_type")?;
                    let t_sub = req_i64(term.get("subtype"), "term_subtype")?;
                    let t_from = req_i64(term.get("from"), "term_from")?;
                    let t_amt = req_i64(term.get("amount"), "term_amount")?;
                    let t_dur = req_i64(term.get("duration"), "term_duration")?;
                    let t_vt = req_i64(term.get("value_type"), "term_value_type")?;
                    let recipient = if t_from == actor { target } else { actor };
                    if term
                        .get("occupation_default")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        // RETURN (0): from=holder, recipient=former; CEDE (1): from=former, recipient=holder
                        let former = if t_sub == 0 { recipient } else { t_from };
                        code.push_str(&format!(
                            "local cityItem=assert(draft:FindItemByValueType(DealItemTypes.CITIES,1,{t_vt},{former}),\"Missing cession clause\");\n"
                        ));
                        if t_sub == 0 {
                            code.push_str("assert(not cityItem:IsLocked());draft:RemoveItemByID(cityItem:GetID())\n");
                        }
                    } else if t_type == -746262857 {
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.CITIES,{t_from},{recipient},{t_sub},{t_vt}));item:SetSubType({t_sub});item:SetValueType({t_vt});assert(item:IsValid(draft),\"Engine rejected city transfer\")\n"
                        ));
                    } else if t_type == 2069453869 {
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.GREATWORK,{t_from}));item:SetSubType({t_sub});item:SetValueType({t_vt})\n"
                        ));
                    } else if t_type == -1666338544 {
                        // DealItemTypes.CAPTIVE (captured spy ransom/return)
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.CAPTIVE,{t_from}));item:SetValueType({t_vt})\n"
                        ));
                    } else if t_type == -1950382900 {
                        // DealItemTypes.AGREEMENTS
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.AGREEMENTS,{t_from}));item:SetSubType({t_sub})\n"
                        ));
                        if t_dur > 0 {
                            code.push_str(&format!("item:SetDuration({t_dur})\n"));
                        }
                        if t_vt != -1 {
                            code.push_str(&format!("item:SetValueType({t_vt})\n"));
                        }
                        if t_sub == 1764885355 {
                            // DealAgreementTypes.ALLIANCE
                            code.push_str("item:SetLocked(true)\n");
                        }
                        if let Some(wt) = term.get("war_type").filter(|v| !v.is_null()) {
                            let wti = req_i64(Some(wt), "war_type")?;
                            code.push_str(&format!("item:SetParameterValue(\"WarType\",{wti})\n"));
                        }
                    } else if t_type == -1069574269 {
                        // DealItemTypes.RESOURCES
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.RESOURCES,{t_from}));item:SetDuration({t_dur});item:SetValueType({t_vt});assert(item:GetMaxAmount()>={t_amt},\"Max changed\");item:SetAmount({t_amt});assert(item:IsValid(),\"Invalid term\")\n"
                        ));
                    } else if t_type == -1992090236 {
                        // DealItemTypes.FAVOR
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.FAVOR,{t_from}));item:SetDuration({t_dur});assert(item:GetMaxAmount()>={t_amt},\"Max changed\");item:SetAmount({t_amt});assert(item:IsValid(),\"Invalid term\")\n"
                        ));
                    } else if t_type == 99290615 {
                        // DealItemTypes.GOLD
                        code.push_str(&format!(
                            "local item=assert(draft:AddItemOfType(DealItemTypes.GOLD,{t_from}));item:SetDuration({t_dur});assert(item:GetMaxAmount()>={t_amt},\"Max changed\");item:SetAmount({t_amt});assert(item:IsValid(),\"Invalid term\")\n"
                        ));
                    } else {
                        return Err(format!("Unsupported DealItemType hash: {t_type}"));
                    }
                }
            }
            code.push_str(
                "draft:Validate()\nassert(draft:IsValid(),\"Normal engine rejected draft\");print(\"CIVAI_JSON|\"..CivAIEncode(CivAITradeItems(draft)))",
            );
            let encoded = read_blob(&t.execute(&code, "InGame")?)?;
            Ok(json!({"encoded_items": encoded}))
        }

        "deal_commit_draft" => {
            let actor = req_i32(params.get("actor"), "actor")?;
            let target = req_i32(params.get("target"), "target")?;
            let op_name = req_str(params.get("operation"), "operation")?;
            let op_int = req_i64(params.get("operation_int"), "operation_int")? as u32;
            let turn = req_i32(params.get("turn"), "turn")?;
            let human_draft = params
                .get("human_draft")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let destination = if human_draft {
                "human"
            } else {
                params
                    .get("destination")
                    .and_then(|v| v.as_str())
                    .unwrap_or("bound")
            };
            let parent_ticket = params.get("parent_ticket").and_then(|v| v.as_str());
            let item_count = req_i32(params.get("item_count"), "item_count")?;
            let peace = params.get("peace").and_then(|v| v.as_bool()).unwrap_or(false);
            exec_guard(
                t,
                params.get("state_meta").unwrap_or(&Value::Null),
                req_str(params.get("action_id"), "action_id")?,
            )?;
            if human_draft {
                if let Some(pt) = parent_ticket {
                    if !pt.is_empty() {
                        let sid = req_i32(params.get("session_id"), "session_id")?;
                        let out = hooks.publish_human_deal_draft(
                            t,
                            actor,
                            sid,
                            turn,
                            op_int,
                            Some(pt),
                            item_count,
                        )?;
                        return Ok(json!({"output": out}));
                    }
                }
                let (stmt_hash, stmt_name): (u32, &str) = if op_name == "DEMANDED" {
                    (0x134C_A13E, "MAKE_DEMAND")
                } else {
                    (0x84E9_DC8A, "MAKE_DEAL")
                };
                hooks.authorize_diplomacy(
                    actor,
                    "diplomacy_request",
                    target as i64,
                    stmt_hash,
                    None,
                    false,
                )?;
                let peace_s = if peace { "true" } else { "false" };
                let sid_res = (|| {
                    let blob = read_blob(&t.execute(
                        &format!(
                            r#"{ser}
assert(Game.GetLocalPlayer()=={target} and Players[{target}]:IsHuman() and not Players[{actor}]:IsHuman())
local rel=Players[{actor}]:GetDiplomacy();assert(Players[{actor}]:IsTurnActive() and rel:HasMet({target}))
assert(rel:IsAtWarWith({target})=={peace_s})
if {peace_s} then assert(rel:CanMakePeaceWith({target})) end
assert(DiplomacyManager.FindOpenSessionID({actor},{target})==nil and not DealManager.HasPendingDeal({actor},{target}))
assert(DiplomacyManager.RequestSession({actor},{target},"{stmt_name}"),"Trade session request failed")
print("CIVAI_JSON|"..CivAIEncode({{id=assert(DiplomacyManager.FindOpenSessionID({actor},{target}))}}))"#
                        ),
                        "InGame",
                    )?)?;
                    if !hooks.status()?.get("grant").map(|v| v.is_null()).unwrap_or(true) {
                        return Err("Trade session grant not consumed".to_string());
                    }
                    req_i32(blob.get("id"), "session_id")
                })();
                let _ = hooks.clear_grant();
                let sid = sid_res?;
                let out = hooks.publish_human_deal_draft(
                    t, actor, sid, turn, op_int, None, item_count,
                )?;
                return Ok(json!({"output": out}));
            }
            hooks.authorize_deal_draft(actor, target, op_int, parent_ticket, turn, destination)?;
            let res = t.execute(
                &format!(
                    r#"assert(DealManager.SendWorkingDeal(DealProposalAction.{op_name},{actor},{target})==1,"Draft send rejected");print("EXTERNAL_DEAL_DRAFT_RETURNED")"#
                ),
                "InGame",
            );
            let _ = hooks.clear_grant();
            Ok(json!({"output": res?}))
        }

        "congress_submit" => {
            let actor = req_i32(params.get("player"), "player")?;
            let human = req_i64(params.get("human"), "human")?;
            let turn = req_i32(params.get("turn"), "turn")?;
            let segment = req_i64(params.get("segment"), "segment")?;
            let gid = req_str(params.get("game_id"), "game_id")?;
            let action = params
                .get("action")
                .ok_or_else(|| "Missing congress action".to_string())?;
            let guard = format!(
                r#"{}
local actorID={actor};local player=assert(Players[actorID])
assert(player:IsAlive() and player:IsMajor() and not player:IsHuman() and not player:IsTurnActive(),"Expected living nonhuman Congress participant")
assert(Game.GetCurrentGameTurn()=={turn},"Congress turn changed")
local wc=assert(Game.GetWorldCongress());assert(wc:IsInSession() and Game.GetCurrentTurnSegment()=={segment},"Voting phase closed")
"#,
                guard_lua(gid, human)?
            );
            let lua = format!("{guard}{}", player_setup_lua(action, actor as i64)?);
            hooks.authorize_congress(t, actor, turn, action)?;
            let res = t.execute(
                &format!(
                    "{lua}local canStart = (UI.CanStartPlayerOperation(actorID,operation,params,true)==true);print('CONGRESS_STANDARD_UI_CAN_START|'..tostring(canStart));UI.RequestPlayerOperation(actorID,operation,params);print('CONGRESS_REQUEST_RETURNED')"
                ),
                "InGame",
            );
            let _ = hooks.clear_grant();
            Ok(json!({"lines": res?}))
        }

        other => Err(format!("Forbidden diplo/congress subop: {other:?}")),
    }
}

fn canonical_json_str(v: &Value) -> Result<String, String> {
    match v {
        Value::Object(_) => {
            let bytes = canonical_manifest_bytes(v)?;
            String::from_utf8(bytes).map_err(|e| format!("utf8: {e}"))
        }
        Value::Array(arr) => {
            let mut parts = Vec::with_capacity(arr.len());
            for item in arr {
                parts.push(canonical_json_str(item)?);
            }
            Ok(format!("[{}]", parts.join(",")))
        }
        _ => serde_json::to_string(v).map_err(|e| format!("json: {e}")),
    }
}

pub fn execute_test_human_op(
    t: &mut dyn TunerExec,
    op: &str,
    params: &Value,
) -> Result<Value, String> {
    let gid = req_str(params.get("game_id"), "game_id")?;
    if !gid.starts_with("CivAI_") {
        return Err("test.human_op requires an explicit CivAI_ test save game_id".to_string());
    }
    let human = req_i64(params.get("human"), "human")?;
    let turn = req_i64(params.get("turn"), "turn")?;
    let guard = format!(
        "assert(Game:GetProperty(\"CIVAI_TEST_ID\")=={});assert(Game.GetLocalPlayer()=={human});assert(Players[{human}]:IsHuman());assert(not GameConfiguration.IsAnyMultiplayer());",
        lua_string(gid)
    );

    match op {
        "advance_human_turn" => {
            let lines = t.execute(
                &format!(
                    r#"{guard}if Game.GetCurrentGameTurn()~={turn} then print("TEST_HUMAN_UI_TURN_LAG|"..tostring(Game.GetCurrentGameTurn())); return end;if Players[{human}]:IsTurnActive() then UI.RequestAction(ActionTypes.ACTION_ENDTURN,{{REASON="UserForced"}}); print("TEST_HUMAN_ENDTURN") else print("TEST_HUMAN_ALREADY_ENDED") end"#
                ),
                "InGame",
            )?;
            Ok(json!({"lines": lines}))
        }
        "submit_commemoration" => {
            let lines = t.execute(
                &format!(
                    r#"{guard}
if Game.GetCurrentGameTurn()~={turn} or not Players[{human}]:IsTurnActive() then print("TEST_HUMAN_COMMEMORATE_NONE"); return end
local era = Game.GetEras and Game.GetEras() or nil
local allowed = era and era:GetPlayerNumAllowedCommemorations({human}) or 0
if type(allowed)~='number' or allowed<=0 then print("TEST_HUMAN_COMMEMORATE_NONE"); return end
local picked = {{}}
for _, c in ipairs(era:GetPlayerCommemorateChoices({human}) or {{}}) do
  if #picked >= allowed then break end
  local p = {{[PlayerOperations.PARAM_COMMEMORATION_TYPE]=c}}
  if (UI.CanStartPlayerOperation({human}, PlayerOperations.COMMEMORATE, p, true)==true) then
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
end"#
                ),
                "InGame",
            )?;
            Ok(json!({"lines": lines}))
        }
        "submit_ballot" => {
            let seg_check = match params.get("segment").and_then(|v| v.as_i64()) {
                Some(seg) if seg >= 0 => format!(" or Game.GetCurrentTurnSegment()~={seg}"),
                _ => String::new(),
            };
            let lines = t.execute(
                &format!(
                    r#"{guard}
local wc=Game.GetWorldCongress()
if not wc or not wc:IsInSession(){seg_check} then print("TEST_HUMAN_BALLOT_NOT_IN_SESSION"); return end
if not Players[{human}]:IsTurnActive() then print("TEST_HUMAN_BALLOT_NOT_ACTIVE"); return end
UI.RequestPlayerOperation({human},PlayerOperations.WORLD_CONGRESS_SUBMIT_TURN,{{}})
UI.RequestAction(ActionTypes.ACTION_ENDTURN,{{REASON="UserForced"}})
print("TEST_HUMAN_BALLOT_SUBMITTED")"#
                ),
                "InGame",
            )?;
            Ok(json!({"lines": lines}))
        }
        "close_human_session" => {
            let sid = req_i64(params.get("session_id"), "session_id")?;
            if params.get("is_deal").and_then(|v| v.as_bool()).unwrap_or(false) {
                t.execute(
                    &format!(r#"{guard}OnRefuseDeal(true);print("CIVAI_TEST_HUMAN_REFUSED_DEAL")"#),
                    "DiplomacyDealView",
                )?;
            } else {
                t.execute(
                    &format!(
                        r#"{guard}if DiplomacyManager.IsSessionIDOpen({sid}) then pcall(DiplomacyManager.AddResponse,{sid},{human},"POSITIVE"); pcall(DiplomacyManager.AddResponse,{sid},{human},"NEGATIVE"); pcall(DiplomacyManager.CloseSession,{sid}) end; if type(ExitConversationMode)=="function" then pcall(ExitConversationMode,true) end; if type(Close)=="function" and (not ContextPtr:IsHidden()) then pcall(Close) end"#
                    ),
                    "DiplomacyActionView",
                )?;
            }
            Ok(json!({"ok": true}))
        }
        "close_human_popup" => {
            let ctx = req_str(params.get("context"), "context")?;
            if !matches!(
                ctx,
                "NaturalWonderPopup"
                    | "BoostUnlockedPopup"
                    | "TechCivicCompletedPopup"
                    | "WonderBuiltPopup"
                    | "EraCompletePopup"
                    | "EraReviewPopup"
                    | "NaturalDisasterPopup"
                    | "ProjectBuiltPopup"
                    | "AdvisorPopup"
                    | "WorldCongressIntro"
                    | "EventPopup"
                    | "WorldCrisisPopup"
                    | "RockBandMoviePopup"
                    | "RockBandPopup"
                    | "GreatWorkShowcase"
                    | "GlobalResourcePopup"
            ) {
                return Err("Unsupported popup context".to_string());
            }
            let lines = t.execute(
                &format!(
                    r#"{guard}if type(OnClose)=="function" then OnClose() elseif type(Close)=="function" then Close() else UIManager:DequeuePopup(ContextPtr) end"#
                ),
                ctx,
            )?;
            Ok(json!({"lines": lines}))
        }
        "continue_after_victory" => {
            let lines = t.execute(
                &format!(
                    r#"{guard}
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
end"#
                ),
                "EndGameMenu",
            )?;
            Ok(json!({"lines": lines}))
        }
        "save_checkpoint" => {
            let name = req_str(params.get("name"), "name")?;
            if !name.starts_with("CivAI_") || name.contains('/') || name.contains('\\') {
                return Err("Checkpoint name must start with CivAI_".to_string());
            }
            let home = std::env::var("USERPROFILE").unwrap_or_default();
            let save_path = PathBuf::from(home)
                .join("Documents")
                .join("My Games")
                .join("Sid Meier's Civilization VI")
                .join("Saves")
                .join("Single")
                .join(format!("{name}.Civ6Save"));
            if save_path.exists() {
                return Err("Checkpoint already exists; refusing overwrite".to_string());
            }
            t.execute(
                &format!(
                    r#"{guard}Network.SaveGame({{Name={},Location=SaveLocations.LOCAL_STORAGE,Type=SaveTypes.SINGLE_PLAYER,FileType=SaveFileTypes.GAME_STATE}});print("CHECKPOINT_REQUEST_RETURNED")"#,
                    lua_string(name)
                ),
                "InGame",
            )?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !save_path.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(200));
            }
            if !save_path.exists() {
                return Err("Save request returned without file".to_string());
            }
            let bytes = std::fs::metadata(&save_path).map(|m| m.len()).unwrap_or(0);
            Ok(json!({
                "name": name,
                "path": save_path.to_string_lossy(),
                "bytes": bytes,
            }))
        }
        other => Err(format!("Unknown test.human_op: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_param_lua_supports_wmd_type() {
        let lua_expr = unit_param_lua(&json!({
            "key": "PARAM_WMD_TYPE",
            "value": "WMD_THERMONUCLEAR_DEVICE"
        }))
        .unwrap();
        assert_eq!(
            lua_expr,
            r#"assert(GameInfo.WMDs["WMD_THERMONUCLEAR_DEVICE"]).Index"#
        );
    }

    #[test]
    fn unit_and_city_params_encode_promotions_directives_and_formations() {
        assert_eq!(
            unit_param_lua(&json!({
                "key": "PARAM_PROMOTION_TYPE",
                "value": "PROMOTION_BATTLECRY"
            }))
            .unwrap(),
            r#"assert(GameInfo.UnitPromotions["PROMOTION_BATTLECRY"]).Index"#
        );
        assert_eq!(
            city_cmd_param_lua(&json!({
                "key": "PARAM_FLAGS",
                "value": "KEEP"
            }))
            .unwrap(),
            r#"assert(CityDestroyDirectives["KEEP"])"#
        );
        assert_eq!(
            city_cmd_param_lua(&json!({
                "key": "PARAM_MILITARY_FORMATION_TYPE",
                "value": "CORPS_MILITARY_FORMATION"
            }))
            .unwrap(),
            r#"assert(MilitaryFormationTypes["CORPS_MILITARY_FORMATION"])"#
        );
    }

    #[test]
    fn deal_draft_uses_real_civ6_hashes_and_rejects_unknown_type() {
        use std::collections::BTreeMap;
        struct MockTuner {
            calls: Vec<String>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for MockTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                code: &str,
                _context: &str,
                _timeout: Option<Duration>,
            ) -> Result<Vec<String>, String> {
                self.calls.push(code.to_string());
                Ok(vec![r#"CIVAI_JSON|[]"#.to_string()])
            }
        }
        struct DummyHooks(HashMap<u32, String>);
        impl NativeHooksApi for DummyHooks {
            fn world_congress(&self) -> bool { false }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.0 }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(0) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> { Ok(()) }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn close(&mut self) {}
        }
        let mut t = MockTuner { calls: vec![], st: BTreeMap::new() };
        let mut h = DummyHooks(HashMap::new());
        let params = json!({
            "actor": 2, "target": 1, "human": 0, "operation": "PROPOSED", "operation_int": 2, "turn": 42,
            "terms": [
                {"type": -1950382900, "subtype": -242352742, "from": 1, "amount": 0, "duration": 20, "value_type": -1},
                {"type": -1950382900, "subtype": 1764885355, "from": 2, "amount": 0, "duration": 20, "value_type": 0},
                {"type": -1992090236, "subtype": 0, "from": 2, "amount": 5, "duration": 0, "value_type": -1},
                {"type": 99290615, "subtype": 0, "from": 2, "amount": 10, "duration": 0, "value_type": -1}
            ]
        });
        execute_diplo_or_congress(&mut t, &mut h, "deal_build_and_send_draft_v2", &params).unwrap();
        let lua = &t.calls[0];
        assert!(lua.contains("DealItemTypes.AGREEMENTS,1"));
        assert!(lua.contains("item:SetSubType(-242352742)"));
        assert!(lua.contains("item:SetSubType(1764885355)"));
        assert!(lua.contains("item:SetLocked(true)"));
        assert!(lua.contains("DealItemTypes.FAVOR,2"));
        assert!(lua.contains("DealItemTypes.GOLD,2"));

        let bad = json!({
            "actor": 2, "target": 1, "human": 0, "operation": "PROPOSED", "operation_int": 2, "turn": 42,
            "terms": [{"type": -859786557, "subtype": 0, "from": 2, "amount": 0, "duration": 20, "value_type": -1}]
        });
        assert!(execute_diplo_or_congress(&mut t, &mut h, "deal_build_and_send_draft_v2", &bad).is_err());

        // Peace treaty occupation clauses: CEDE (subtype=1, from=former=3) & RETURN (subtype=0, from=holder=4) both look up former=3
        t.calls.clear();
        let peace_cede = json!({
            "actor": 3, "target": 4, "human": 0, "operation": "PROPOSED", "operation_int": 2, "turn": 72, "peace": true,
            "terms": [
                {"type": -746262857, "subtype": 1, "from": 3, "amount": 0, "duration": 0, "value_type": 65536, "occupation_default": true},
                {"type": -746262857, "subtype": 0, "from": 4, "amount": 0, "duration": 0, "value_type": 131073, "occupation_default": true}
            ]
        });
        execute_diplo_or_congress(&mut t, &mut h, "deal_build_and_send_draft_v2", &peace_cede).unwrap();
        assert!(t.calls[0].contains("FindItemByValueType(DealItemTypes.CITIES,1,65536,3)"));
        assert!(t.calls[0].contains("FindItemByValueType(DealItemTypes.CITIES,1,131073,3)"));
        assert!(t.calls[0].contains("draft:RemoveItemByID(cityItem:GetID())"));
    }

    #[test]
    fn submit_ballot_uses_world_congress_submit_turn_without_requiring_segment() {
        use std::collections::BTreeMap;
        struct MockTuner {
            calls: Vec<String>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for MockTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, code: &str, _: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                self.calls.push(code.to_string());
                Ok(vec!["TEST_HUMAN_BALLOT_SUBMITTED".to_string()])
            }
        }
        let mut t = MockTuner { calls: vec![], st: BTreeMap::new() };
        let res = execute_test_human_op(&mut t, "submit_ballot", &json!({"game_id": "CivAI_wc", "human": 0, "turn": 54})).unwrap();
        assert_eq!(res["lines"], json!(["TEST_HUMAN_BALLOT_SUBMITTED"]));
        assert!(t.calls[0].contains("WORLD_CONGRESS_SUBMIT_TURN"));
        assert!(t.calls[0].contains("ACTION_ENDTURN"));
    }

    #[test]
    fn continue_after_victory_requires_civai_prefix_and_targets_endgame_menu() {
        use std::collections::BTreeMap;
        struct MockTuner {
            calls: Vec<(String, String)>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for MockTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                code: &str,
                context: &str,
                _timeout: Option<Duration>,
            ) -> Result<Vec<String>, String> {
                self.calls.push((context.to_string(), code.to_string()));
                Ok(vec!["TEST_HUMAN_ONE_MORE_TURN".to_string()])
            }
        }
        let mut t = MockTuner {
            calls: vec![],
            st: BTreeMap::new(),
        };
        let err = execute_test_human_op(
            &mut t,
            "continue_after_victory",
            &json!({"game_id": "normal_save", "human": 0, "turn": 150}),
        )
        .unwrap_err();
        assert!(err.contains("CivAI_"));

        let ok = execute_test_human_op(
            &mut t,
            "continue_after_victory",
            &json!({"game_id": "CivAI_test_omt", "human": 0, "turn": 150}),
        )
        .unwrap();
        assert_eq!(ok["lines"], json!(["TEST_HUMAN_ONE_MORE_TURN"]));
        assert_eq!(t.calls.len(), 1);
        assert_eq!(t.calls[0].0, "EndGameMenu");
        assert!(t.calls[0].1.contains("OnBack()"));
    }

    #[test]
    fn inspect_request_with_empty_parameters_has_no_double_semicolon() {
        use std::collections::BTreeMap;
        struct MockTuner {
            calls: Vec<(String, String)>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for MockTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                code: &str,
                context: &str,
                _timeout: Option<Duration>,
            ) -> Result<Vec<String>, String> {
                self.calls.push((context.to_string(), code.to_string()));
                Ok(vec![r#"CIVAI_JSON|{"can_start":true}"#.to_string()])
            }
        }
        let mut t = MockTuner {
            calls: vec![],
            st: BTreeMap::new(),
        };
        let meta = json!({"game_id": "CivAI_t", "turn": 1, "player_id": 1, "human_player_id": 0});
        for action in [
            json!({"kind": "unit_operation", "unit_id": 10, "operation": "UNITOPERATION_FOUND_CITY", "parameters": []}),
            json!({"kind": "unit_command", "unit_id": 10, "operation": "UNITCOMMAND_WAKE", "parameters": []}),
            json!({"kind": "city_command", "city_id": 20, "operation": "DESTROY", "parameters": []}),
        ] {
            let res = inspect_request(&mut t, &action, &meta).unwrap();
            assert_eq!(res["can_start"], json!(true));
        }
        assert_eq!(t.calls.len(), 3);
        for (_, lua) in &t.calls {
            assert!(!lua.contains(";;"), "Lua 5.1 syntax error (;;) in:\n{lua}");
        }
    }

    #[test]
    fn settle_window_is_measured_from_the_last_sensitive_dispatch() {
        assert_eq!(remaining_settle(Duration::ZERO), Duration::from_millis(80));
        assert_eq!(remaining_settle(Duration::from_millis(50)), Duration::from_millis(30));
        assert_eq!(remaining_settle(Duration::from_millis(125)), Duration::ZERO);
    }

    #[test]
    fn fast_chunk_dispatches_wave_in_one_ingame_call_with_one_shot_grants() {
        use std::collections::BTreeMap;
        struct BatchTuner {
            calls: Vec<(String, String)>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for BatchTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, code: &str, ctx: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                self.calls.push((ctx.to_string(), code.to_string()));
                // Echo the per-item markers like the engine would, each followed by its request receipt.
                let mut out = Vec::new();
                for line in code.lines() {
                    if let Some(rest) = line.strip_prefix("print(\"CIVAI_BATCH_ITEM|") {
                        out.push(format!("CIVAI_BATCH_ITEM|{}", rest.trim_end_matches("\")")));
                        out.push("REQUEST_RETURNED".to_string());
                    }
                }
                Ok(out)
            }
        }
        struct BatchHooks { m: HashMap<u32, String>, batches: Vec<usize>, singles: usize, left: u64 }
        impl NativeHooksApi for BatchHooks {
            fn world_congress(&self) -> bool { false }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.m }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> { Ok(json!({"grant": null, "grants_left": self.left})) }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { self.singles += 1; Ok(0) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, a: &[Value]) -> Result<(), String> { self.batches.push(a.len()); Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> { Ok(()) }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn close(&mut self) {}
        }
        let meta = json!({"game_id": "CivAI_batch", "turn": 120, "player_id": 2, "human_player_id": 0});
        let mv = |uid: i64| FastItem {
            index: uid as usize,
            action_id: format!("w1-{uid}"),
            action: json!({"kind": "unit_operation", "unit_id": uid, "operation": "UNITOPERATION_MOVE_TO",
                           "parameters": [{"key": "PARAM_X", "value": 3}, {"key": "PARAM_Y", "value": 4}]}),
            preflight: json!({"blocked": false}),
        };
        let mut t = BatchTuner { calls: vec![], st: BTreeMap::new() };
        let mut h = BatchHooks { m: HashMap::new(), batches: vec![], singles: 0, left: 0 };
        let mut chunk = vec![mv(0), mv(1), mv(2)];
        let mut results = Vec::new();
        flush_fast_chunk(&mut t, &mut h, &meta, 2, &mut chunk, &mut results).unwrap();
        assert!(chunk.is_empty());
        assert_eq!(h.batches, vec![3]);
        assert_eq!(h.singles, 0);
        let ingame: Vec<_> = t.calls.iter().filter(|(c, _)| c == "InGame").collect();
        assert_eq!(ingame.len(), 1, "one engine call for the whole chunk");
        assert_eq!(ingame[0].1.matches("UnitManager.CanStartOperation").count(), 3, "each request keeps its legality assert");
        let guard_calls: Vec<_> = t.calls.iter().filter(|(_, c)| c.contains("CIVAI_GUARD(")).collect();
        assert_eq!(guard_calls.len(), 1);
        assert_eq!(guard_calls[0].1.matches("CIVAI_GUARD(\"CivAI_batch\"").count(), 3);
        assert_eq!(results.len(), 3);
        for (k, r) in results.iter().enumerate() {
            assert_eq!(r["index"], json!(k));
            assert_eq!(r["output"], json!(["REQUEST_RETURNED"]));
        }
        // An unconsumed grant means a request silently did nothing: fail fast.
        let mut h2 = BatchHooks { m: HashMap::new(), batches: vec![], singles: 0, left: 1 };
        let mut chunk2 = vec![mv(5), mv(6)];
        let err = flush_fast_chunk(&mut t, &mut h2, &meta, 2, &mut chunk2, &mut Vec::new()).unwrap_err();
        assert!(err.contains("not all consumed"), "{err}");
        assert!(is_fast_batch_action(&json!({"kind": "production", "city_id": 1})));
        assert!(!is_fast_batch_action(&json!({"kind": "unit_command", "operation": "UNITCOMMAND_ACTIVATE_GREAT_PERSON"})));
        assert!(!is_fast_batch_action(&json!({"kind": "set_policies"})));
    }

    #[test]
    fn flush_fast_chunk_soft_skips_mid_batch_rule_rejection_without_aborting_later_items() {
        use std::collections::BTreeMap;
        struct SkipTuner {
            st: BTreeMap<i32, String>,
            calls: Vec<(String, String)>,
        }
        impl TunerExec for SkipTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, code: &str, ctx: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                self.calls.push((ctx.to_string(), code.to_string()));
                if ctx == "InGame" {
                    return Ok(vec![
                        "CIVAI_BATCH_ITEM|0".to_string(),
                        "UNIT_REQUEST_RETURNED|UNITOPERATION_MOVE_TO|10".to_string(),
                        "CIVAI_BATCH_ITEM|1".to_string(),
                        "UNIT_REQUEST_RETURNED|UNITOPERATION_MOVE_TO|11".to_string(),
                        "CIVAI_BATCH_ITEM|2".to_string(),
                        "CIVAI_BATCH_SKIP|RULE_REJECTED".to_string(),
                        "CIVAI_BATCH_ITEM|3".to_string(),
                        "UNIT_REQUEST_RETURNED|UNITOPERATION_MOVE_TO|13".to_string(),
                    ]);
                }
                Ok(vec![])
            }
        }
        struct SkipHooks {
            m: HashMap<u32, String>,
            left: u64,
            cleared: usize,
        }
        impl NativeHooksApi for SkipHooks {
            fn world_congress(&self) -> bool { false }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.m }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> { Ok(json!({"grant": null, "grants_left": self.left})) }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(1) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> { self.cleared += 1; Ok(()) }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn close(&mut self) {}
        }
        let meta = json!({"game_id": "CivAI_maori", "turn": 19, "player_id": 5, "human_player_id": 0});
        let mk = |idx: usize, uid: i64| FastItem {
            index: idx,
            action_id: format!("m-{idx}"),
            action: json!({"kind": "unit_operation", "unit_id": uid, "operation": "UNITOPERATION_MOVE_TO",
                           "parameters": [{"key": "PARAM_X", "value": idx as i64 + 1}, {"key": "PARAM_Y", "value": 8}]}),
            preflight: json!({"source": "UnitManager.CanStartOperation", "blocked": false}),
        };
        let mut t = SkipTuner { st: BTreeMap::new(), calls: vec![] };
        let mut h = SkipHooks { m: HashMap::new(), left: 1, cleared: 0 };
        let mut chunk = vec![mk(0, 10), mk(1, 11), mk(2, 12), mk(3, 13)];
        let mut results = Vec::new();
        let any = flush_fast_chunk(&mut t, &mut h, &meta, 5, &mut chunk, &mut results).unwrap();
        assert!(any);
        assert_eq!(h.cleared, 1);
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["dispatched"], json!(true));
        assert_eq!(results[1]["dispatched"], json!(true));
        assert_eq!(results[2]["dispatched"], json!(false));
        assert_eq!(results[2]["preflight"]["code"], json!("MID_BATCH_RULE_REJECTED"));
        assert_eq!(results[2]["preflight"]["mid_batch_skipped"], json!(true));
        assert_eq!(results[3]["dispatched"], json!(true));
        let ig = t.calls.iter().find(|(c, _)| c == "InGame").unwrap();
        assert!(ig.1.contains("CIVAI_BATCH_SKIP|RULE_REJECTED"));
        assert!(!ig.1.contains("Unit request rejected by game rules"));

        // Grant mismatch (e.g. 2 grants left when only 1 item skipped) must still fail closed.
        let mut h_bad = SkipHooks { m: HashMap::new(), left: 2, cleared: 0 };
        let mut chunk_bad = vec![mk(0, 10), mk(1, 11), mk(2, 12), mk(3, 13)];
        let err = flush_fast_chunk(&mut t, &mut h_bad, &meta, 5, &mut chunk_bad, &mut Vec::new()).unwrap_err();
        assert!(err.contains("not all consumed"), "{err}");
    }

    #[test]
    fn inspect_wave_actions_splits_when_earlier_dest_blocks_later_intermediate_path() {
        use std::collections::BTreeMap;
        struct PathTuner {
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for PathTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, _code: &str, _ctx: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                Ok(vec![
                    r#"CIVAI_JSON|{"0":{"path_length":2,"can_start":true,"dest_plot":1025,"path_plots":[1024,1025]},"1":{"path_length":3,"can_start":true,"dest_plot":1026,"path_plots":[1020,1025,1026]},"2":{"path_length":2,"can_start":true,"dest_plot":2000,"path_plots":[1999,2000]}}"#.to_string()
                ])
            }
        }
        let mut t = PathTuner { st: BTreeMap::new() };
        let meta = json!({"game_id": "CivAI_path", "turn": 19, "player_id": 5, "human_player_id": 0, "occupied_unit_xys": []});
        let actions = vec![
            json!({"kind": "unit_operation", "unit_id": 10, "operation": "UNITOPERATION_MOVE_TO",
                   "parameters": [{"key": "PARAM_X", "value": 5}, {"key": "PARAM_Y", "value": 5}]}),
            json!({"kind": "unit_operation", "unit_id": 11, "operation": "UNITOPERATION_MOVE_TO",
                   "parameters": [{"key": "PARAM_X", "value": 6}, {"key": "PARAM_Y", "value": 5}]}),
            json!({"kind": "unit_operation", "unit_id": 12, "operation": "UNITOPERATION_MOVE_TO",
                   "parameters": [{"key": "PARAM_X", "value": 20}, {"key": "PARAM_Y", "value": 20}]}),
        ];
        let out = inspect_wave_actions(&mut t, &actions, &meta).unwrap();
        assert!(out.contains_key(&0), "first move is batched");
        assert!(!out.contains_key(&1), "second move whose intermediate path crosses first move's dest plot must split out");
        assert!(!out.contains_key(&2), "later moves after split await live inspect");
    }

    #[test]
    fn normalize_unit_action_maps_all_eight_legacy_unit_commands() {
        let pairs = [
            ("UNITOPERATION_PROJECT_PRODUCTION", "UNITCOMMAND_PROJECT_PRODUCTION"),
            ("UNITOPERATION_WONDER_PRODUCTION", "UNITCOMMAND_WONDER_PRODUCTION"),
            ("UNITOPERATION_DISTRICT_PRODUCTION", "UNITCOMMAND_DISTRICT_PRODUCTION"),
            ("UNITOPERATION_BUILDING_PRODUCTION", "UNITCOMMAND_BUILDING_PRODUCTION"),
            ("UNITOPERATION_CONDEMN_HERETIC", "UNITCOMMAND_CONDEMN_HERETIC"),
            ("UNITOPERATION_PLUNDER_TRADE_ROUTE", "UNITCOMMAND_PLUNDER_TRADE_ROUTE"),
            ("UNITOPERATION_AIRLIFT", "UNITCOMMAND_AIRLIFT"),
            ("UNITOPERATION_PARADROP", "UNITCOMMAND_PARADROP"),
        ];
        for (legacy, canonical) in pairs {
            assert_eq!(
                normalize_unit_action("unit_operation", legacy),
                ("unit_command", canonical)
            );
            assert_eq!(
                normalize_unit_action("unit_command", legacy),
                ("unit_command", canonical)
            );
            assert_eq!(
                normalize_unit_action("unit_operation", canonical),
                ("unit_command", canonical)
            );
            assert_eq!(
                normalize_unit_action("unit_command", canonical),
                ("unit_command", canonical)
            );
        }
        assert_eq!(
            normalize_unit_action("unit_operation", "UNITOPERATION_MOVE_TO"),
            ("unit_operation", "UNITOPERATION_MOVE_TO")
        );
        assert_eq!(
            normalize_unit_action("player_operation", "WORLD_CONGRESS_RESOLUTION_VOTE"),
            ("player_operation", "WORLD_CONGRESS_RESOLUTION_VOTE")
        );
    }

    #[test]
    fn legacy_unit_command_aliases_emit_unit_command_lua_and_inspect() {
        use std::collections::BTreeMap;
        struct MockTuner {
            calls: Vec<(String, String)>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for MockTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, code: &str, ctx: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                self.calls.push((ctx.to_string(), code.to_string()));
                Ok(vec![r#"CIVAI_JSON|{"can_start":true}"#.to_string()])
            }
        }
        let proj = json!({
            "kind": "unit_operation",
            "unit_id": 42,
            "operation": "UNITOPERATION_PROJECT_PRODUCTION",
            "parameters": []
        });
        let airlift = json!({
            "kind": "unit_operation",
            "unit_id": 43,
            "operation": "UNITOPERATION_AIRLIFT",
            "parameters": [{"key": "PARAM_X", "value": 10}, {"key": "PARAM_Y", "value": 20}]
        });
        for (act, expected_cmd) in [
            (&proj, "UNITCOMMAND_PROJECT_PRODUCTION"),
            (&airlift, "UNITCOMMAND_AIRLIFT"),
        ] {
            let strict = ui_action_lua(act, 2, 0).unwrap();
            let soft = ui_action_lua_soft(act, 2, 0).unwrap();
            for lua in [&strict, &soft] {
                assert!(lua.contains(&format!("GameInfo.UnitCommands[\"{expected_cmd}\"]")), "{lua}");
                assert!(lua.contains("UnitManager.CanStartCommand"), "{lua}");
                assert!(lua.contains("UnitManager.RequestCommand"), "{lua}");
                assert!(!lua.contains("UnitManager.RequestOperation"), "{lua}");
                assert!(!lua.contains("GameInfo.UnitOperations"), "{lua}");
            }
        }
        assert!(ui_action_lua(&airlift, 2, 0).unwrap().contains("UnitCommandTypes[\"PARAM_X\"]"));

        let mut t = MockTuner { calls: vec![], st: BTreeMap::new() };
        let meta = json!({"game_id": "CivAI_cmd", "turn": 50, "player_id": 2, "human_player_id": 0});
        let res = inspect_request(&mut t, &proj, &meta).unwrap();
        assert_eq!(res["source"], json!("UnitManager.CanStartCommand"));
        assert_eq!(res["can_start"], json!(true));
        assert!(t.calls[0].1.contains(r#"GameInfo.UnitCommands["UNITCOMMAND_PROJECT_PRODUCTION"]"#));
    }

    #[test]
    fn espionage_target_ops_cover_all_14_spy_ops_and_bypass_preflight_and_fast_batch() {
        use std::collections::BTreeMap;
        struct NeverCalledTuner(BTreeMap<i32, String>);
        impl TunerExec for NeverCalledTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.0 }
            fn execute_with_timeout(&mut self, _: &str, _: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                panic!("Tuner must not be called for espionage target op inspect_request");
            }
        }
        let expected_ops = [
            "UNITOPERATION_SPY_BREACH_DAM",
            "UNITOPERATION_SPY_COUNTERSPY",
            "UNITOPERATION_SPY_DISRUPT_ROCKETRY",
            "UNITOPERATION_SPY_FABRICATE_SCANDAL",
            "UNITOPERATION_SPY_FOMENT_UNREST",
            "UNITOPERATION_SPY_GAIN_SOURCES",
            "UNITOPERATION_SPY_GREAT_WORK_HEIST",
            "UNITOPERATION_SPY_LISTENING_POST",
            "UNITOPERATION_SPY_NEUTRALIZE_GOVERNOR",
            "UNITOPERATION_SPY_RECRUIT_PARTISANS",
            "UNITOPERATION_SPY_SABOTAGE_PRODUCTION",
            "UNITOPERATION_SPY_SIPHON_FUNDS",
            "UNITOPERATION_SPY_STEAL_TECH_BOOST",
            "UNITOPERATION_SPY_TRAVEL_NEW_CITY",
        ];
        assert_eq!(ESPIONAGE_TARGET_OPS.len(), expected_ops.len());
        let mut t = NeverCalledTuner(BTreeMap::new());
        let meta = json!({"game_id": "CivAI_spy", "turn": 80, "player_id": 1, "human_player_id": 0});
        for op in expected_ops {
            assert!(ESPIONAGE_TARGET_OPS.contains(&op), "missing {op}");
            let act = json!({
                "kind": "unit_operation",
                "unit_id": 99,
                "operation": op,
                "parameters": [{"key": "PARAM_X", "value": 12}, {"key": "PARAM_Y", "value": 8}]
            });
            assert!(!is_fast_batch_action(&act), "{op} must not enter fast batch");
            assert_eq!(inspect_request(&mut t, &act, &meta).unwrap(), Value::Null);
            let lua = ui_action_lua(&act, 1, 0).unwrap();
            assert!(lua.contains("UnitManager.RequestOperation"), "{lua}");
            assert!(!lua.contains("UnitManager.CanStartOperation"), "{op} must skip nil-targetPlot CanStartOperation: {lua}");
        }
    }

    #[test]
    fn param_improvement_type_uses_hash_not_index() {
        let lua_expr = unit_param_lua(&json!({
            "key": "PARAM_IMPROVEMENT_TYPE",
            "value": "IMPROVEMENT_MINE"
        }))
        .unwrap();
        assert_eq!(
            lua_expr,
            r#"assert(GameInfo.Improvements["IMPROVEMENT_MINE"]).Hash"#
        );
    }

    #[test]
    fn congress_submit_guard_supports_observer_mode_without_human_turn_active() {
        use std::collections::BTreeMap;
        struct CongressTuner {
            calls: Vec<(String, String)>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for CongressTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, code: &str, ctx: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                self.calls.push((ctx.to_string(), code.to_string()));
                Ok(vec!["CONGRESS_REQUEST_RETURNED".to_string()])
            }
        }
        struct CongressHooks {
            m: HashMap<u32, String>,
            authorized: usize,
            cleared: usize,
        }
        impl NativeHooksApi for CongressHooks {
            fn world_congress(&self) -> bool { true }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.m }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(0) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> { self.cleared += 1; Ok(()) }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> {
                self.authorized += 1;
                Ok(())
            }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({})) }
            fn close(&mut self) {}
        }
        let mut t = CongressTuner { calls: vec![], st: BTreeMap::new() };
        let mut h = CongressHooks { m: HashMap::new(), authorized: 0, cleared: 0 };
        let params = json!({
            "game_id": "CivAI_obs_wc",
            "human": 1000,
            "player": 1,
            "turn": 51,
            "segment": -1255512453,
            "action": {
                "kind": "player_operation",
                "operation": "WORLD_CONGRESS_RESOLUTION_VOTE",
                "parameters": [
                    {"key": "PARAM_RESOLUTION_TYPE", "value": 100},
                    {"key": "PARAM_RESOLUTION_OPTION", "value": 1},
                    {"key": "PARAM_RESOLUTION_SELECTION", "value": 0},
                    {"key": "PARAM_WORLD_CONGRESS_VOTES", "value": 2}
                ]
            }
        });
        let res = execute_diplo_or_congress(&mut t, &mut h, "congress_submit", &params).unwrap();
        assert_eq!(h.authorized, 1);
        assert_eq!(h.cleared, 1);
        assert_eq!(res["lines"], json!(["CONGRESS_REQUEST_RETURNED"]));
        let lua = &t.calls[0].1;
        assert!(lua.contains("Game.GetCurrentGameTurn()==51"), "{lua}");
        assert!(lua.contains("wc:IsInSession() and Game.GetCurrentTurnSegment()==-1255512453"), "{lua}");
        assert!(!lua.contains("Players[1000]:IsTurnActive()"), "must not require human IsTurnActive in Observer Mode: {lua}");
        assert!(lua.contains("UI.RequestPlayerOperation(actorID,operation,params)"), "{lua}");
    }

    #[test]
    fn city_purchase_guards_wonders_internal_and_non_purchasable_units() {
        let building_buy = json!({
            "kind": "city_command",
            "city_id": 131073,
            "operation": "PURCHASE",
            "parameters": [
                {"key": "PARAM_BUILDING_TYPE", "value": "BUILDING_EIFFEL_TOWER"},
                {"key": "PARAM_YIELD_TYPE", "value": "YIELD_GOLD"}
            ]
        });
        let lua_hard = ui_action_lua(&building_buy, 4, 1000).unwrap();
        assert!(lua_hard.contains("not _pb.IsWonder and not _pb.InternalOnly and _pb.PrereqDistrict~=nil"), "{lua_hard}");
        assert!(lua_hard.contains("rejected by game rules"), "{lua_hard}");
        let lua_soft = ui_action_lua_soft(&building_buy, 4, 1000).unwrap();
        assert!(lua_soft.contains("not _pb.IsWonder and not _pb.InternalOnly and _pb.PrereqDistrict~=nil"), "{lua_soft}");

        let district_buy = json!({
            "kind": "city_command",
            "city_id": 131073,
            "operation": "PURCHASE",
            "parameters": [
                {"key": "PARAM_DISTRICT_TYPE", "value": "DISTRICT_WONDER"},
                {"key": "PARAM_YIELD_TYPE", "value": "YIELD_GOLD"},
                {"key": "PARAM_X", "value": 10},
                {"key": "PARAM_Y", "value": 12}
            ]
        });
        let d_hard = ui_action_lua(&district_buy, 4, 1000).unwrap();
        assert!(d_hard.contains("not _pd.InternalOnly"), "{d_hard}");
        let d_soft = ui_action_lua_soft(&district_buy, 4, 1000).unwrap();
        assert!(d_soft.contains("not _pd.InternalOnly"), "{d_soft}");

        let unit_buy = json!({
            "kind": "city_command",
            "city_id": 131073,
            "operation": "PURCHASE",
            "parameters": [
                {"key": "PARAM_UNIT_TYPE", "value": "UNIT_GREAT_SCIENTIST"},
                {"key": "PARAM_YIELD_TYPE", "value": "YIELD_GOLD"}
            ]
        });
        let u_hard = ui_action_lua(&unit_buy, 4, 1000).unwrap();
        assert!(u_hard.contains("_pu.CanTrain or _pu.MustPurchase or _pu.PurchaseYield~=nil"), "{u_hard}");
        let u_soft = ui_action_lua_soft(&unit_buy, 4, 1000).unwrap();
        assert!(u_soft.contains("_pu.CanTrain or _pu.MustPurchase or _pu.PurchaseYield~=nil"), "{u_soft}");

        // Verify preflight (inspect_request) also guards building purchases before CanStartCommand
        use std::collections::BTreeMap;
        struct InspectTuner {
            calls: Vec<String>,
            st: BTreeMap<i32, String>,
        }
        impl TunerExec for InspectTuner {
            fn states(&self) -> &BTreeMap<i32, String> { &self.st }
            fn execute_with_timeout(&mut self, code: &str, _: &str, _: Option<Duration>) -> Result<Vec<String>, String> {
                self.calls.push(code.to_string());
                Ok(vec![r#"CIVAI_JSON|{"can_start":false}"#.to_string()])
            }
        }
        let mut t = InspectTuner { calls: vec![], st: BTreeMap::new() };
        let meta = json!({"game_id": "CivAI_wonder_test", "player_id": 4, "human_player_id": 1000, "turn": 140});
        let pf = inspect_request(&mut t, &building_buy, &meta).unwrap();
        assert_eq!(pf["blocked"], json!(true));
        assert!(t.calls[0].contains("not _pb.IsWonder and not _pb.InternalOnly and _pb.PrereqDistrict~=nil"), "{}", t.calls[0]);

        // Verify extended_snapshot.lua skips wonders/internal buildings, internal districts, and non-purchasable units
        let snap_lua = lua_text("extended_snapshot.lua").unwrap();
        assert!(snap_lua.contains("if row.IsWonder or row.InternalOnly or not row.PrereqDistrict then skip_row=true end"));
        assert!(snap_lua.contains("if not row.InternalOnly then"));
        assert!(snap_lua.contains("if not row.CanTrain and not row.MustPurchase and not row.PurchaseYield then skip_row=true end"));
    }

    #[test]
    fn wave_batch_isolates_mid_batch_rule_rejection_and_single_settle_takes_one_snapshot() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        struct SeqTuner {
            st: BTreeMap<i32, String>,
            snap_calls: Arc<Mutex<usize>>,
            fail_on_purchase: bool,
        }
        impl TunerExec for SeqTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                code: &str,
                _state: &str,
                _: Option<Duration>,
            ) -> Result<Vec<String>, String> {
                if code.contains("CIVAI_BATCH_ITEM|") {
                    return Ok(vec!["CIVAI_BATCH_ITEM|0".into(), "CIVAI_BATCH_ITEM|1".into()]);
                }
                if code.contains("local out={};") && code.contains("GetMoveToPathEx") {
                    return Ok(vec![r#"CIVAI_JSON|{"0":{"path_length":1,"can_start":true,"dest_plot":1},"1":{"path_length":1,"can_start":true,"dest_plot":2}}"#.into()]);
                }
                if self.fail_on_purchase && code.contains("RequestCommand") && code.contains("PURCHASE") {
                    return Err("City command rejected by game rules".to_string());
                }
                if code.contains("CIVAI_GC_SNAP") {
                    *self.snap_calls.lock().unwrap() += 1;
                    return Ok(vec![
                        r#"CIVAI_JSON|{"turn":50,"player_id":1,"human_player_id":0,"game_id":"CivAI_seq","cities":[],"units":[],"known_players":[],"map":[]}"#.to_string(),
                    ]);
                }
                if code.contains("CIVAI_IG_BUNDLE") {
                    return Ok(vec![
                        r#"CIVAI_JSON|{"extra":{"units":[],"cities":[],"visible_city_defenses":[],"perf":{}},"extended":{"cities":[],"units":[]},"player":{"politics":{},"religion":{},"eras":{},"great_people":{"available":[]},"governors":{"types":[]}}}"#.to_string(),
                    ]);
                }
                if code.contains("CIVAI_RES") {
                    return Ok(vec![r#"CIVAI_JSON|{"resources":[],"resource_inventory":[]}"#.to_string()]);
                }
                if code.contains("CanStart")
                    && !code.contains("RequestCommand")
                    && !code.contains("RequestOperation")
                    && !code.contains("RequestPlayerOperation")
                {
                    return Ok(vec![r#"CIVAI_JSON|{"can_start":true}"#.to_string()]);
                }
                if code.contains("CIVAI_JSON") || code.contains("CivAIEncode") {
                    return Ok(vec![r#"CIVAI_JSON|{}"#.to_string()]);
                }
                Ok(vec!["OK".to_string()])
            }
        }
        struct DummyHooks {
            dip_hashes: HashMap<u32, String>,
        }
        impl NativeHooksApi for DummyHooks {
            fn world_congress(&self) -> bool { true }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.dip_hashes }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> { Ok(json!({"armed": true, "grant": null})) }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(1) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> { Ok(()) }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(Value::Null) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn set_readonly_guard(&mut self, _: bool) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({"armed": false})) }
            fn close(&mut self) {}
        }

        let snaps = Arc::new(Mutex::new(0usize));
        let mut t = SeqTuner {
            st: BTreeMap::new(),
            snap_calls: snaps.clone(),
            fail_on_purchase: true,
        };
        let mut h = DummyHooks { dip_hashes: HashMap::new() };
        let meta = json!({"game_id": "CivAI_seq", "player_id": 1, "human_player_id": 0, "turn": 50});
        // 1) dispatch_wave_batch isolates a failing PURCHASE without losing prior/following items
        let items = vec![
            json!({"action_id": "a0", "action": {"kind": "set_research", "tech": "TECH_POTTERY"}}),
            json!({"action_id": "a1", "action": {"kind": "city_command", "city_id": 1, "operation": "PURCHASE", "parameters": [{"key": "PARAM_BUILDING_TYPE", "value": "BUILDING_MONUMENT"}, {"key": "PARAM_YIELD_TYPE", "value": "YIELD_GOLD"}]}}),
            json!({"action_id": "a2", "action": {"kind": "set_civic", "civic": "CIVIC_CODE_OF_LAWS"}}),
        ];
        let res = dispatch_wave_batch(&mut t, &mut h, &items, &meta).unwrap();
        let results = res["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["dispatched"], json!(true));
        assert_eq!(results[1]["dispatched"], json!(false));
        assert_eq!(results[1]["preflight"]["code"], json!("MID_BATCH_ENGINE_REJECTED"));
        assert_eq!(results[2]["dispatched"], json!(true));
        assert_eq!(*snaps.lock().unwrap(), 1, "wave batch must take only ONE final snapshot");

        // A real dependency barrier must split the wave without forcing
        // every subsequent independent unit through a separate RPC.
        let movement = |uid: i64| json!({"action_id": format!("u{uid}"), "action": {
            "kind": "unit_operation", "unit_id": uid, "operation": "UNITOPERATION_MOVE_TO",
            "parameters": [{"key":"PARAM_X","value":uid}, {"key":"PARAM_Y","value":1}]
        }});
        let split = vec![movement(1), movement(2), items[0].clone(), movement(3), movement(4)];
        let split_res = dispatch_wave_batch(&mut t, &mut h, &split, &meta).unwrap();
        for i in [0usize, 1, 3, 4] {
            assert_eq!(split_res["results"][i]["preflight"]["batched_wave_preflight"], true);
            assert_eq!(split_res["results"][i]["action_id"], split[i]["action_id"]);
        }

        // 2) dispatch_single_action with settle_polls=2 sleeps once and takes ONE snapshot (not 3)
        *snaps.lock().unwrap() = 0;
        let single_act = json!({"kind": "set_research", "tech": "TECH_MINING"});
        let sres = dispatch_single_action(&mut t, &mut h, &single_act, "s0", &meta, false, 2, true).unwrap();
        assert_eq!(sres["snapshots"].as_array().unwrap().len(), 1);
        assert_eq!(*snaps.lock().unwrap(), 1);
    }

    #[test]
    fn wave_batch_executes_compound_followups_and_aborts_on_hostile_near_dest() {
        use std::collections::BTreeMap;

        struct CompoundTuner {
            st: BTreeMap<i32, String>,
            dispatched_ops: Vec<String>,
        }
        impl TunerExec for CompoundTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                code: &str,
                context: &str,
                _: Option<Duration>,
            ) -> Result<Vec<String>, String> {
                if code.contains("CIVAI_GC_SNAP") {
                    return Ok(vec![r#"CIVAI_JSON|{"game_id":"CivAI_cmp","player_id":1,"human_player_id":0,"turn":12,"map":[],"units":[],"cities":[],"capabilities":{},"warnings":[],"_core_resources":{"player":1,"resources":[]}}"#.into()]);
                }
                if code.contains("CIVAI_IG_BUNDLE") {
                    return Ok(vec![r#"CIVAI_JSON|{"extra":{"units":[],"cities":[],"warnings":[]},"extended":{"units":[],"cities":[],"great_work_slots":[],"warnings":[]},"player":{"religion":{},"warnings":[]},"ui_resources":{"player":1,"resources":[]}}"#.into()]);
                }
                if context == "GameCore_Tuner" && code.contains("HOSTILE_NEAR_DEST") {
                    // Item 0: Builder arrived safely (READY); Item 1: Settler founded city cid=65536 (READY);
                    // Item 2: Builder arrived near ambush (HOSTILE_NEAR_DEST)! Item 3: City 65536 now building (READY)!
                    return Ok(vec![
                        r#"CIVAI_JSON|{"0":{"s":"READY"},"1":{"s":"READY","cid":65536},"2":{"s":"HOSTILE_NEAR_DEST"},"3":{"s":"READY","cid":65536}}"#.into(),
                    ]);
                }
                if code.contains("GetMoveToPathEx") {
                    return Ok(vec![r#"CIVAI_JSON|{"path_length":2,"can_start":true}"#.into()]);
                }
                if code.contains("CanStartOperation") && !code.contains("RequestOperation") {
                    return Ok(vec![r#"CIVAI_JSON|{"can_start":true}"#.into()]);
                }
                if code.contains("RequestOperation") {
                    if code.contains("UNITOPERATION_BUILD_IMPROVEMENT") {
                        self.dispatched_ops.push("BUILD_IMPROVEMENT".into());
                    } else if code.contains("BUILDING_GRANARY") && code.contains("VALUE_APPEND") {
                        assert!(code.contains("CityManager.GetCity(1,65536)"), "must append to target city");
                        self.dispatched_ops.push("APPEND_GRANARY:65536".into());
                    } else if code.contains("BUILDING_MONUMENT") {
                        assert!(code.contains("CityManager.GetCity(1,65536)"), "must inject live founded city_id");
                        self.dispatched_ops.push("BUILD_MONUMENT:65536".into());
                    } else if code.contains("UNITOPERATION_FOUND_CITY") {
                        self.dispatched_ops.push("FOUND_CITY".into());
                    } else if code.contains("UNITOPERATION_MOVE_TO") {
                        self.dispatched_ops.push("MOVE_TO".into());
                    }
                    return Ok(vec!["UNIT_REQUEST_RETURNED|OK".into()]);
                }
                Ok(vec!["OK".into()])
            }
        }
        struct MinHooks {
            dip_hashes: HashMap<u32, String>,
        }
        impl NativeHooksApi for MinHooks {
            fn world_congress(&self) -> bool { false }
            fn diplomacy_types_by_hash(&self) -> &HashMap<u32, String> { &self.dip_hashes }
            fn check(&self) -> Result<(), String> { Ok(()) }
            fn status(&mut self) -> Result<Value, String> {
                Ok(json!({"local": 0, "grant": null, "grants_left": 0, "players": {"1": {"armed": true}}}))
            }
            fn authorize(&mut self, _: &mut dyn TunerExec, _: i32, _: &Value) -> Result<u32, String> { Ok(1) }
            fn authorize_batch(&mut self, _: &mut dyn TunerExec, _: i32, _: &[Value]) -> Result<(), String> { Ok(()) }
            fn clear_grant(&mut self) -> Result<(), String> { Ok(()) }
            fn allow_great_person(&mut self, _: i32, _: i32) -> Result<(), String> { Ok(()) }
            fn pending_congress(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_congress(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: &Value) -> Result<(), String> { Ok(()) }
            fn congress_receipt(&mut self) -> Result<Value, String> { Ok(Value::Null) }
            fn finish_congress_request(&mut self) -> Result<(), String> { Ok(()) }
            fn pending_diplomacy(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_diplomacy(&mut self, _: i32, _: &str, _: i64, _: u32, _: Option<&str>, _: bool) -> Result<(), String> { Ok(()) }
            fn pending_deals(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn offered_deal_quotes(&mut self) -> Result<Value, String> { Ok(json!([])) }
            fn authorize_deal_response(&mut self, _: i32, _: i32, _: u32, _: &str) -> Result<(), String> { Ok(()) }
            fn authorize_deal_draft(&mut self, _: i32, _: i32, _: u32, _: Option<&str>, _: i32, _: &str) -> Result<(), String> { Ok(()) }
            fn publish_deal_quote(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: u32, _: &str, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn publish_human_deal_draft(&mut self, _: &mut dyn TunerExec, _: i32, _: i32, _: i32, _: u32, _: Option<&str>, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn pump_diplomacy(&mut self, _: &mut dyn TunerExec, _: i32, _: i32) -> Result<Vec<String>, String> { Ok(vec![]) }
            fn release(&mut self, _: i32, _: i64) -> Result<(), String> { Ok(()) }
            fn set_readonly_guard(&mut self, _: bool) -> Result<(), String> { Ok(()) }
            fn disarm_only(&mut self) -> Result<Value, String> { Ok(json!({"armed": false})) }
            fn close(&mut self) {}
        }

        let mut t = CompoundTuner {
            st: BTreeMap::new(),
            dispatched_ops: Vec::new(),
        };
        let mut h = MinHooks { dip_hashes: HashMap::new() };
        let meta = json!({"game_id": "CivAI_cmp", "player_id": 1, "human_player_id": 0, "turn": 12});
        let items = vec![
            json!({
                "action_id": "c0",
                "action": {"kind": "unit_operation", "unit_id": 10, "operation": "UNITOPERATION_MOVE_TO", "parameters": [{"key": "PARAM_X", "value": 5}, {"key": "PARAM_Y", "value": 5}]},
                "followup": {
                    "kind": "unit_after_move",
                    "action_id": "c0-f2",
                    "unit_id": 10,
                    "expect_xy": [5, 5],
                    "action": {"kind": "unit_operation", "unit_id": 10, "operation": "UNITOPERATION_BUILD_IMPROVEMENT", "parameters": [{"key": "PARAM_IMPROVEMENT_TYPE", "value": "IMPROVEMENT_MINE"}]}
                }
            }),
            json!({
                "action_id": "c1",
                "action": {"kind": "unit_operation", "unit_id": 11, "operation": "UNITOPERATION_FOUND_CITY"},
                "followup": {
                    "kind": "found_city_build",
                    "action_id": "c1-f2",
                    "expect_xy": [9, 9],
                    "action": {"kind": "production", "operation": "EXCLUSIVE", "item_type": "BUILDING", "item": "BUILDING_MONUMENT"}
                }
            }),
            json!({
                "action_id": "c2",
                "action": {"kind": "unit_operation", "unit_id": 12, "operation": "UNITOPERATION_MOVE_TO", "parameters": [{"key": "PARAM_X", "value": 15}, {"key": "PARAM_Y", "value": 15}]},
                "followup": {
                    "kind": "unit_after_move",
                    "action_id": "c2-f2",
                    "unit_id": 12,
                    "expect_xy": [15, 15],
                    "action": {"kind": "unit_operation", "unit_id": 12, "operation": "UNITOPERATION_BUILD_IMPROVEMENT", "parameters": [{"key": "PARAM_IMPROVEMENT_TYPE", "value": "IMPROVEMENT_FARM"}]}
                }
            }),
            json!({
                "action_id": "c3",
                "action": {"kind": "production", "city_id": 65536, "operation": "EXCLUSIVE", "item_type": "BUILDING", "item": "BUILDING_MONUMENT"},
                "followup": {
                    "kind": "queue_append_build",
                    "action_id": "c3-f2",
                    "action": {"kind": "production", "city_id": 65536, "operation": "APPEND", "item_type": "BUILDING", "item": "BUILDING_GRANARY"}
                }
            }),
        ];
        let res = dispatch_wave_batch(&mut t, &mut h, &items, &meta).unwrap();
        let results = res["results"].as_array().unwrap();
        assert_eq!(results[0]["followup_result"]["dispatched"], json!(true));
        assert_eq!(results[1]["followup_result"]["dispatched"], json!(true));
        assert_eq!(results[1]["followup_result"]["action"]["city_id"], json!(65536));
        assert_eq!(results[2]["followup_result"]["dispatched"], json!(false));
        assert_eq!(results[2]["followup_result"]["skipped_reason"], json!("HOSTILE_NEAR_DEST"));
        assert_eq!(results[3]["followup_result"]["dispatched"], json!(true));
        assert!(t.dispatched_ops.contains(&"BUILD_IMPROVEMENT".to_string()));
        assert!(t.dispatched_ops.contains(&"BUILD_MONUMENT:65536".to_string()));
        assert!(t.dispatched_ops.contains(&"APPEND_GRANARY:65536".to_string()));
    }
}
