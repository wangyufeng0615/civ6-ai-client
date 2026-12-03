"""Fixed, parameterized read-only FireTuner snapshot & query layer for the MIT thin client.

Contains ZERO LLM logic, ZERO prompts, ZERO heuristics, and rejects arbitrary remote Lua.
"""
from __future__ import annotations

import hashlib
import json
import re
import threading
import time
import uuid
from contextlib import nullcontext
from pathlib import Path
from typing import Any

from civ6_ai_client import package_root
from civ6_ai_client.asset_loader import read_asset_text
from civ6_ai_client.tuner import Tuner


LUA_DIR = package_root() / "lua_ops"
_CACHE_LOCK = threading.Lock()
_LAST_PROPERTY_RAW: dict[tuple[str, str], tuple[str | None, str | None]] = {}
_HALF_CAS_MIN_BYTES = 4096
_TRADE_CATALOG_CACHE: dict[tuple[str, int], dict[str, Any]] = {}
_RESOURCE_META_KEYS = ("type", "index", "hash", "name", "class", "accumulates")
_RESOURCE_FLOW_KEYS = (
    "cap",
    "reserved",
    "accumulation_per_turn",
    "import_per_turn",
    "bonus_per_turn",
    "unit_demand_per_turn",
    "power_demand_per_turn",
)
_RESOURCE_ACTIVITY_KEYS = (
    "amount",
    "ui_amount",
    "exported",
    "reserved",
    "accumulation_per_turn",
    "import_per_turn",
    "bonus_per_turn",
    "unit_demand_per_turn",
    "power_demand_per_turn",
)

GREAT_WORK_SLOTS_LUA = """
function CivAIGreatWorkSlots(p)
 local out=CivAIArray()
 for _,c in p:GetCities():Members() do
  local buildings=c:GetBuildings()
  for row in GameInfo.Buildings() do
   if buildings:HasBuilding(row.Index) then
    for slot=0,buildings:GetNumGreatWorkSlots(row.Index)-1 do
     local index=buildings:GetGreatWorkInSlot(row.Index,slot)
     local kind=assert(GameInfo.GreatWorkSlotTypes[buildings:GetGreatWorkSlotType(row.Index,slot)])
     local data={owner=p:GetID(),city=c:GetID(),x=c:GetX(),y=c:GetY(),
                 building=row.Index,building_type=row.BuildingType,slot=slot,
                 slot_type=kind.GreatWorkSlotType,work=index}
     if index>=0 then
      local work=assert(GameInfo.GreatWorks[buildings:GetGreatWorkTypeFromIndex(index)])
      data.work_definition=work.Index
      data.work_type=work.GreatWorkType
      data.work_object=work.GreatWorkObjectType
      data.created_turn=buildings:GetTurnFromIndex(index)
      data.creator=work.GreatPersonIndividualType
      if work.EraType then data.era=work.EraType end
     end
     out[#out+1]=data
    end
   end
  end
 end
 return out
end
"""

GREAT_WORK_EXCHANGES_LUA = """
local slotsByWork={}
local function occupiedSlotTypes(player)
 if not slotsByWork[player] then
  local types={}
  for _,s in ipairs(CivAIGreatWorkSlots(Players[player])) do
   if s.work>=0 then types[s.work]=s.slot_type end
  end
  slotsByWork[player]=types
 end
 return slotsByWork[player]
end
local function CivAIGreatWorkExchanges(works,actor,other)
 local exchanges=CivAIArray()
 if #works[actor]==0 or #works[other]==0 then return exchanges end
 local accepts={}
 for row in GameInfo.GreatWork_ValidSubTypes() do
  local slot=row.GreatWorkSlotType
  accepts[slot]=accepts[slot] or {}
  accepts[slot][row.GreatWorkObjectType]=true
 end
 local function canReceive(work,departing)
  if not work.needs_slot then return true end
  local slot=occupiedSlotTypes(departing.from)[departing.value_type]
  return slot and accepts[slot] and accepts[slot][work.work_object]
 end
 for _,a in ipairs(works[actor]) do
  for _,b in ipairs(works[other]) do
   if (a.needs_slot or b.needs_slot) and canReceive(a,b) and canReceive(b,a) then
    local exchange=CivAIArray()
    exchange[1]=a;exchange[2]=b
    exchanges[#exchanges+1]=exchange
   end
  end
 end
 return exchanges
end
"""

RESOURCE_LUA = """local p=assert(Players[CIVAI_RESOURCE_PLAYER]);assert(CIVAI_RESOURCE_ALLOW_HUMAN or not p:IsHuman(),"Resource actor must be nonhuman")
local data=assert(p:GetResources());local techs=p:GetTechs()
local out={player=CIVAI_RESOURCE_PLAYER,resources=CivAIArray()}
local function value(name,id)
 assert(type(data[name])=='function',"Missing resource API: "..name)
 local result=data[name](data,id);assert(type(result)=='number',"Invalid resource value: "..name);return result
end
for row in GameInfo.Resources() do
 if row.ResourceClassType~='RESOURCECLASS_ARTIFACT' then
  local consumption=GameInfo.Resource_Consumption[row.ResourceType]
  local known=not row.PrereqTech or techs:HasTech(assert(GameInfo.Technologies[row.PrereqTech]).Index)
  local item={type=row.ResourceType,index=row.Index,hash=row.Hash,name=row.Name,class=row.ResourceClassType,accumulates=not not(consumption and consumption.Accumulate),revealed_by_tech=known,amount=value('GetResourceAmount',row.Index)}
  if CIVAI_RESOURCE_EXTENDED then
   item.exported=value('GetExportedResourceAmount',row.Index)
   if item.accumulates then
    item.cap=value('GetResourceStockpileCap',row.ResourceType)
    item.reserved=value('GetReservedResourceAmount',row.ResourceType)
    item.accumulation_per_turn=value('GetResourceAccumulationPerTurn',row.ResourceType)
    item.import_per_turn=value('GetResourceImportPerTurn',row.ResourceType)
    item.bonus_per_turn=value('GetBonusResourcePerTurn',row.ResourceType)
    item.unit_demand_per_turn=value('GetUnitResourceDemandPerTurn',row.ResourceType)
    item.power_demand_per_turn=value('GetPowerResourceDemandPerTurn',row.ResourceType)
   end
  end
  table.insert(out.resources,item)
 end
end
print("CIVAI_JSON|"..CivAIEncode(out))
"""

TRADE_ITEMS_LUA = """local function CivAITradeItemName(i,t,st,vt)
 if t==DealItemTypes.GOLD then return "Gold" end
 if t==DealItemTypes.FAVOR then return "Diplomatic Favor" end
 if t==DealItemTypes.RESOURCES then local r=GameInfo.Resources[vt];return r and r.ResourceType or nil end
 if t==DealItemTypes.AGREEMENTS then
  if st==DealAgreementTypes.OPEN_BORDERS then return "Open Borders" end
  if st==DealAgreementTypes.MAKE_PEACE then return "Peace Treaty" end
  if st==DealAgreementTypes.ALLIANCE then local a=GameInfo.Alliances[vt];return (a and a.AllianceType) or (i.GetValueTypeNameID and i:GetValueTypeNameID()) or "Alliance" end
  if st==DealAgreementTypes.JOINT_WAR or st==DealAgreementTypes.THIRD_PARTY_WAR then
   local cfg=PlayerConfigurations[vt];local nm=cfg and cfg:GetCivilizationTypeName() or ("p"..tostring(vt))
   return (st==DealAgreementTypes.JOINT_WAR and "Joint War: " or "Third-Party War: ")..nm.." (p"..tostring(vt)..")"
  end
  if st==DealAgreementTypes.RESEARCH_AGREEMENT then local tr=GameInfo.Technologies[vt];return tr and ("Research Agreement: "..tr.TechnologyType) or "Research Agreement" end
 end
 if t==DealItemTypes.GREATWORK then
  local fp=Players[i:GetFromPlayerID()]
  if fp then
   for _,c in fp:GetCities():Members() do
    local ok,wt=pcall(function()return c:GetBuildings():GetGreatWorkTypeFromIndex(vt)end)
    if ok and type(wt)=='number' and wt>=0 then
     local g=GameInfo.GreatWorks[wt]
     if g and g.GreatWorkType then return g.GreatWorkType end
    end
   end
  end
  local g=type(st)=='number' and st>0 and GameInfo.GreatWorks[st] or nil
  return (g and g.GreatWorkType) or (i.GetValueTypeNameID and i:GetValueTypeNameID()) or nil
 end
 if t==DealItemTypes.CITIES then return "City #"..tostring(vt) end
 return nil
end
local function CivAITradeItems(d)
 local out=CivAIArray()
 for i in d:Items() do
  local t,st,vt=i:GetType(),i:GetSubType(),i:GetValueType()
  table.insert(out,{id=i:GetID(),type=t,subtype=st,from=i:GetFromPlayerID(),amount=i:GetAmount(),duration=i:GetDuration(),value_type=vt,value_name=CivAITradeItemName(i,t,st,vt),locked=i:IsLocked()==true})
 end
 table.sort(out,function(a,b)return a.id<b.id end)
 return out
end
"""

ENACTED_ITEMS_LUA = """local function CivAIEnactedItems(a,b)
 local out=CivAIArray()
 for _,d in ipairs(DealManager.GetPlayerDeals(a,b) or {}) do
  for i in d:Items() do
   if i:GetDuration()>0 then
    table.insert(out,{id=i:GetID(),type=i:GetType(),subtype=i:GetSubType(),from=i:GetFromPlayerID(),amount=i:GetAmount(),duration=i:GetDuration(),enacted_turn=i:GetEnactedTurn(),value_type=i:GetValueType(),value_name=CivAITradeItemName(i,i:GetType(),i:GetSubType(),i:GetValueType())})
   end
  end
 end
 table.sort(out,function(x,y)return CivAIEncode(x)<CivAIEncode(y)end)
 return out
end
"""

DETECT_VICTORY_LUA = """
local eg = ContextPtr:LookUpControl('/InGame/EndGameMenu')
local eg_shown = (eg ~= nil and not eg:IsHidden()) and true or false
local wt = Game.GetWinningTeam and Game.GetWinningTeam() or -1
if not eg_shown and (type(wt) ~= 'number' or wt < 0) then
  print('CIVAI_VICTORY|NONE')
  return
end
local vt_id = Game.GetWinningVictory and Game.GetWinningVictory() or nil
local vrow = vt_id and GameInfo.Victories[vt_id] or nil
local winners = CivAIArray()
for id = 0, 61 do
  local p = Players[id]
  if p and p:IsMajor() and (wt >= 0 and p:GetTeam() == wt) then
    local cfg = PlayerConfigurations[id]
    table.insert(winners, {
      id = id,
      team = p:GetTeam(),
      civilization = cfg and cfg:GetCivilizationTypeName() or nil,
      leader = cfg and cfg:GetLeaderTypeName() or nil,
    })
  end
end
local hp = Players[{human}]
print('CIVAI_VICTORY|' .. CivAIEncode({
  won = (wt >= 0),
  end_game_menu_shown = eg_shown,
  winning_team = wt,
  turn = Game.GetCurrentGameTurn(),
  victory_type = vrow and vrow.VictoryType or nil,
  victory_name = vrow and vrow.Name and Locale.Lookup(vrow.Name) or nil,
  human_alive = hp and hp:IsAlive() or false,
  winners = winners,
}))
"""

CONGRESS_OBSERVE_LUA = r"""
local proposals = wc:GetProposals(actorID)
local emergencies = Game.GetEmergencyManager()
local result = {favor=player:GetFavor(), costs=wc:GetVotesandFavorCost(actorID),
  leader=Locale.Lookup(PlayerConfigurations[actorID]:GetLeaderName()),
  agenda=CivAIArray(), discussions=CivAIArray(), review=wc:GetReview(actorID)}
for _, category in pairs(proposals.Proposals) do
  for _, row in pairs(category.ProposalsOfType) do
    local blocker=row.VotingRestriction and GameInfo.VotingBlockers[row.VotingRestriction] or nil
    local met=row.Target==actorID or (type(row.Target)=='number' and row.Target>=0 and player:GetDiplomacy():HasMet(row.Target))
    local target=met and Locale.Lookup(PlayerConfigurations[row.Target]:GetLeaderName()) or nil
    local emergency=emergencies and row.EmergencyType and emergencies:GetSingleEmergency(row.Target,row.EmergencyType) or nil
    local briefing=emergency and {objective=emergency.GoalDescription,duration=emergency.TentativeDescription,
      benefits=emergency.BuffsText,score_sources=emergency.ScoreSourcesTable,
      first_place=emergency.MemberRewardsTextFirst,top_tier=emergency.MemberRewardsTextTop,bottom_tier=emergency.MemberRewardsTextBottom}
    result.discussions[#result.discussions+1]={sender=row.Sender,target=row.Target,type=row.TypeName,
      title=row.Name,description=row.Description,disabled=row.Disabled and true or false,
      no_up=blocker and blocker.NoUpvote or false,no_down=blocker and blocker.NoDownvote or false,
      target_leader=target,at_war=met and player:GetDiplomacy():IsAtWarWith(row.Target) or false,
      emergency=briefing,costs=type(category.FavorCost)=='table' and category.FavorCost or nil}
  end
end
table.sort(result.discussions,function(a,b)
  if a.sender~=b.sender then return a.sender<b.sender end
  if a.target~=b.target then return a.target<b.target end
  return a.type<b.type
end)
local resolutions=Game.GetCurrentTurnSegment()==DB.MakeHash('TURNSEG_WORLDCONGRESS_1') and wc:GetResolutions(actorID) or {}
for slot, row in pairs(resolutions) do
  if type(slot) == 'number' then
    local info = assert(GameInfo.Resolutions[row.Type])
    local item = {slot=slot, hash=info.Hash, index=info.Index, type=info.ResolutionType,
      name=Locale.Lookup(info.Name), A=Locale.Lookup(info.Effect1Description),
      B=Locale.Lookup(info.Effect2Description), target_type=row.TargetType,
      target_kind=info.TargetKind, targets=CivAIArray()}
    for i, value in pairs(row.PossibleTargets) do
      assert(type(i)=='number' and i>=1 and i%1==0, 'Invalid World Congress target index')
      local target = {index=i-1, value=value}
      if row.TargetType=='PlayerType' then
        local id=assert(tonumber(value), 'Invalid World Congress player target')
        local isSelf=(id==actorID)
        local dip=player:GetDiplomacy()
        local met=isSelf or (dip and dip:HasMet(id))
        target.label=Locale.Lookup(met and PlayerConfigurations[id]:GetLeaderName() or 'LOC_DIPLOPANEL_UNMET_PLAYER')
        if isSelf then target.is_self=true end
        if met then
          local tp=Players[id]
          local tst=tp and tp:GetStats()
          target.score=(tp and tp.GetScore) and tp:GetScore() or nil
          target.diplomatic_victory_points=(tst and tst.GetDiplomaticVictoryPoints) and tst:GetDiplomaticVictoryPoints() or nil
          if not isSelf and tp then
            local tai=tp:GetDiplomaticAI()
            local si=tai and tai:GetDiplomaticStateIndex(actorID)
            local st=si and GameInfo.DiplomaticStates[si] and GameInfo.DiplomaticStates[si].StateType or nil
            if (dip and dip:IsAtWarWith(id)) or st=='DIPLO_STATE_WAR' then target.relation='AT_WAR'
            elseif st=='DIPLO_STATE_ALLIED' then target.relation='ALLIED'
            elseif st=='DIPLO_STATE_DECLARED_FRIEND' then target.relation='FRIEND'
            elseif st=='DIPLO_STATE_DENOUNCED' then target.relation='DENOUNCED'
            end
          end
        end
      else
        target.label=Locale.Lookup(tostring(value))
      end
      item.targets[#item.targets+1] = target
    end
    table.sort(item.targets,function(a,b) return a.index<b.index end)
    result.agenda[#result.agenda+1] = item
  end
end
table.sort(result.agenda, function(a,b) return a.slot < b.slot end)
print('CIVAI_JSON|'..CivAIEncode(result))
"""

CONGRESS_PROPOSALS_LUA = r"""
local wc = assert(Game.GetWorldCongress())
local player = assert(Players[pid])
local rows = CivAIArray()
for _,category in pairs(wc:GetEmergencies(pid).Proposals) do
  for _,entry in pairs(category.ProposalsOfType) do
    rows[#rows+1] = {type=entry.Type, name=entry.TypeName, target=entry.Target,
      title=entry.Name, description=entry.Description, cost=category.FavorCost,
      disabled=entry.Disabled and true or false, blocker=entry.ProposalBlockerType}
  end
end
table.sort(rows,function(a,b) return a.type==b.type and a.target<b.target or a.type<b.type end)
local competitions=CivAIArray()
for _, e in pairs(Game.GetEmergencyManager():GetEmergencyInfoTable(pid)) do
  if e.HasBegun and e.TurnsLeft>=0 and type(e.ScoreSourcesTable)=='table' and next(e.ScoreSourcesTable) then
    local participants=CivAIArray()
    local participating=false
    for _, id in pairs(e.MemberIDs) do
      participating=participating or id==pid
      participants[#participants+1]={player=id,score=e.ScoresTables[id],tier=e.MemberTiers and e.MemberTiers[id]}
    end
    table.sort(participants,function(a,b) return a.player<b.player end)
    local info=GameInfo.Emergencies_XP2[e.EmergencyType]
    competitions[#competitions+1]={type=info and info.EmergencyType or e.EmergencyType,title=Locale.Lookup(e.NameText),
      target=e.TargetID,turns_left=e.TurnsLeft,participating=participating,participants=participants,
      benefits=e.BuffsText,score_sources=e.ScoreSourcesTable,
      first_place=e.MemberRewardsTextFirst,top_tier=e.MemberRewardsTextTop,bottom_tier=e.MemberRewardsTextBottom}
  end
end
print('CIVAI_JSON|'..CivAIEncode({items=rows, favor=player:GetFavor(), competitions=competitions,
  diplomatic_victory_points=player:GetStats():GetDiplomaticVictoryPoints(),
  in_session=wc:IsInSession(), special_wait=wc:GetTurnsUntilSpecialSessionAllowed(),
  already_proposed=DB.MakeHash('WC_PROPOSAL_BLOCKER_ALREADY_PROPOSED')}))
"""

HUMAN_SIDE_SESSION_LUA = r"""if ContextPtr:IsHidden() or ms_SelectedPlayer==nil then print('CIVAI_NO_SESSION') return end
local s=DiplomacyManager.FindOpenSessionID(Game.GetLocalPlayer(),ms_SelectedPlayer:GetID())
local info=s and DiplomacyManager.GetSessionInfo(s)
print('CIVAI_SESSION|'..tostring(s)..'|'..tostring(info and info.FromPlayer)..'|'..tostring(info and info.ToPlayer))
print('CIVAI_SESSION_TEXT|'..tostring(Controls.LeaderResponseText:GetText()))
print('CIVAI_SESSION_REASON|'..tostring(Controls.LeaderReasonText:GetText()))"""

HUMAN_SIDE_DEAL_LUA = r"""if ContextPtr:IsHidden() or ms_OtherPlayer==nil or ms_LocalPlayer==nil then print('CIVAI_NO_DEAL') return end
local lid,oid=ms_LocalPlayer:GetID(),ms_OtherPlayer:GetID()
local sid=DiplomacyManager.FindOpenSessionID(lid,oid)
print('CIVAI_DEAL|'..tostring(sid or -1)..'|'..tostring(oid)..'|'..tostring(lid))"""

HUMAN_MODAL_POPUP_CONTEXTS = (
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
)

HUMAN_SIDE_POPUP_LUA = r"""local queued = UIManager:IsInPopupQueue(ContextPtr)
local visible = not ContextPtr:IsHidden()
if queued or visible then
  print("CIVAI_POPUP|open|" .. tostring(queued) .. "|" .. tostring(visible))
else
  print("CIVAI_POPUP|closed")
end"""


def lua_text(name: str) -> str:
    return read_asset_text(f"lua_ops/{name}")


def lua_string(value: Any) -> str:
    return json.dumps(str(value), ensure_ascii=False)


def integer(value: Any, name: str) -> int:
    if type(value) is not int:
        raise ValueError(f"{name} must be an integer")
    return value


def read_blob(lines: list[str]) -> Any:
    blobs = [line.split("|", 1)[1] for line in lines if line.startswith("CIVAI_JSON|")]
    if len(blobs) != 1:
        raise RuntimeError(f"Expected 1 CIVAI_JSON line, got {len(blobs)}")
    return json.loads(blobs[0])


def _strip_json_print(src: str, marker: str) -> str:
    idx = src.rfind(marker)
    if idx < 0:
        raise ValueError(f"Missing {marker} in Lua script")
    return src[:idx] + "\nreturn out\n"


def ui_turn_lua(turn: int, human: int) -> str:
    return (
        f"(Game.GetCurrentGameTurn()=={turn} or (Game.GetCurrentGameTurn()=={turn - 1} "
        f"and not Players[{human}]:IsTurnActive()))"
    )


def save_guard_lua(game_id: str, human: int) -> str:
    if not game_id or type(human) is not int:
        raise ValueError("Marked game_id and integer human player required")
    return (
        f'assert(Game:GetProperty("CIVAI_TEST_ID")=="{game_id}" or Game:GetProperty("CIVAI_TEST_ID")=={json.dumps(game_id)},"Wrong save state scope");'
        f'assert(Game.GetLocalPlayer()=={human},"Human changed");'
        'assert(not GameConfiguration.IsAnyMultiplayer(),"Single player only");'
    )


def _guard(game_id: str, human: int) -> str:
    if not game_id or type(human) is not int:
        raise ValueError("Marked game_id and integer human player required")
    return (
        f'assert(Game:GetProperty("CIVAI_TEST_ID")=={json.dumps(game_id)},"Wrong save state scope");'
        f'assert(Game.GetLocalPlayer()=={human},"Human changed");'
        'assert(not GameConfiguration.IsAnyMultiplayer(),"Single player only");'
    )


def clear_property_cache() -> None:
    with _CACHE_LOCK:
        _LAST_PROPERTY_RAW.clear()


def _valid_prop_key(key: str) -> str:
    if not re.fullmatch(r"CIVAI_(?:MEMORY_V1_PLAYER_\d+|DIPLOMACY_V1|DEAL_JOURNAL_V1)", str(key)):
        raise ValueError(f"Forbidden save property key: {key!r}")
    return json.dumps(key)


def game_context(t: Tuner | None = None) -> dict[str, Any]:
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        code = lua_text("serialization.lua") + """
local is_mp = GameConfiguration.IsAnyMultiplayer() and true or false
assert(not is_mp, "Single player only")
local s={game_id=Game:GetProperty("CIVAI_TEST_ID"),turn=Game.GetCurrentGameTurn(),human=Game.GetLocalPlayer(),is_multiplayer=is_mp,players=CivAIArray()}
for id=0,61 do local p=Players[id];if p and p:IsMajor() then
 local cfg=PlayerConfigurations[id]
 table.insert(s.players,{id=id,human=p:IsHuman(),active=p:IsTurnActive(),alive=p:IsAlive(),score=p.GetScore and p:GetScore() or 0,civ=cfg and cfg:GetCivilizationTypeName() or nil,leader=cfg and cfg:GetLeaderTypeName() or nil})
end end
print("CIVAI_JSON|"..CivAIEncode(s))
"""
        return read_blob(tuner.execute(code))


def mark_session(t: Tuner | None, game_id: str, map_mode: str = "live", quick_anim: bool = True) -> dict[str, Any]:
    if not game_id or not re.fullmatch(r"[A-Za-z0-9_.:-]+", game_id):
        raise ValueError("Invalid game_id marker")
    if map_mode not in {"live", "terrain", "none", "fog"}:
        raise ValueError(f"Invalid map_mode: {map_mode!r}")
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        gc_lua = [
            'assert(not GameConfiguration.IsAnyMultiplayer(), "Single player only")',
            'local cur = Game:GetProperty("CIVAI_TEST_ID")',
            f'if not cur or cur == "" then Game:SetProperty("CIVAI_TEST_ID", {json.dumps(game_id)}) end',
            "local p0 = Game.GetLocalPlayer()",
            "local pv = PlayersVisibility[p0]",
        ]
        if map_mode in ("live", "terrain"):
            gc_lua.append(
                'if not Game:GetProperty("CIVAI_HUMAN_PLOTS_REVEALED") then '
                'pv:RevealAllPlots(); Game:SetProperty("CIVAI_HUMAN_PLOTS_REVEALED", 1); '
                'print("CIVAI_DID_REVEAL=1") end'
            )
        if map_mode == "live":
            gc_lua.append(
                'if not Game:GetProperty("CIVAI_HUMAN_LIVE_VISION") then '
                "for i = 0, Map.GetPlotCount() - 1 do pv:ChangeVisibilityCount(i, 1) end; "
                'Game:SetProperty("CIVAI_HUMAN_LIVE_VISION", 1) end'
            )
        gc_lua.append('print("FINAL_GID=" .. tostring(Game:GetProperty("CIVAI_TEST_ID")))')
        out = tuner.execute("\n".join(gc_lua))
        did_reveal = any(l.strip() == "CIVAI_DID_REVEAL=1" for l in out)
        final_gid = next((l.split("=", 1)[1].strip() for l in out if l.startswith("FINAL_GID=")), game_id)
        if map_mode in ("live", "terrain"):
            rounds = 3 if did_reveal else 1
            for _ in range(rounds):
                if did_reveal:
                    time.sleep(0.12)
                try:
                    tuner.execute(
                        'if type(OnLocalPlayerTurnEnd)=="function" then pcall(OnLocalPlayerTurnEnd) end\n'
                        "for _=1,16 do "
                        "if (not ContextPtr:IsHidden()) or UIManager:IsInPopupQueue(ContextPtr) then "
                        'if type(OnClose)=="function" then pcall(OnClose) '
                        'elseif type(Close)=="function" then pcall(Close) else break end '
                        "else break end end",
                        context="NaturalWonderPopup",
                    )
                except Exception:
                    pass
        if quick_anim:
            tuner.execute(
                'UserConfiguration.SetValue("QuickCombat", 1); UserConfiguration.SetValue("QuickMovement", 1)',
                context="InGame",
            )
        return {"game_id": final_gid}


def detect_game_victory(t: Tuner | None, controlled_players: list[int], human: int) -> dict[str, Any] | None:
    ctrl = set(controlled_players or ())
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        ser = lua_text("serialization.lua")
        lines = tuner.execute(ser + "\n" + DETECT_VICTORY_LUA.replace("{human}", str(int(human))), context="InGame")
        raw = next((l.split("CIVAI_VICTORY|", 1)[1] for l in lines if l.startswith("CIVAI_VICTORY|")), None)
        if raw is None or raw == "NONE":
            return None
        data = json.loads(raw)
        winners = []
        for w in data.get("winners") or ():
            pid = w.get("id")
            winners.append(dict(w, is_external_ai=(pid in ctrl), is_human=(pid == human)))
        data["winners"] = winners
        data["winner_ids"] = [w["id"] for w in winners if "id" in w]
        data["external_ai_won"] = any(w["is_external_ai"] for w in winners)
        return data


def scoreboard_stats(t: Tuner | None, controlled_players: list[int], human: int) -> list[dict[str, Any]]:
    ctrl = set(controlled_players or ())
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        ser = lua_text("serialization.lua")
        code = ser + """
local rows = CivAIArray()
local sp_idx = GameInfo.Districts["DISTRICT_SPACEPORT"] and GameInfo.Districts["DISTRICT_SPACEPORT"].Index
local sci_need = (Players[0] and Players[0]:GetStats() and Players[0]:GetStats().GetScienceVictoryPointsTotalNeeded and Players[0]:GetStats():GetScienceVictoryPointsTotalNeeded()) or 50
local rel_need = 0
local dom_need = 0
for id=0,61 do local p=Players[id];if p and p:IsMajor() and p:IsAlive() then rel_need=rel_need+1 end end
for id=0,61 do local p=Players[id];if p and p:IsMajor() then dom_need=dom_need+1 end end
for id = 0, 61 do
  local p = Players[id]
  if p and p:IsMajor() and p:IsAlive() then
    local cfg = PlayerConfigurations[id]
    local stats = p:GetStats()
    local techs = p:GetTechs()
    local cul = p:GetCulture()
    local rel = p:GetReligion()
    local sp_count = 0
    if sp_idx then
      for _,d in p:GetDistricts():Members() do
        if d:GetType() == sp_idx and d:IsComplete() then sp_count = sp_count + 1 end
      end
    end
    local city_cnt = 0
    local cap_cnt = 0
    for _,c in p:GetCities():Members() do
      city_cnt = city_cnt + 1
      if c.IsOriginalCapital and c:IsOriginalCapital() then cap_cnt = cap_cnt + 1 end
    end
    local sci_ly = stats and stats.GetScienceVictoryPoints and stats:GetScienceVictoryPoints() or 0
    local rel_conv = 0
    local own_rel = rel and rel:GetReligionTypeCreated() or -1
    if own_rel >= 0 then
      for oi=0,61 do local op=Players[oi];if op and op:IsMajor() and op:IsAlive() then
        local mc,maj=0,nil
        local tot=0
        for _,oc in op:GetCities():Members() do
          tot=tot+1
          local r=oc:GetReligion()
          if r and r:GetMajorityReligion()==own_rel then mc=mc+1 end
        end
        if tot>0 and mc*2>tot then rel_conv=rel_conv+1 end
      end end
    end
    table.insert(rows, {
      id = id,
      is_human = p:IsHuman(),
      civ = cfg and cfg:GetCivilizationTypeName() or nil,
      leader = cfg and cfg:GetLeaderTypeName() or nil,
      score = p.GetScore and p:GetScore() or 0,
      cities = city_cnt,
      science = techs and math.floor((techs:GetScienceYield() or 0) * 10 + 0.5) / 10 or 0,
      culture = cul and math.floor((cul:GetCultureYield() or 0) * 10 + 0.5) / 10 or 0,
      faith = rel and rel.GetFaithYield and math.floor((rel:GetFaithYield() or 0) * 10 + 0.5) / 10 or 0,
      military = stats and stats.GetMilitaryStrength and stats:GetMilitaryStrength() or 0,
      victory_progress = {
        spaceports = sp_count,
        science_stage = (sci_ly > 0 and 4) or (sp_count > 0 and 1 or 0),
        science_ly = sci_ly,
        science_need = sci_need,
        tourism = cul and cul.GetTouristsTo and cul:GetTouristsTo() or nil,
        domestic_tourists = cul and cul.GetStaycationers and cul:GetStaycationers() or nil,
        tourism_yield = stats and stats.GetTourism and math.floor((stats:GetTourism() or 0) * 10 + 0.5) / 10 or 0,
        dip_vp = stats and stats.GetDiplomaticVictoryPoints and stats:GetDiplomaticVictoryPoints() or 0,
        has_religion = (own_rel >= 0),
        rel_conv = rel_conv,
        rel_need = rel_need,
        capitals = cap_cnt,
        dom_need = dom_need,
      }
    })
  end
end
print("CIVAI_JSON|"..CivAIEncode(rows))
"""
        rows = read_blob(tuner.execute(code, context="InGame"))
        for r in rows:
            r["is_external_ai"] = r.get("id") in ctrl
        return rows


def human_side_status(t: Tuner | None) -> dict[str, Any]:
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        session = None
        for line in tuner.execute(HUMAN_SIDE_SESSION_LUA, context="DiplomacyActionView"):
            tag, _, value = line.partition("|")
            if tag == "CIVAI_SESSION":
                sid, sender, receiver = value.split("|")
                if "nil" not in (sid, sender, receiver):
                    session = {"session": int(sid), "from": int(sender), "to": int(receiver)}
            elif session is not None and tag == "CIVAI_SESSION_TEXT":
                session["leader_text"] = value
            elif session is not None and tag == "CIVAI_SESSION_REASON":
                session["reason_text"] = None if value == "nil" else value
        if session is None:
            open_lua = (
                "local h=Game.GetLocalPlayer()\n"
                "for i=0,61 do\n"
                "  if i~=h then\n"
                "    local sid=DiplomacyManager.FindOpenSessionID(h,i)\n"
                "    if sid then print('CIVAI_OPEN_SESSION|'..tostring(sid)..'|'..tostring(i)..'|'..tostring(h)); break end\n"
                "  end\n"
                "end"
            )
            try:
                for line in tuner.execute(open_lua, context="InGame"):
                    tag, _, value = line.partition("|")
                    if tag == "CIVAI_OPEN_SESSION":
                        sid, sender, receiver = value.split("|")
                        if "nil" not in (sid, sender, receiver):
                            session = {"session": int(sid), "from": int(sender), "to": int(receiver), "source": "engine_open"}
                            break
            except RuntimeError:
                pass
        deal = None
        for line in tuner.execute(HUMAN_SIDE_DEAL_LUA, context="DiplomacyDealView"):
            tag, _, value = line.partition("|")
            if tag == "CIVAI_DEAL":
                sid, sender, receiver = value.split("|")
                if "nil" not in (sid, sender, receiver):
                    deal = {"kind": "deal", "session": int(sid), "from": int(sender), "to": int(receiver)}
                    break
        popup = None
        avail = set(tuner.states.values())
        for ctx in HUMAN_MODAL_POPUP_CONTEXTS:
            if ctx not in avail:
                continue
            try:
                lines = tuner.execute(HUMAN_SIDE_POPUP_LUA, context=ctx)
            except RuntimeError:
                continue
            for line in lines:
                if line.startswith("CIVAI_POPUP|open|"):
                    parts = line.split("|")
                    popup = {
                        "kind": "popup",
                        "context": ctx,
                        "queued": len(parts) > 2 and parts[2] == "true",
                        "visible": len(parts) > 3 and parts[3] == "true",
                    }
                    break
            if popup is not None:
                break
        return {"session": session, "deal": deal, "popup": popup}


def memory_get(t: Tuner | None, game_id: str, human: int, key: str) -> str | None:
    name = _valid_prop_key(key)
    guard = _guard(game_id, human)
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        with _CACHE_LOCK:
            hit = (game_id, key) in _LAST_PROPERTY_RAW
            cached_raw, cached_nonce = _LAST_PROPERTY_RAW.get((game_id, key), (None, None))
        if hit and cached_nonce is not None:
            probe = (
                guard
                + f"local cur=Game:GetProperty({name});local lc=CIVAI_PROP_LAST and CIVAI_PROP_LAST[{name}] or nil;"
                + f'if lc and lc.sig=={json.dumps(cached_nonce)} and cur==lc.v then print("CIVAI_PROP_HIT") else print("CIVAI_PROP_MISS") end'
            )
            if any(line == "CIVAI_PROP_HIT" for line in tuner.execute(probe)):
                return cached_raw
            with _CACHE_LOCK:
                _LAST_PROPERTY_RAW.pop((game_id, key), None)
        nonce = uuid.uuid4().hex[:16]
        script = (
            guard
            + lua_text("serialization.lua")
            + f'\nlocal cur=Game:GetProperty({name});CIVAI_PROP_LAST=CIVAI_PROP_LAST or {{}};CIVAI_PROP_LAST[{name}]={{v=cur,sig={json.dumps(nonce)}}};'
            + 'print("CIVAI_JSON|"..CivAIEncode({value=cur}))'
        )
        val = read_blob(tuner.execute(script)).get("value")
        if val is not None and not isinstance(val, str):
            raise ValueError("Unexpected save property type")
        with _CACHE_LOCK:
            _LAST_PROPERTY_RAW[(game_id, key)] = (val, nonce)
        return val


def memory_cas_set(
    t: Tuner | None,
    game_id: str,
    human: int,
    key: str,
    previous: str | None,
    value: Any,
    *,
    nonhuman_player: int | None = None,
) -> str:
    name = _valid_prop_key(key)
    guard = _guard(game_id, human)
    extra_guard = ""
    if nonhuman_player is not None:
        p = integer(nonhuman_player, "nonhuman_player")
        if p == human:
            raise ValueError("Refusing to write human player memory")
        extra_guard = f'assert(Players[{p}] and not Players[{p}]:IsHuman(),"Nonhuman memory only");'
    raw = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    quoted = json.dumps(raw, ensure_ascii=False)
    new_nonce = uuid.uuid4().hex[:16]
    with (Tuner() if t is None else nullcontext(t)) as tuner:
        with _CACHE_LOCK:
            hit = (game_id, key) in _LAST_PROPERTY_RAW
            cached_raw, cached_nonce = _LAST_PROPERTY_RAW.get((game_id, key), (None, None))
        if hit and cached_raw == previous and cached_nonce is not None and isinstance(previous, str) and len(previous) > _HALF_CAS_MIN_BYTES:
            half_script = (
                guard
                + extra_guard
                + f"local cur=Game:GetProperty({name});local lc=CIVAI_PROP_LAST and CIVAI_PROP_LAST[{name}] or nil;"
                + f'if lc and lc.sig=={json.dumps(cached_nonce)} then assert(cur==lc.v,"Concurrent save-state update");'
                + f'local nxt={quoted};Game:SetProperty({name},nxt);assert(Game:GetProperty({name})==nxt,"Save-state readback mismatch");'
                + f'CIVAI_PROP_LAST[{name}]={{v=nxt,sig={json.dumps(new_nonce)}}};print("CIVAI_SET|OK") '
                + 'else print("CIVAI_SET|NEED_PRIOR") end'
            )
            lines = tuner.execute(half_script)
            if any(line == "CIVAI_SET|OK" for line in lines):
                with _CACHE_LOCK:
                    _LAST_PROPERTY_RAW[(game_id, key)] = (raw, new_nonce)
                return raw
            if not any(line == "CIVAI_SET|NEED_PRIOR" for line in lines):
                raise RuntimeError("Missing save-state CAS readback")
            with _CACHE_LOCK:
                _LAST_PROPERTY_RAW.pop((game_id, key), None)
        prior = "nil" if previous is None else json.dumps(previous, ensure_ascii=False)
        script = (
            guard
            + extra_guard
            + f'local cur=Game:GetProperty({name});assert(cur=={prior},"Concurrent save-state update");'
            + f'local nxt={quoted};Game:SetProperty({name},nxt);assert(Game:GetProperty({name})==nxt,"Save-state readback mismatch");'
            + f"CIVAI_PROP_LAST=CIVAI_PROP_LAST or {{}};CIVAI_PROP_LAST[{name}]={{v=nxt,sig={json.dumps(new_nonce)}}};print('CIVAI_CAS|OK')"
        )
        lines = tuner.execute(script)
        if not any(l == "CIVAI_CAS|OK" for l in lines):
            raise RuntimeError("Missing save-state CAS confirmation")
        with _CACHE_LOCK:
            _LAST_PROPERTY_RAW[(game_id, key)] = (raw, new_nonce)
        return raw


def _run_gc_snapshot(t: Tuner, player: int) -> dict[str, Any]:
    snap_src = lua_text("snapshot.lua")
    sig = hashlib.sha256(snap_src.encode("utf-8")).hexdigest()[:16]
    call = f'if CIVAI_GC_H=={lua_string(sig)} then CIVAI_GC_SNAP({player}) else print("CIVAI_NEED_REG") end'
    lines = t.execute(call)
    if any(l == "CIVAI_NEED_REG" for l in lines):
        reg = (
            f"CIVAI_GC_SNAP=function(CIVAI_PLAYER)\n{snap_src}\nend\n"
            f"CIVAI_GC_H={lua_string(sig)}\n"
            f"CIVAI_GC_SNAP({player})"
        )
        lines = t.execute(reg)
    return read_blob(lines)


def _run_ingame_bundle(t: Tuner, player: int) -> tuple[dict[str, Any], dict[str, Any], dict[str, Any]]:
    ser = lua_text("serialization.lua")
    ig = lua_text("ingame_snapshot.lua")
    cd = lua_text("city_details.lua")
    ext = lua_text("extended_snapshot.lua")
    esp = lua_text("espionage_snapshot.lua")
    ps = lua_text("player_snapshot.lua")
    bundle_src = ser + GREAT_WORK_SLOTS_LUA + ig + cd + ext + esp + ps
    sig = hashlib.sha256(bundle_src.encode("utf-8")).hexdigest()[:16]
    call = (
        f"if CIVAI_IG_BUNDLE_H=={lua_string(sig)} then "
        f'print("CIVAI_JSON|"..CivAIEncode(CIVAI_IG_BUNDLE({player}))) '
        f'else print("CIVAI_NEED_REG") end'
    )
    lines = t.execute(call, context="InGame")
    if any(l == "CIVAI_NEED_REG" for l in lines):
        marker = "print('CIVAI_JSON|'..CivAIEncode(out))"
        t.execute(ser + "\n" + GREAT_WORK_SLOTS_LUA + '\nprint("CIVAI_REG_SER")', context="InGame")
        t.execute(
            f'CIVAI_IG_BASE=function(CIVAI_PLAYER)\n{_strip_json_print(ig, marker)}end\nprint("CIVAI_REG_BASE")',
            context="InGame",
        )
        details = "local CIVAI_CITY_DETAILS=(function()\n" + cd + "\nend)()\n"
        t.execute(
            f'CIVAI_IG_EXT=function(CIVAI_PLAYER)\n{details}{_strip_json_print(ext, marker)}end\nprint("CIVAI_REG_EXT")',
            context="InGame",
        )
        spy_snap = "local CIVAI_ESPIONAGE=(function()\n" + esp + "\nend)()\n"
        t.execute(
            f"CIVAI_IG_PLAYER=function(CIVAI_PLAYER)\n{spy_snap}{_strip_json_print(ps, marker)}end\n"
            "CIVAI_IG_BUNDLE=function(pid) return {extra=CIVAI_IG_BASE(pid),extended=CIVAI_IG_EXT(pid),player=CIVAI_IG_PLAYER(pid)} end\n"
            f'CIVAI_IG_BUNDLE_H={lua_string(sig)}\nprint("CIVAI_REG_ALL")',
            context="InGame",
        )
        lines = t.execute(call, context="InGame")
    bundle = read_blob(lines)
    return bundle["extra"], bundle["extended"], bundle["player"]


def _read_resource_bundle(
    t: Tuner, state: dict[str, Any], actor: int, extended: bool, allow_human: bool = False
) -> dict[str, Any]:
    human = integer(state["human_player_id"], "human")
    turn = integer(state["turn"], "turn")
    marker = state.get("game_id")
    expected = json.dumps(marker) if marker is not None else "nil"
    turn_check = ui_turn_lua(turn, human) if extended else f"Game.GetCurrentGameTurn()=={turn}"
    guard = (
        f'assert(Game:GetProperty("CIVAI_TEST_ID")=={expected},"Resource save changed");'
        f'assert({turn_check},"Resource turn changed");'
        f'assert(Game.GetLocalPlayer()=={human},"Human changed");'
        'assert(not GameConfiguration.IsAnyMultiplayer(),"Single player only");'
    )
    ctx = "InGame" if extended else "GameCore_Tuner"
    ser = lua_text("serialization.lua")
    sig = hashlib.sha256((ser + RESOURCE_LUA).encode("utf-8")).hexdigest()[:16]
    call = (
        f"{guard}if CIVAI_RES_H=={lua_string(sig)} then "
        f"CIVAI_RES_READ({actor},{str(extended).lower()},{str(bool(allow_human)).lower()}) "
        'else print("CIVAI_NEED_REG") end'
    )
    lines = t.execute(call, context=ctx)
    if any(l == "CIVAI_NEED_REG" for l in lines):
        reg = (
            ser
            + f"\nCIVAI_RES_READ=function(CIVAI_RESOURCE_PLAYER,CIVAI_RESOURCE_EXTENDED,CIVAI_RESOURCE_ALLOW_HUMAN)\n{RESOURCE_LUA}\nend\n"
            + f"CIVAI_RES_H={lua_string(sig)}\n"
            + call
        )
        lines = t.execute(reg, context=ctx)
    return read_blob(lines)


def _merge_resources(actor: int, core: dict[str, Any], ui: dict[str, Any]) -> dict[str, Any]:
    left = {row["type"]: row for row in core["resources"]}
    right = {row["type"]: row for row in ui["resources"]}
    inventory = []
    for name in sorted(left):
        a, b = left[name], right[name]
        row = {k: a[k] for k in _RESOURCE_META_KEYS}
        row.update(amount=a["amount"], ui_amount=b["amount"], revealed_by_tech=a["revealed_by_tech"], exported=b["exported"])
        if row["accumulates"]:
            for k in _RESOURCE_FLOW_KEYS:
                row[k] = b[k]
        if any(row.get(k, 0) != 0 for k in _RESOURCE_ACTIVITY_KEYS):
            inventory.append(row)
    return {
        "resource_inventory": inventory,
        "resource_inventory_complete_nonzero": True,
        "resource_inventory_sources": {
            "amount": "GameCore_Tuner ordinary resource getter",
            "ui_amount": "InGame UI cache resource getter (includes luxury imports)",
            "exported_and_flow_metadata": "InGame UI cache",
        },
    }


def _great_work_moves(t: Tuner, state: dict[str, Any]) -> list[dict[str, Any]]:
    if not any(s.get("work", -1) >= 0 for s in state.get("great_work_slots") or ()):
        return []
    actor = integer(state["player_id"], "Great Work actor")
    ser = lua_text("serialization.lua")
    guard = _guard(state["game_id"], state["human_player_id"])
    return read_blob(
        t.execute(
            guard
            + ser
            + GREAT_WORK_SLOTS_LUA
            + f"""
local p=assert(Players[{actor}])
local out=CivAIArray()
if p:IsTurnActive() then
 local slots=CivAIGreatWorkSlots(p)
 local b={{}}
 for _,s in ipairs(slots) do
  if not b[s.city] then b[s.city]=assert(CityManager.GetCity({actor},s.city)):GetBuildings() end
 end
 for _,s in ipairs(slots) do
  if s.work>=0 and CanMoveWorkAtAll(b[s.city],s.building,s.slot) then
   for _,d in ipairs(slots) do
    if (s.city~=d.city or s.building~=d.building or s.slot~=d.slot) and
       CanMoveGreatWork(b[s.city],s.building,s.slot,b[d.city],d.building,d.slot) then
     local params={{[PlayerOperations.PARAM_PLAYER_ONE]={actor},[PlayerOperations.PARAM_CITY_SRC]=s.city,
      [PlayerOperations.PARAM_CITY_DEST]=d.city,[PlayerOperations.PARAM_BUILDING_SRC]=s.building,
      [PlayerOperations.PARAM_BUILDING_DEST]=d.building,[PlayerOperations.PARAM_GREAT_WORK_INDEX]=s.work,
      [PlayerOperations.PARAM_SLOT]=d.slot}}
     if UI.CanStartPlayerOperation({actor},PlayerOperations.MOVE_GREAT_WORK,params,false) then
      out[#out+1]={{source=s,destination=d}}
     end
    end
   end
  end
 end
end
print("CIVAI_JSON|"..CivAIEncode(out))""",
            context="GreatWorksOverview",
        )
    )


def snapshot_observe(t: Tuner, hooks, player: int, *, for_interrupt: bool = False) -> dict[str, Any]:
    state = _run_gc_snapshot(t, player)
    extra, extended, player_extra = _run_ingame_bundle(t, player)
    _gc_auth_unit_keys = {
        "spread_charges",
        "religious_heal_charges",
        "religion",
        "moves",
        "x",
        "y",
        "damage",
        "attacks_remaining",
        "build_charges",
    }
    for key in ("units", "cities"):
        extras = {x["id"]: x for x in extra[key]}
        for item in state[key]:
            upd = extras.get(item["id"], {})
            if key == "units":
                for ek, ev in upd.items():
                    if ek in _gc_auth_unit_keys and item.get(ek) is not None:
                        continue
                    item[ek] = ev
            else:
                item.update(upd)
    if extra.get("visible_city_defenses"):
        def_by_xy = {(d["x"], d["y"]): d for d in extra["visible_city_defenses"]}
        for plot in state.get("map", []):
            city = plot.get("city")
            if isinstance(city, dict) and (plot.get("x"), plot.get("y")) in def_by_xy:
                d = def_by_xy[(plot["x"], plot["y"])]
                for dk in ("garrison_damage", "max_garrison_hp", "outer_damage", "max_outer_hp", "defense_strength", "besieged"):
                    if dk in d:
                        city[dk] = d[dk]
    state.setdefault("warnings", []).extend(extra.get("warnings", []))
    state["unit_operation_parameters"] = extra["unit_operation_parameters"]
    state["unit_command_parameters"] = extra["unit_command_parameters"]
    state["ui_legality_context"] = extra["legality_context"]
    state["unit_operation_move_modifiers"] = extra.get("unit_operation_move_modifiers", {})
    state["trade_routes"] = extra.get("trade_routes", [])
    if "civic_progress_options" in extra:
        state["civic_options"] = [c for c in state["civic_options"] if c["type"] in extra["civic_progress_options"]]
        for civic in state["civic_options"]:
            civic.update(extra.get("civic_progress", {}).get(civic["type"], {}))
    for key in ("units", "cities"):
        additions = {item["id"]: item for item in extended[key]}
        for item in state[key]:
            item.update(additions.get(item["id"], {}))
    if extended.get("visible_city_religions"):
        rel_by_xy = {(r["x"], r["y"]): r for r in extended["visible_city_religions"]}
        for plot in state.get("map", []):
            city = plot.get("city")
            if isinstance(city, dict) and (plot.get("x"), plot.get("y")) in rel_by_xy:
                r = rel_by_xy[(plot["x"], plot["y"])]
                city["religion"] = {"majority": r["majority"], "followers": r["followers"]}
    for key in ("politics", "city_commands", "city_command_parameters"):
        state[key] = extended[key]
    for key in ("captured_city_choice", "rebellious_city_choice", "city_destroy_directives"):
        if key in extended:
            state[key] = extended[key]
    state["great_work_slots"] = extended.get("great_work_slots", [])
    state.setdefault("warnings", []).extend(extended["warnings"])
    state["warnings"].extend(player_extra.pop("warnings", []))
    player_extra["religion"] = player_extra.get("religion", {}) | state.get("religion", {})
    state.update(player_extra)
    state.update(_merge_resources(player, _read_resource_bundle(t, state, player, False), _read_resource_bundle(t, state, player, True)))
    state["capabilities"].update(
        {
            k: hooks is not None
            for k in (
                "city_command",
                "player_operation",
                "production",
                "set_government",
                "set_policies",
                "unit_command",
                "unit_operation",
            )
        }
    )
    if hooks is not None:
        state["great_work_moves"] = [] if for_interrupt else _great_work_moves(t, state)
        status = hooks.status()
        state["external_control"] = status["players"][str(player)]
        state["control_coverage"] = status.get("coverage", {})
        state["capabilities"].update(military_operation=False, set_military_rival=False, prepare_war=False)
        if getattr(hooks, "world_congress", False) and not for_interrupt:
            code = _guard(state["game_id"], state["human_player_id"]) + lua_text("serialization.lua") + f"\nlocal pid={player}\n" + CONGRESS_PROPOSALS_LUA
            state["congress_proposals"] = read_blob(t.execute(code, context="InGame"))
        elif getattr(hooks, "world_congress", False):
            state["congress_proposals"] = {
                "items": [],
                "favor": 0,
                "competitions": [],
                "diplomatic_victory_points": 0,
                "in_session": False,
                "special_wait": 0,
                "already_proposed": 0,
            }
    return state


def run_named_query(t: Tuner, hooks, query_name: str, params: dict[str, Any]) -> Any:
    """Strictly allowlisted parameterized queries; zero arbitrary remote Lua."""
    ser = lua_text("serialization.lua")

    if query_name == "diplomacy_details":
        actor = integer(params["actor"], "actor")
        human = integer(params["human"], "human")
        rivals = [integer(x, "rival") for x in params.get("rivals") or ()]
        native_rivals = [integer(x, "native_rival") for x in params.get("native_rivals") or ()]
        request_types = params["request_types"]
        if not isinstance(request_types, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in request_types.items()):
            raise ValueError("Invalid request_types map")
        options = ",".join("{type=" + json.dumps(k) + ",action=" + json.dumps(v) + "}" for k, v in request_types.items())
        code = (
            f"local actor={actor};local human={human};local rivals={{{','.join(map(str, rivals))}}};"
            f"local nativeRivals={{{','.join(map(str, native_rivals))}}};local kinds={{{options}}}\n"
        ) + """
local p=Players[actor];local d=p:GetDiplomacy();local out={requests=CivAIArray(),sessions=CivAIArray()}
for _,target in ipairs(rivals) do
 local session=DiplomacyManager.FindOpenSessionID(actor,target)
 if session then local s=DiplomacyManager.GetSessionInfo(session);if s then table.insert(out.sessions,{id=session,from=s.FromPlayer,to=s.ToPlayer}) end end
 for _,kind in ipairs(kinds) do
  local legal=d:IsDiplomaticActionValid(kind.action,target,true)
  table.insert(out.requests,{target_player=target,type=kind.type,action_type=kind.action,cost=d:GetDiplomaticActionCost(kind.action),can_start=p:IsTurnActive() and legal and not session})
 end
end
for _,target in ipairs(nativeRivals) do
 local other=Players[target]
 if other and other:IsMajor() and other:IsAlive() and not other:IsHuman() then
  local session=DiplomacyManager.FindOpenSessionID(actor,target)
  for _,kind in ipairs(kinds) do
   local legal=d:IsDiplomaticActionValid(kind.action,target,true)
   local extraOk=(kind.type~="DIPLOMATIC_DELEGATION" or not d:HasDelegationAt(target)) and (kind.type~="RESIDENT_EMBASSY" or not d:HasEmbassyAt(target))
   local can=p:IsTurnActive() and not session and extraOk and legal
   local transport=kind.type=="DIPLOMATIC_DELEGATION" and "native_delegation" or "native_peer"
   table.insert(out.requests,{target_player=target,type=kind.type,action_type=kind.action,cost=d:GetDiplomaticActionCost(kind.action),can_start=can,transport=transport})
  end
 end
end
print("CIVAI_JSON|"..CivAIEncode(out))"""
        return read_blob(t.execute(ser + code, context="InGame"))

    if query_name == "diplomacy_choices":
        proposals = params.get("proposals") or []
        human = params.get("human")
        entries = ",".join(
            "{session_id="
            + str(integer(p["session_id"], "session_id"))
            + ",type="
            + json.dumps(str(p["type"]))
            + ",initiator="
            + json.dumps("HUMAN" if human is not None and p.get("initiator") == human else "AI")
            + "}"
            for p in proposals
        )
        lua = (
            ser
            + "local out=CivAIArray()\nfor _,p in ipairs({"
            + entries
            + """}) do
 local rows=DB.Query("SELECT Selections FROM DiplomacyStatements WHERE Type=? AND SubType='NONE' AND Initiator=? AND Leader='ANY' AND Mood='ANY'",p.type,p.initiator)
 local choices=CivAIArray()
 for _,r in ipairs(rows) do for _,c in ipairs(DB.Query("SELECT Key,Text,Tooltip FROM DiplomacySelections WHERE Type=? AND Leader='ANY' AND Mood='ANY' ORDER BY Sort",r.Selections)) do
  local response=({CHOICE_POSITIVE="POSITIVE",CHOICE_NEGATIVE="NEGATIVE"})[c.Key]
  if response then table.insert(choices,{key=c.Key,response=response,text=Locale.Lookup(c.Text),tooltip=c.Tooltip and Locale.Lookup(c.Tooltip)}) end
 end end
 table.insert(out,{session_id=p.session_id,choices=choices})
end
print("CIVAI_JSON|"..CivAIEncode(out))"""
        )
        return read_blob(t.execute(lua, context="InGame"))

    if query_name == "diplomacy_session_open":
        sid = integer(params["session_id"], "session_id")
        lines = t.execute(f'print("CIVAI_SESSION_OPEN|"..tostring(DiplomacyManager.IsSessionIDOpen({sid})))', context="InGame")
        return any(l == "CIVAI_SESSION_OPEN|true" for l in lines)

    if query_name == "diplomacy_pair_state":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        a = integer(params["a"], "a")
        b = integer(params["b"], "b")
        action_type = str(params.get("action_type") or "")
        extra = ""
        if action_type:
            extra = f',still_valid=d:IsDiplomaticActionValid({json.dumps(action_type)},{b},true)'
        core_code = (
            guard
            + ser
            + f'''local d=Players[{a}]:GetDiplomacy();local e=Players[{b}]:GetDiplomacy()
print("CIVAI_JSON|"..CivAIEncode({{a_gold=Players[{a}]:GetTreasury():GetGoldBalance(),b_gold=Players[{b}]:GetTreasury():GetGoldBalance(),a_delegation=d:HasDelegationAt({b}),b_delegation=e:HasDelegationAt({a}),a_embassy=d:HasEmbassyAt({b}),b_embassy=e:HasEmbassyAt({a}),friends=d:HasDeclaredFriendship({b}),war=d:IsAtWarWith({b}),a_alive=Players[{a}]:IsAlive(),b_alive=Players[{b}]:IsAlive()}}))'''
        )
        core = read_blob(t.execute(core_code))
        ig_code = (
            guard
            + ser
            + f'''local d=Players[{a}]:GetDiplomacy()
print("CIVAI_JSON|"..CivAIEncode({{denounced_turn=d:GetDenounceTurn({b}),alliance=d:GetAllianceType({b}){extra}}}))'''
        )
        ingame = read_blob(t.execute(ig_code, context="InGame"))
        return core | ingame

    if query_name == "players_alive_peace":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        a = integer(params["actor"], "actor")
        b = integer(params["other"], "other")
        return read_blob(
            t.execute(
                guard
                + ser
                + f'assert(Players[{a}]:IsAlive() and Players[{b}]:IsAlive());'
                + f'print("CIVAI_JSON|"..CivAIEncode({{at_war=Players[{a}]:GetDiplomacy():IsAtWarWith({b})}}))',
                context="GameCore_Tuner",
            )
        )

    if query_name == "deal_items":
        direction = "INCOMING" if params.get("direction", "INCOMING") == "INCOMING" else "OUTGOING"
        actor = integer(params["actor"], "actor")
        other = integer(params["other"], "other")
        code = f'local d=assert(DealManager.GetWorkingDeal(DealDirection.{direction},{actor},{other}));print("CIVAI_JSON|"..CivAIEncode({{items=CivAITradeItems(d),valid=d:IsValid()}}))'
        return read_blob(t.execute(ser + TRADE_ITEMS_LUA + code, context="InGame"))

    if query_name == "trade_peers":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        actor = integer(params["actor"], "actor")
        human = integer(params["human"], "human")
        codes = ",".join(str(integer(p, "peer")) for p in params.get("peers") or ())
        code = guard + ser + f"""
local out=CivAIArray()
local actor=assert(Players[{actor}]);assert(not actor:IsHuman())
for _,id in ipairs({{{codes}}}) do
 local other=assert(Players[id]);assert(other:IsHuman()==(id=={human}))
 if other:IsMajor() and other:IsAlive() then
  out[#out+1]={{player=id,max_gold=math.floor(other:GetTreasury():GetGoldBalance())}}
 end
end
print("CIVAI_JSON|"..CivAIEncode({{turn_active=actor:IsTurnActive(),peers=out}}))
"""
        return read_blob(t.execute(code))

    if query_name == "human_deal_session":
        actor = integer(params["actor"], "actor")
        human = integer(params["human"], "human")
        return read_blob(
            t.execute(
                ser
                + f'print("CIVAI_JSON|"..CivAIEncode({{id=DiplomacyManager.FindOpenSessionID({actor},{human}),pending=DealManager.HasPendingDeal({actor},{human})}}))',
                context="InGame",
            )
        )

    if query_name == "trade_catalog":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        turn = integer(params["turn"], "turn")
        ids = sorted({integer(x, "resource_id") for x in params.get("resource_ids") or ()})
        if not ids:
            return []
        gid = params["game_id"]
        missing = [rid for rid in ids if (gid, rid) not in _TRADE_CATALOG_CACHE]
        if missing:
            code = (
                guard
                + f'assert(Game.GetCurrentGameTurn()=={turn},"Trade catalog turn changed")'
                + ser
                + 'local out=CivAIArray();for _,id in ipairs({'
                + ",".join(map(str, missing))
                + '}) do local r=assert(GameInfo.Resources[id],"Unknown resource term");local c=GameInfo.Resource_Consumption[r.ResourceType];table.insert(out,{index=r.Index,type=r.ResourceType,name=r.Name,class=r.ResourceClassType,accumulates=not not(c and c.Accumulate)}) end;print("CIVAI_JSON|"..CivAIEncode(out))'
            )
            for row in read_blob(t.execute(code, context="InGame")):
                _TRADE_CATALOG_CACHE[(gid, row["index"])] = row
        return [dict(_TRADE_CATALOG_CACHE[(gid, rid)]) for rid in ids]

    if query_name == "enacted_contracts":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        actor = integer(params["actor"], "actor")
        ids = [integer(x, "known_id") for x in params.get("known_ids") or ()]
        allowed = ",".join(f"[{i}]=true" for i in ids)
        code = (
            guard
            + ser
            + TRADE_ITEMS_LUA
            + ENACTED_ITEMS_LUA
            + f"""local allowed={{{allowed}}};local out=CivAIArray();for _,p in ipairs(PlayerManager.GetAliveMajors()) do local other=p:GetID();if allowed[other] and other~={actor} then for _,i in ipairs(CivAIEnactedItems({actor},other)) do i.counterparty=other;i.remaining_turns=i.duration-(Game.GetCurrentGameTurn()-i.enacted_turn);table.insert(out,i) end end end;print("CIVAI_JSON|"..CivAIEncode(out))"""
        )
        return read_blob(t.execute(code, context="InGame"))

    if query_name == "available_trade_terms":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        actor = integer(params["actor"], "actor")
        targets = [integer(x, "target") for x in params.get("targets") or ()]
        if not targets:
            return []
        cede_val = integer(params.get("cede_subtype", 1), "cede_subtype")
        ret_val = integer(params.get("return_subtype", 0), "return_subtype")
        city_transfer_val = integer(params.get("city_transfer_subtype", 2), "city_transfer_subtype")
        people = ",".join(map(str, targets))
        lib = ser + GREAT_WORK_SLOTS_LUA + GREAT_WORK_EXCHANGES_LUA
        code = guard + lib + f"""
local out=CivAIArray()
local actor={actor}
for _,other in ipairs({{{people}}}) do
 local slots=CivAIArray()
 local works={{[actor]={{}},[other]={{}}}}
 local hasAlliance=false
 local draft=DealManager.GetWorkingDeal(DealDirection.OUTGOING,actor,other)
 for _,payer in ipairs({{actor,other}}) do
  local recipient=payer==actor and other or actor
  for _,kind in ipairs({{DealItemTypes.GOLD,DealItemTypes.RESOURCES,DealItemTypes.FAVOR,DealItemTypes.AGREEMENTS,DealItemTypes.CITIES,DealItemTypes.GREATWORK}}) do
   for _,entry in ipairs(DealManager.GetPossibleDealItems(payer,recipient,kind,draft) or {{}}) do
    local needsSlot=kind==DealItemTypes.GREATWORK and entry.IsValid==false and entry.ValidationResult==DealValidationResult.MISSING_DEPENDENCY
    local needsSub=kind==DealItemTypes.AGREEMENTS and (entry.SubType==DealAgreementTypes.ALLIANCE or entry.SubType==DealAgreementTypes.JOINT_WAR or entry.SubType==DealAgreementTypes.THIRD_PARTY_WAR or entry.SubType==DealAgreementTypes.RESEARCH_AGREEMENT) and (entry.IsValid~=false or entry.ValidationResult==DealValidationResult.MISSING_DEPENDENCY)
    if needsSub or ((entry.IsValid~=false or needsSlot) and type(entry.Duration)=='number' and type(entry.MaxAmount)=='number') then
     local duration,value,name,minimum,subtype=(type(entry.Duration)=='number' and entry.Duration or 0),-1,"Gold",nil,0
     local holder,workObject,maxOverride=nil,nil,nil
     if kind==DealItemTypes.RESOURCES then
      local row=GameInfo.Resources[entry.ForType]
      local use=row and GameInfo.Resource_Consumption[row.ResourceType]
      if row and row.ResourceClassType=='RESOURCECLASS_LUXURY' then duration=30
      elseif row and row.ResourceClassType=='RESOURCECLASS_STRATEGIC' and use and use.Accumulate then
       duration=0
       local capMax=math.floor(entry.MaxAmount)
       local okCap,recCap,recAmt=pcall(function() local rr=Players[recipient]:GetResources(); return rr:GetResourceStockpileCap(row.ResourceType),rr:GetResourceAmount(row.Index) end)
       if okCap and type(recCap)=='number' and type(recAmt)=='number' then capMax=math.min(capMax,math.max(0,math.floor(recCap-recAmt))) end
       if capMax>0 and draft then
        local okProbe,probeMax=pcall(function()
         local tmp=draft:AddItemOfType(DealItemTypes.RESOURCES,payer); if not tmp then return capMax end
         local tid=tmp:GetID(); local okM,m=pcall(function()tmp:SetDuration(0);tmp:SetValueType(row.Index);return tmp:GetMaxAmount()end)
         pcall(function()draft:RemoveItemByID(tid)end); return okM and m or capMax
        end)
        if okProbe and type(probeMax)=='number' then capMax=math.min(capMax,math.max(0,math.floor(probeMax))) end
       end
       maxOverride=capMax
      else duration=nil end
      if row then value=row.Index;name=row.ResourceType end
     elseif kind==DealItemTypes.FAVOR then
      name="Diplomatic Favor"; if duration~=0 then duration=nil end
     elseif kind==DealItemTypes.AGREEMENTS then
      name="Open Borders";minimum=0;subtype=entry.SubType
      if subtype==DealAgreementTypes.OPEN_BORDERS then
       if duration<=0 or entry.ForType~=-1 or entry.MaxAmount~=0 then duration=nil end
      elseif subtype==DealAgreementTypes.ALLIANCE or subtype==DealAgreementTypes.JOINT_WAR or subtype==DealAgreementTypes.THIRD_PARTY_WAR or subtype==DealAgreementTypes.RESEARCH_AGREEMENT then
       duration=nil
       if subtype==DealAgreementTypes.THIRD_PARTY_WAR or payer==actor then
        local agLabel=(subtype==DealAgreementTypes.ALLIANCE and "Alliance") or (subtype==DealAgreementTypes.JOINT_WAR and "Joint War") or (subtype==DealAgreementTypes.RESEARCH_AGREEMENT and "Research Agreement") or "Third-Party War"
        local okAg,agEntries=pcall(DealManager.GetPossibleDealItems,payer,recipient,DealItemTypes.AGREEMENTS,subtype,draft)
        if okAg and type(agEntries)=='table' then
         for _,subEntry in ipairs(agEntries) do
          if subEntry.IsValid~=false and type(subEntry.ForType)=='number' and subEntry.ForType~=-1 then
           local dur=type(subEntry.Duration)=='number' and subEntry.Duration or 0
           if subtype~=DealAgreementTypes.RESEARCH_AGREEMENT or dur>0 then
            local label=subEntry.ForTypeName or (subEntry.ForTypeDisplayName and Locale.Lookup(subEntry.ForTypeDisplayName)) or tostring(subEntry.ForType)
            if subtype==DealAgreementTypes.ALLIANCE then local aRow=GameInfo.Alliances[subEntry.ForType]; label=subEntry.ForTypeName or (aRow and aRow.AllianceType) or label; hasAlliance=true
            elseif subtype==DealAgreementTypes.JOINT_WAR or subtype==DealAgreementTypes.THIRD_PARTY_WAR then
             local tcfg=PlayerConfigurations[subEntry.ForType]; local tciv=tcfg and tcfg:GetCivilizationTypeName() or nil
             local tdisp=subEntry.ForTypeDisplayName and Locale.Lookup(subEntry.ForTypeDisplayName) or nil
             label=(tciv or tdisp or tostring(subEntry.ForType)).." (p"..tostring(subEntry.ForType)..")"
             local wt=subEntry.Parameters and subEntry.Parameters.WarType; local wRow=wt~=nil and GameInfo.Wars[wt] or nil
             if wRow and wRow.WarType then label=label.." ["..tostring(wRow.WarType).."]" end
            end
            local agSlot={{type=DealItemTypes.AGREEMENTS,subtype=subtype,from=payer,duration=dur,value_type=subEntry.ForType,minimum=0,maximum=0,name=agLabel..": "..tostring(label)}}
            if subEntry.Parameters and subEntry.Parameters.WarType~=nil then agSlot.war_type=subEntry.Parameters.WarType end
            slots[#slots+1]=agSlot
           end
          end
         end
        end
       end
      else duration=nil end
     elseif kind==DealItemTypes.CITIES then
      subtype=entry.SubType;value=entry.ForType;minimum=0
      local cityOwner=subtype=={cede_val} and recipient or payer
      local city=type(value)=='number' and Players[cityOwner]:GetCities():FindID(value)
      if not city or duration~=0 or entry.MaxAmount~=0 then duration=nil
      elseif subtype=={cede_val} and city:IsOccupied() and city:GetOwnerBeforeOccupation()==payer then
       holder=recipient; name="Cede city at ("..city:GetX()..","..city:GetY()..") to its current occupant"
       slots[#slots+1]={{type=kind,subtype={ret_val},from=holder,duration=0,value_type=value,minimum=0,maximum=0,holder=holder,name="Return city at ("..city:GetX()..","..city:GetY()..") to its pre-occupation owner"}}
      elseif subtype=={city_transfer_val} and not city:IsOccupied() then name="City at ("..city:GetX()..","..city:GetY()..")"
      else duration=nil end
     elseif kind==DealItemTypes.GREATWORK then
      subtype=entry.ForTypeDescriptionID;value=entry.ForType;minimum=0
      local work=type(subtype)=='number' and GameInfo.GreatWorks[subtype]
      if not work or type(value)~='number' or value<0 or duration~=0 or entry.MaxAmount~=0 then duration=nil
      else name=work.GreatWorkType;workObject=work.GreatWorkObjectType end
     end
     local maximum=maxOverride~=nil and maxOverride or (type(entry.MaxAmount)=='number' and math.floor(entry.MaxAmount) or -1)
     if duration and duration>=0 and maximum>=(minimum or 1) then
      local slot={{type=kind,subtype=subtype,from=payer,duration=duration,value_type=value,minimum=minimum,maximum=maximum,name=name,holder=holder}}
      if workObject then slot.work_object=workObject; slot.needs_slot=needsSlot or nil; works[payer][#works[payer]+1]=slot end
      if not needsSlot then slots[#slots+1]=slot end
     end
    end
   end
  end
 end
 if not hasAlliance and DealAgreementTypes.ALLIANCE and GameInfo.DiplomaticActions_XP1 then
  local okAl,aDip=pcall(function()return Players[actor]:GetDiplomacy()end)
  if okAl and aDip then
   for aAct in GameInfo.DiplomaticActions_XP1() do
    if aAct.AllianceType then
     local okV,valid=pcall(function()return aDip:IsDiplomaticActionValid(aAct.DiplomaticActionType,other,true)end)
     if okV and valid==true then
      local aRow=GameInfo.Alliances[aAct.AllianceType]; local aHash=(aRow and aRow.Hash) or DB.MakeHash(aAct.AllianceType)
      if type(aHash)=='number' and aHash~=-1 then
       slots[#slots+1]={{type=DealItemTypes.AGREEMENTS,subtype=DealAgreementTypes.ALLIANCE,from=actor,duration=0,value_type=aHash,minimum=0,maximum=0,name="Alliance: "..tostring(aAct.AllianceType)}}
      end
     end
    end
   end
  end
 end
 local canDemand=false
 local okDem,demRes=pcall(function()return Players[actor]:GetDiplomacy():IsDiplomaticActionValid("DIPLOACTION_DEMAND_TRIBUTE",other,true)end)
 if okDem and demRes==true then canDemand=true end
 out[#out+1]={{target=other,slots=slots,work_exchanges=CivAIGreatWorkExchanges(works,actor,other),can_demand=canDemand}}
end
print("CIVAI_JSON|"..CivAIEncode(out))
"""
        return read_blob(t.execute(code, context="InGame"))

    if query_name == "trade_pair_state":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        a = integer(params["a"], "a")
        b = integer(params["b"], "b")
        head = guard + ser
        res = read_blob(
            t.execute(
                head
                + f'local x=Players[{a}]:GetTreasury();local y=Players[{b}]:GetTreasury();print("CIVAI_JSON|"..CivAIEncode({{a_gold=x:GetGoldBalance(),b_gold=y:GetGoldBalance(),a_gold_yield=x:GetGoldYield(),b_gold_yield=y:GetGoldYield(),a_gold_per_turn=x:GetGoldYield()-x:GetTotalMaintenance(),b_gold_per_turn=y:GetGoldYield()-y:GetTotalMaintenance()}}))'
            )
        )
        res["agreements"] = read_blob(
            t.execute(head + TRADE_ITEMS_LUA + ENACTED_ITEMS_LUA + f'print("CIVAI_JSON|"..CivAIEncode(CivAIEnactedItems({a},{b})))', context="InGame")
        )
        if params.get("want_resources"):
            # Simple full resource map for pair
            state_stub = {"game_id": params["game_id"], "human_player_id": params["human"], "turn": integer(params["turn"], "turn")}
            for side, key in ((a, "a"), (b, "b")):
                c = _read_resource_bundle(t, state_stub | {"player_id": side}, side, False, allow_human=True)
                u = _read_resource_bundle(t, state_stub | {"player_id": side}, side, True, allow_human=True)
                merged = _merge_resources(side, c, u)["resource_inventory"]
                res[f"{key}_resources"] = {str(r["index"]): r for r in merged}
        if params.get("want_favor"):
            res["favor"] = read_blob(t.execute(head + f'local out=CivAIArray();out[1]=Players[{a}]:GetDiplomacy():GetFavor();out[2]=Players[{b}]:GetDiplomacy():GetFavor();print("CIVAI_JSON|"..CivAIEncode(out))'))
        if params.get("want_open_borders"):
            res["open_borders"] = read_blob(t.execute(head + f'local out=CivAIArray();out[1]=Players[{a}]:GetDiplomacy():HasOpenBordersFrom({b});out[2]=Players[{b}]:GetDiplomacy():HasOpenBordersFrom({a});print("CIVAI_JSON|"..CivAIEncode(out))', context="InGame"))
        if params.get("want_alliance"):
            res["alliance"] = read_blob(t.execute(head + f'local out=CivAIArray();out[1]=Players[{a}]:GetDiplomacy():GetAllianceType({b});out[2]=Players[{b}]:GetDiplomacy():GetAllianceType({a});print("CIVAI_JSON|"..CivAIEncode(out))', context="InGame"))
        war_targets = [integer(w, "war_target") for w in params.get("war_targets") or ()]
        if war_targets:
            tlist = ",".join(map(str, war_targets))
            res["third_party_wars"] = read_blob(t.execute(head + f'local out={{}};for _,tid in ipairs({{{tlist}}}) do local pair=CivAIArray();pair[1]=Players[{a}]:GetDiplomacy():IsAtWarWith(tid);pair[2]=Players[{b}]:GetDiplomacy():IsAtWarWith(tid);out[tostring(tid)]=pair end;print("CIVAI_JSON|"..CivAIEncode(out))'))
        if params.get("city_requests"):
            reqs = []
            for r in params["city_requests"]:
                s = integer(r["seller"], "seller")
                sc = integer(r["source"], "source")
                reqs.append(f'{{seller={s},source={sc},x={integer(r["x"], "x")},y={integer(r["y"], "y")}}}' if "x" in r else f"{{seller={s},source={sc}}}")
            res["city_transfers"] = read_blob(
                t.execute(
                    head
                    + f"""
local out=CivAIArray()
for _,r in ipairs({{{','.join(reqs)}}}) do
 local city=nil
 if r.x then for _,p in ipairs({{{a},{b}}}) do for _,c in Players[p]:GetCities():Members() do if c:GetX()==r.x and c:GetY()==r.y then city=c end end end
 else city=Players[r.seller]:GetCities():FindID(r.source) end
 assert(city,"The traded city is missing"); local x,y=city:GetX(),city:GetY()
 out[#out+1]={{seller=r.seller,source_city=r.source,city_id=city:GetID(),x=x,y=y,owner=city:GetOwner(),plot_owner=Map.GetPlot(x,y):GetOwner()}}
end
print("CIVAI_JSON|"..CivAIEncode(out))"""
                )
            )
        if params.get("occupation_requests"):
            reqs = []
            for r in params["occupation_requests"]:
                h = integer(r["holder"], "holder")
                f = integer(r["former"], "former")
                sc = integer(r["source"], "source")
                reqs.append(f'{{holder={h},former={f},source={sc},x={integer(r["x"], "x")},y={integer(r["y"], "y")}}}' if "x" in r else f"{{holder={h},former={f},source={sc}}}")
            res["occupation_sites"] = read_blob(
                t.execute(
                    head
                    + f"""
local out=CivAIArray()
for _,r in ipairs({{{','.join(reqs)}}}) do
 local c=r.x and CityManager.GetCityAt(r.x,r.y) or CityManager.GetCity(r.holder,r.source)
 assert(c,"Missing occupied city"); local x,y=c:GetX(),c:GetY()
 out[#out+1]={{holder=r.holder,former=r.former,source_city=r.source,city_id=c:GetID(),x=x,y=y,owner=c:GetOwner(),plot_owner=Map.GetPlot(x,y):GetOwner(),occupied=c:IsOccupied(),previous=c:GetOwnerBeforeOccupation(),founder=c:GetOriginalOwner()}}
end
print("CIVAI_JSON|"..CivAIEncode(out))""",
                    context="InGame",
                )
            )
        if params.get("want_works"):
            ids = f"{a},{b}"
            res["great_work_slots_pair"] = read_blob(t.execute(head + GREAT_WORK_SLOTS_LUA + f"local out=CivAIArray();for _,p in ipairs({{{ids}}}) do for _,row in ipairs(CivAIGreatWorkSlots(assert(Players[p]))) do out[#out+1]=row end end;print('CIVAI_JSON|'..CivAIEncode(out))", context="InGame"))
        if params.get("want_war"):
            res["war"] = read_blob(t.execute(head + f'local p=Players[{a}]:GetDiplomacy();local q=Players[{b}]:GetDiplomacy();local rel=CivAIArray();rel[1]=p:IsAtWarWith({b});rel[2]=q:IsAtWarWith({a});print("CIVAI_JSON|"..CivAIEncode(rel))'))
        return res

    if query_name == "great_work_slots":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        ids = ",".join(str(integer(p, "gw_player")) for p in params.get("players") or ())
        return read_blob(
            t.execute(
                guard + ser + GREAT_WORK_SLOTS_LUA + f"local out=CivAIArray();for _,p in ipairs({{{ids}}}) do for _,row in ipairs(CivAIGreatWorkSlots(assert(Players[p]))) do out[#out+1]=row end end;print('CIVAI_JSON|'..CivAIEncode(out))",
                context="InGame",
            )
        )

    if query_name == "congress_observe":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        actor = integer(params["player"], "player")
        human = integer(params["human"], "human")
        turn = integer(params["turn"], "turn")
        segment = integer(params["segment"], "segment")
        full_guard = (
            guard
            + f"""
local actorID={actor};local player=assert(Players[actorID])
assert(player:IsAlive() and player:IsMajor() and not player:IsHuman() and not player:IsTurnActive(),"Expected living nonhuman Congress participant")
assert(Game.GetCurrentGameTurn()=={turn} and Players[{human}]:IsTurnActive(),"Congress turn changed")
local wc=assert(Game.GetWorldCongress());assert(wc:IsInSession() and Game.GetCurrentTurnSegment()=={segment},"Voting phase closed")
"""
        )
        script = full_guard + ser + CONGRESS_OBSERVE_LUA
        last_err: Exception | None = None
        for attempt in range(20):
            try:
                return read_blob(t.execute(script, context="InGame"))
            except Exception as exc:
                msg = str(exc)
                if attempt < 19 and ("Congress turn changed" in msg or "Voting phase closed" in msg):
                    last_err = exc
                    time.sleep(0.1)
                    continue
                raise
        raise last_err if last_err is not None else RuntimeError("congress_observe failed")

    if query_name == "religion_city_result":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        owner = integer(params["owner"], "owner")
        city = integer(params["city"], "city")
        x = integer(params["x"], "x")
        y = integer(params["y"], "y")
        rel_expr = str(integer(params["religion"], "religion")) if params.get("religion") is not None else "r:GetMajorityReligion()"
        code = guard + ser + f"""
local c=CityManager.GetCity({owner},{city}) or CityManager.GetCityAt({x},{y})
assert(c,"Missing target city"); local r=c:GetReligion()
local out={{owner=c:GetOwner(),city=c:GetID(),religion={rel_expr},pressure=0,followers=0,majority=r:GetMajorityReligion(),other_religions=CivAIArray()}}
for _,row in pairs(r:GetReligionsInCity() or {{}}) do
 local fid=row.Religion; local pr=row.Pressure
 if fid==out.religion then out.pressure=pr or 0; out.followers=row.Followers or 0 elseif fid and fid>=0 and fid~=out.religion and pr and pr>0 then out.other_religions[#out.other_religions+1]={{Religion=fid,Pressure=pr}} end
end
print("CIVAI_JSON|"..CivAIEncode(out))"""
        return read_blob(t.execute(code, context="InGame"))

    if query_name == "religion_combat_result":
        guard = _guard(params["game_id"], integer(params["human"], "human"))
        owner = integer(params["owner"], "owner")
        uid = integer(params["id"], "id")
        code = guard + ser + f"""
local e=UnitManager.GetUnit({owner},{uid})
local out={{owner={owner},id={uid},retired=not e or e:IsDead() or e:IsDelayedDeath()}}
if e then out.damage=e:GetDamage() end
print("CIVAI_JSON|"..CivAIEncode(out))"""
        return read_blob(t.execute(code))

    if query_name == "lightweight_wave_probe":
        return _lightweight_wave_probe(t, params)

    if query_name == "lightweight_action_probe":
        return _lightweight_action_probe(t, params)

    raise ValueError(f"Unknown or forbidden query_name: {query_name!r}")


def _lightweight_wave_probe(t: Tuner, params: dict[str, Any]) -> dict[str, Any] | None:
    player = integer(params["player"], "player")
    turn = integer(params["turn"], "turn")
    ser = lua_text("serialization.lua")
    need_res = bool(params.get("need_res"))
    need_civ = bool(params.get("need_civ"))
    prod_cids = [integer(x, "cid") for x in params.get("prod_cids") or ()]
    focus_cids = [integer(x, "cid") for x in params.get("focus_cids") or ()]
    promo_uids = [integer(x, "uid") for x in params.get("promo_uids") or ()]
    imp_specs = [(integer(a, "uid"), integer(b, "x"), integer(c, "y")) for a, b, c in params.get("imp_specs") or ()]
    unit_ids = [integer(x, "uid") for x in params.get("unit_ids") or ()]
    need_gov_state = bool(params.get("need_gov_state"))
    need_pol = bool(params.get("need_pol"))
    need_pan = bool(params.get("need_pan"))
    cs_ids = [integer(x, "cs") for x in params.get("cs_ids") or ()]
    gov_types = [str(x) for x in params.get("gov_types") or ()]

    gc_parts = [f"local p=Players[{player}]; local out={{turn=Game.GetCurrentGameTurn()}}"]
    if need_res:
        gc_parts.append("local tr=GameInfo.Technologies[p:GetTechs():GetResearchingTech()]; out.current_research=tr and tr.TechnologyType or nil")
    if need_civ:
        gc_parts.append("local cr=GameInfo.Civics[p:GetCulture():GetProgressingCivic()]; out.current_civic=cr and cr.CivicType or nil")
    if prod_cids:
        gc_parts.append("out.city_prod={}")
        for cid in prod_cids:
            gc_parts.append(f'local c=p:GetCities():FindID({cid}); out.city_prod["{cid}"]=c and c:GetBuildQueue():CurrentlyBuilding() or nil')
    if imp_specs:
        gc_parts.append("out.imp_plots={}; out.imp_units={}")
        for uid, tx, ty in imp_specs:
            gc_parts.append(
                f'''do local pl=Map.GetPlot({tx},{ty})
if pl then
  local ir=GameInfo.Improvements[pl:GetImprovementType()]
  out.imp_plots["{tx},{ty}"]={{improvement=ir and ir.ImprovementType or nil,improvement_pillaged=(ir~=nil) and pl:IsImprovementPillaged() or false,improvement_observed=true}}
end
local u=p:GetUnits():FindID({uid})
if u and not u:IsDead() and not u:IsDelayedDeath() then
  out.imp_units["{uid}"]={{alive=true,build_charges=u:GetBuildCharges(),moves=u:GetMovesRemaining()}}
else
  out.imp_units["{uid}"]={{alive=false}}
end end'''
            )
    if unit_ids:
        gc_parts.append(
            "out.gc_units={}; local uc=0; "
            "for _,mu in p:GetUnits():Members() do if not mu:IsDead() and not mu:IsDelayedDeath() then uc=uc+1 end end; "
            "out.unit_count=uc"
        )
        for uid in unit_ids:
            gc_parts.append(
                f'''do local u=p:GetUnits():FindID({uid})
if u and not u:IsDead() and not u:IsDelayedDeath() then
  local ptype=nil; local ptarget=nil
  if u:HasPendingOperations() then
    local opHash=u:GetOperationType()
    for r in GameInfo.UnitOperations() do if r.Hash==opHash then ptype=r.OperationType; break end end
    local px,py=u:GetOperationParameter(UnitOperationTypes.PARAM_TARGET_LOCATION)
    if px and py then ptarget={{x=px,y=py}} end
  end
  out.gc_units["{uid}"]={{x=u:GetX(),y=u:GetY(),moves=u:GetMovesRemaining(),damage=u:GetDamage(),pending_operation_type=ptype,pending_target=ptarget}}
end end'''
            )
    gc_parts.append('print("CIVAI_JSON|"..CivAIEncode(out))')
    gc = read_blob(t.execute(ser + "\n" + "\n".join(gc_parts)))
    if not isinstance(gc, dict) or gc.get("turn") != turn:
        return None

    ig = None
    if focus_cids or promo_uids or need_gov_state or need_pol or need_pan or cs_ids or gov_types or unit_ids:
        ig_parts = [f"local p=Players[{player}]; local out={{}}"]
        if focus_cids:
            ig_parts.append("out.focus={}")
            for cid in focus_cids:
                ig_parts.append(f'local c=CityManager.GetCity({player},{cid}); if c then local g=c:GetGrowth(); out.focus["{cid}"]=g:GetCityGrowthFocus() end')
        if promo_uids:
            ig_parts.append("out.promos={}")
            for uid in promo_uids:
                ig_parts.append(
                    f'local u=UnitManager.GetUnit({player},{uid}); if u then local pr=u:GetExperience(); local e=CivAIArray(); for row in GameInfo.UnitPromotions() do if pr:HasPromotion(row.Index) then e[#e+1]=row.UnitPromotionType end end; out.promos["{uid}"]={{promotions=e,can_promote=pr:CanPromote(),moves=u:GetMovesRemaining()}} end'
                )
        if need_gov_state or need_pol:
            ig_parts.append(
                "local cu=p:GetCulture(); local tr=p:GetTreasury(); local gr=GameInfo.Governments[cu:GetCurrentGovernment()]; "
                "local sl=CivAIArray(); for si=0,cu:GetNumPolicySlots()-1 do local pi=cu:GetSlotPolicy(si); local pr=pi and pi>=0 and GameInfo.Policies[pi] or nil; sl[#sl+1]={slot=si,policy=pr and pr.PolicyType or nil} end; "
                "out.politics={government=gr and gr.GovernmentType or nil,policy_change_cost=cu:GetCostToUnlockPolicies(),policy_unlock_yield=cu:GetUnlockPoliciesYield(),can_change_policies=cu:CanChangePolicies(),can_unlock_policies=cu:CanUnlockPolicies(),slots=sl}; "
                "out.treasury=tr and tr:GetGoldBalance() or nil; local rel=p:GetReligion(); out.faith=rel and rel:GetFaithBalance() or nil"
            )
        if need_pan:
            ig_parts.append("local rel=p:GetReligion(); local pb=rel and rel:GetPantheon() or -1; local brow=pb>=0 and GameInfo.Beliefs[pb] or nil; out.pantheon=brow and brow.BeliefType or nil")
        if cs_ids:
            ig_parts.append(f"out.envoys_available=p:GetInfluence():GetTokensToGive(); out.cs_envoys={{}}")
            for csid in cs_ids:
                ig_parts.append(f'local cs=Players[{csid}]; if cs then local inf=cs:GetInfluence(); out.cs_envoys["{csid}"]={{envoys=inf:GetTokensReceived({player}),suzerain=inf:GetSuzerain()}} end')
        if gov_types:
            ig_parts.append("local gv=p:GetGovernors(); out.governors={points_available=gv:GetGovernorPoints()-gv:GetGovernorPointsSpent(),types={}}; for _,m in gv:GetGovernorList():Members() do local gt=GameInfo.Governors[m:GetType()]; if gt then local prs=CivAIArray(); for pr in GameInfo.GovernorPromotions() do if m:HasPromotion(pr.Index) then prs[#prs+1]=pr.GovernorPromotionType end end; local cid=m:GetAssignedCity() and m:GetAssignedCity():GetID() or nil; out.governors.types[#out.governors.types+1]={type=gt.GovernorType,appointed=true,assigned_city=cid,established=m:IsEstablished(),promotions=prs} end end")
        if unit_ids:
            ig_parts.append("out.ig_units={}")
            for uid in unit_ids:
                ig_parts.append(f'do local u=UnitManager.GetUnit({player},{uid}); if u then local act=u:GetActivityType(); local an=nil; for r in GameInfo.ActivityTypes or {{}} do end; out.ig_units["{uid}"]={{x=u:GetX(),y=u:GetY(),moves=u:GetMovesRemaining(),damage=u:GetDamage(),ready_to_move=UnitManager.CanStartOperation(u,UnitOperationTypes.MOVE_TO,nil,false) or false}} end end')
        ig_parts.append('print("CIVAI_JSON|"..CivAIEncode(out))')
        ig = read_blob(t.execute(ser + "\n" + "\n".join(ig_parts), context="InGame"))
    return {"gc": gc, "ig": ig}


def _lightweight_action_probe(t: Tuner, params: dict[str, Any]) -> dict[str, Any] | None:
    player = integer(params["player"], "player")
    kind = str(params["kind"])
    if kind == "set_research":
        lines = t.execute(f'local te=Players[{player}]:GetTechs();local r=GameInfo.Technologies[te:GetResearchingTech()];print("CIVAI_LW|"..tostring(r and r.TechnologyType or "NONE"))')
        return {"val": next((l.split("|", 1)[1] for l in lines if l.startswith("CIVAI_LW|")), None)}
    if kind == "set_civic":
        lines = t.execute(f'local cu=Players[{player}]:GetCulture();local r=GameInfo.Civics[cu:GetProgressingCivic()];print("CIVAI_LW|"..tostring(r and r.CivicType or "NONE"))')
        return {"val": next((l.split("|", 1)[1] for l in lines if l.startswith("CIVAI_LW|")), None)}
    if kind == "production":
        cid = integer(params["city_id"], "city_id")
        lines = t.execute(f'local c=Players[{player}]:GetCities():FindID({cid});print("CIVAI_LW|"..tostring(c and c:GetBuildQueue():CurrentlyBuilding() or "NONE"))')
        return {"val": next((l.split("|", 1)[1] for l in lines if l.startswith("CIVAI_LW|")), None)}
    if kind == "move_to":
        uid = integer(params["unit_id"], "unit_id")
        ser = lua_text("serialization.lua")
        return read_blob(
            t.execute(
                ser
                + f"""
local p=Players[{player}]; local u=p:GetUnits():FindID({uid})
if not u or u:IsDead() or u:IsDelayedDeath() then print("CIVAI_JSON|"..CivAIEncode({{missing=true}})); return end
local ptype=nil; local ptarget=nil
if u:HasPendingOperations() then
 local oh=u:GetOperationType(); for r in GameInfo.UnitOperations() do if r.Hash==oh then ptype=r.OperationType; break end end
 local px,py=u:GetOperationParameter(UnitOperationTypes.PARAM_TARGET_LOCATION)
 if px and py then ptarget={{x=px,y=py}} end
end
local uc=0; for _,mu in p:GetUnits():Members() do if not mu:IsDead() and not mu:IsDelayedDeath() then uc=uc+1 end end
print("CIVAI_JSON|"..CivAIEncode({{x=u:GetX(),y=u:GetY(),moves=u:GetMovesRemaining(),damage=u:GetDamage(),pending_operation_type=ptype,pending_target=ptarget,unit_count=uc}}))"""
            )
        )
    if kind == "unit_stance":
        uid = integer(params["unit_id"], "unit_id")
        ser = lua_text("serialization.lua")
        return read_blob(
            t.execute(
                ser
                + f"""
local u=UnitManager.GetUnit({player},{uid})
if not u then print("CIVAI_JSON|"..CivAIEncode({{missing=true}})); return end
local at=u:GetActivityType()
local actName=nil
if at==ActivityTypes.ACTIVITY_SLEEP then actName="ACTIVITY_SLEEP"
elseif at==ActivityTypes.ACTIVITY_HOLD then actName="ACTIVITY_HOLD"
elseif at==ActivityTypes.ACTIVITY_FORTIFY then actName="ACTIVITY_FORTIFY"
elseif at==ActivityTypes.ACTIVITY_HEAL then actName="ACTIVITY_HEAL"
elseif at==ActivityTypes.ACTIVITY_SENTRY then actName="ACTIVITY_SENTRY" end
print("CIVAI_JSON|"..CivAIEncode({{activity=actName,moves=u:GetMovesRemaining(),x=u:GetX(),y=u:GetY()}}))""",
                context="InGame",
            )
        )
    return None
