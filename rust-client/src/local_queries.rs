//! Fixed, parameterized read-only FireTuner snapshot & query layer.
//!
//! 100% behavioral parity with `local_queries.py`:
//! - Zero LLM logic, zero prompts, zero heuristics, rejects arbitrary remote Lua.
//! - Preserves all 18 allowlisted `run_named_query` queries, `snapshot_observe`,
//!   `game_context`, `mark_session`, `detect_game_victory`, `scoreboard_stats`,
//!   `human_side_status`, `memory_get`, and `memory_cas_set` (with half-CAS cache).

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

use crate::asset_loader::read_asset_text;
use crate::native_hooks::NativeHooksApi;
use crate::tuner::TunerExec;

const HALF_CAS_MIN_BYTES: usize = 4096;

const RESOURCE_META_KEYS: &[&str] = &["type", "index", "hash", "name", "class", "accumulates"];
const RESOURCE_FLOW_KEYS: &[&str] = &[
    "cap",
    "reserved",
    "accumulation_per_turn",
    "import_per_turn",
    "bonus_per_turn",
    "unit_demand_per_turn",
    "power_demand_per_turn",
];
const RESOURCE_ACTIVITY_KEYS: &[&str] = &[
    "amount",
    "ui_amount",
    "exported",
    "reserved",
    "accumulation_per_turn",
    "import_per_turn",
    "bonus_per_turn",
    "unit_demand_per_turn",
    "power_demand_per_turn",
];

pub const GREAT_WORK_SLOTS_LUA: &str = r#"
function CivAIGreatWorkSlots(p)
 local out=CivAIArray()
 for _,c in p:GetCities():Members() do
  local buildings=c:GetBuildings()
  for row in GameInfo.Buildings() do
   if buildings:HasBuilding(row.Index) then
    for slot=0,buildings:GetNumGreatWorkSlots(row.Index)-1 do
     local index=buildings:GetGreatWorkInSlot(row.Index,slot)
     local kind=GameInfo.GreatWorkSlotTypes and GameInfo.GreatWorkSlotTypes[buildings:GetGreatWorkSlotType(row.Index,slot)] or nil
     if kind then
      local data={owner=p:GetID(),city=c:GetID(),x=c:GetX(),y=c:GetY(),
                  building=row.Index,building_type=row.BuildingType,slot=slot,
                  slot_type=kind.GreatWorkSlotType,work=index}
      if index>=0 then
       local work=GameInfo.GreatWorks and GameInfo.GreatWorks[buildings:GetGreatWorkTypeFromIndex(index)] or nil
       if work then
        data.work_definition=work.Index
        data.work_type=work.GreatWorkType
        data.work_object=work.GreatWorkObjectType
        data.created_turn=buildings:GetTurnFromIndex(index)
        data.creator=work.GreatPersonIndividualType
        local eraType=work.EraType
        if not eraType and Game and Game.GetGreatWorkDataFromIndex then
         local okD,inst=pcall(Game.GetGreatWorkDataFromIndex,index)
         if okD and type(inst)=='table' then
          if type(inst.EraType)=='string' and inst.EraType~='' then
           eraType=inst.EraType
          elseif type(inst.Era)=='number' and GameInfo.Eras and GameInfo.Eras[inst.Era] then
           eraType=GameInfo.Eras[inst.Era].EraType
          end
         end
        end
        if eraType then data.era=eraType end
        if Game and Game.GetGreatWorkPlayer then
         local okP,gwPlayer=pcall(Game.GetGreatWorkPlayer,index)
         if okP and type(gwPlayer)=='number' and gwPlayer>=0 then
          local cfg=PlayerConfigurations and PlayerConfigurations[gwPlayer] or nil
          local civ=cfg and cfg.GetCivilizationTypeName and cfg:GetCivilizationTypeName() or nil
          if type(civ)=='string' and civ~='' then
           data.origin_civ=civ
          elseif gwPlayer==63 then
           data.origin_civ='CIVILIZATION_BARBARIAN'
          else
           data.origin_civ='PLAYER_'..tostring(gwPlayer)
          end
         end
        end
       end
      end
      out[#out+1]=data
     end
    end
   end
  end
 end
 return out
end
"#;

const GREAT_WORK_EXCHANGES_LUA: &str = r#"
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
"#;

const RESOURCE_LUA: &str = r#"local p=assert(Players[CIVAI_RESOURCE_PLAYER]);assert(CIVAI_RESOURCE_ALLOW_HUMAN or not p:IsHuman(),"Resource actor must be nonhuman")
local data=assert(p:GetResources());local techs=p:GetTechs()
local out={player=CIVAI_RESOURCE_PLAYER,resources=CivAIArray()}
local function value(name,id)
 assert(type(data[name])=='function',"Missing resource API: "..name)
 local result=data[name](data,id);assert(type(result)=='number',"Invalid resource value: "..name);return result
end
for row in GameInfo.Resources() do
 if row.ResourceClassType~='RESOURCECLASS_ARTIFACT' then
  local consumption=GameInfo.Resource_Consumption and GameInfo.Resource_Consumption[row.ResourceType] or nil
  local preTech=row.PrereqTech and GameInfo.Technologies and GameInfo.Technologies[row.PrereqTech] or nil
  local known=not row.PrereqTech or (preTech~=nil and techs:HasTech(preTech.Index))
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
"#;

pub const TRADE_ITEMS_LUA: &str = r#"local function CivAITradeItemName(i,t,st,vt)
 if t==DealItemTypes.GOLD then return "Gold" end
 if t==DealItemTypes.FAVOR then return "Diplomatic Favor" end
 if t==DealItemTypes.RESOURCES then local r=GameInfo.Resources[vt];return r and r.ResourceType or nil end
 if t==DealItemTypes.AGREEMENTS then
  if st==DealAgreementTypes.OPEN_BORDERS then return "Open Borders" end
  if st==DealAgreementTypes.MAKE_PEACE then return "Peace Treaty" end
  if st==DealAgreementTypes.ALLIANCE then local a=GameInfo.Alliances and GameInfo.Alliances[vt] or nil;return (a and a.AllianceType) or (i.GetValueTypeNameID and i:GetValueTypeNameID()) or "Alliance" end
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
 if DealItemTypes.CAPTIVE and t==DealItemTypes.CAPTIVE then
  local nm=(i.GetValueTypeNameID and i:GetValueTypeNameID()) or ("Spy #"..tostring(vt))
  return "Captured Spy: "..tostring(nm)
 end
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
"#;

const ENACTED_ITEMS_LUA: &str = r#"local function CivAIEnactedItems(a,b)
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
"#;

const DETECT_VICTORY_LUA: &str = r#"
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
"#;

const CONGRESS_OBSERVE_LUA: &str = r#"
local proposals = wc:GetProposals(actorID)
local emergencies = Game.GetEmergencyManager()
local result = {favor=player:GetFavor(), costs=wc:GetVotesandFavorCost(actorID),
  leader=Locale.Lookup(PlayerConfigurations[actorID]:GetLeaderName()),
  agenda=CivAIArray(), discussions=CivAIArray(), review=wc:GetReview(actorID)}
for _, category in pairs(proposals and proposals.Proposals or {}) do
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
"#;

const CONGRESS_PROPOSALS_LUA: &str = r#"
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
    local info=GameInfo.Emergencies_XP2 and GameInfo.Emergencies_XP2[e.EmergencyType] or nil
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
"#;

const HUMAN_SIDE_SESSION_LUA: &str = r#"if ContextPtr:IsHidden() or ms_SelectedPlayer==nil then print('CIVAI_NO_SESSION') return end
local s=DiplomacyManager.FindOpenSessionID(Game.GetLocalPlayer(),ms_SelectedPlayer:GetID())
local info=s and DiplomacyManager.GetSessionInfo(s)
print('CIVAI_SESSION|'..tostring(s)..'|'..tostring(info and info.FromPlayer)..'|'..tostring(info and info.ToPlayer))
print('CIVAI_SESSION_TEXT|'..tostring(Controls.LeaderResponseText:GetText()))
print('CIVAI_SESSION_REASON|'..tostring(Controls.LeaderReasonText:GetText()))"#;

const HUMAN_SIDE_DEAL_LUA: &str = r#"if ContextPtr:IsHidden() or ms_OtherPlayer==nil or ms_LocalPlayer==nil then print('CIVAI_NO_DEAL') return end
local lid,oid=ms_LocalPlayer:GetID(),ms_OtherPlayer:GetID()
local sid=DiplomacyManager.FindOpenSessionID(lid,oid)
print('CIVAI_DEAL|'..tostring(sid or -1)..'|'..tostring(oid)..'|'..tostring(lid))"#;

const HUMAN_MODAL_POPUP_CONTEXTS: &[&str] = &[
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
];

const HUMAN_SIDE_POPUP_LUA: &str = r#"local queued = UIManager:IsInPopupQueue(ContextPtr)
local visible = not ContextPtr:IsHidden()
if queued or visible then
  print("CIVAI_POPUP|open|" .. tostring(queued) .. "|" .. tostring(visible))
else
  print("CIVAI_POPUP|closed")
end"#;

#[derive(Debug, Clone, Copy)]
pub struct SnapshotOptions<'a> {
    pub for_interrupt: bool,
    pub snap_mode: &'a str,
    pub delta_map: bool,
    pub known_map_seq: u64,
}

impl<'a> Default for SnapshotOptions<'a> {
    fn default() -> Self {
        Self {
            for_interrupt: false,
            snap_mode: "full_w1",
            delta_map: false,
            known_map_seq: 0,
        }
    }
}

#[derive(Default)]
struct PlayerMapMirror {
    gid_key: String,
    gc_seq: u64,
    gc_plots: BTreeMap<i64, Value>,
    merged_seq: u64,
    min_valid_seq: u64,
    merged_plots: BTreeMap<i64, Value>,
    xy_to_idx: HashMap<(i64, i64), i64>,
    city_enriched_idxs: HashSet<i64>,
    plot_seq: HashMap<i64, u64>,
    found_sites: Option<Value>,
}

static LAST_PROPERTY_RAW: OnceLock<Mutex<HashMap<(String, String), (Option<String>, String)>>> =
    OnceLock::new();
static TRADE_CATALOG_CACHE: OnceLock<Mutex<HashMap<(String, i64), Value>>> = OnceLock::new();
static MAP_MIRROR_CACHE: OnceLock<Mutex<HashMap<i32, PlayerMapMirror>>> = OnceLock::new();
static GW_MOVES_CACHE: OnceLock<Mutex<HashMap<(String, i64, i64, String), Value>>> = OnceLock::new();

fn prop_cache() -> &'static Mutex<HashMap<(String, String), (Option<String>, String)>> {
    LAST_PROPERTY_RAW.get_or_init(|| Mutex::new(HashMap::new()))
}

fn catalog_cache() -> &'static Mutex<HashMap<(String, i64), Value>> {
    TRADE_CATALOG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn map_mirror_cache() -> &'static Mutex<HashMap<i32, PlayerMapMirror>> {
    MAP_MIRROR_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gw_moves_cache() -> &'static Mutex<HashMap<(String, i64, i64, String), Value>> {
    GW_MOVES_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn clear_property_cache() {
    prop_cache().lock().unwrap().clear();
    map_mirror_cache().lock().unwrap().clear();
    gw_moves_cache().lock().unwrap().clear();
}

pub fn lua_text(name: &str) -> Result<&'static str, String> {
    read_asset_text(&format!("lua_ops/{name}"))
}

pub fn lua_string(value: &str) -> String {
    serde_json::to_string(value).unwrap()
}

pub fn req_i64(val: Option<&Value>, name: &str) -> Result<i64, String> {
    match val {
        Some(v) if v.is_i64() => Ok(v.as_i64().unwrap()),
        Some(v) if v.is_u64() => Ok(v.as_u64().unwrap() as i64),
        _ => Err(format!("{name} must be an integer")),
    }
}

pub fn req_i32(val: Option<&Value>, name: &str) -> Result<i32, String> {
    Ok(req_i64(val, name)? as i32)
}

pub fn req_str<'a>(val: Option<&'a Value>, name: &str) -> Result<&'a str, String> {
    val.and_then(|v| v.as_str())
        .ok_or_else(|| format!("{name} must be a string"))
}

pub fn read_blob(lines: &[String]) -> Result<Value, String> {
    let blobs: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("CIVAI_JSON|"))
        .collect();
    if blobs.len() != 1 {
        return Err(format!("Expected 1 CIVAI_JSON line, got {}", blobs.len()));
    }
    serde_json::from_str(blobs[0]).map_err(|e| format!("Invalid CIVAI_JSON payload: {e}"))
}

fn strip_json_print(src: &str, marker: &str) -> Result<String, String> {
    let idx = src
        .rfind(marker)
        .ok_or_else(|| format!("Missing {marker} in Lua script"))?;
    Ok(format!("{}\nreturn out\n", &src[..idx]))
}

pub fn ui_turn_lua(turn: i64, human: i64) -> String {
    format!(
        "(Game.GetCurrentGameTurn()=={turn} or (Game.GetCurrentGameTurn()=={} and (not Players[{human}] or not Players[{human}]:IsTurnActive())))",
        turn - 1
    )
}

pub fn guard_lua(game_id: &str, human: i64) -> Result<String, String> {
    if game_id.is_empty() {
        return Err("Marked game_id and integer human player required".to_string());
    }
    Ok(format!(
        "assert(Game:GetProperty(\"CIVAI_TEST_ID\")=={},\"Wrong save state scope\");assert(Game.GetLocalPlayer()=={human},\"Human changed\");assert(not GameConfiguration.IsAnyMultiplayer(),\"Single player only\");",
        lua_string(game_id)
    ))
}

fn valid_write_prop_key(key: &str) -> Result<String, String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^CIVAI_(?:MEMORY_V1_PLAYER_\d+|DIPLOMACY_V1|DEAL_JOURNAL_V1)$").unwrap()
    });
    if !re.is_match(key) {
        return Err(format!("Forbidden save property key: {key:?}"));
    }
    Ok(lua_string(key))
}

fn valid_read_prop_key(key: &str) -> Result<String, String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^CIVAI_(?:MEMORY_V1_PLAYER_\d+|DIPLOMACY_V1|DEAL_JOURNAL_V1|ACTION_[A-Za-z0-9_.-]{1,96})$").unwrap()
    });
    if !re.is_match(key) {
        return Err(format!("Forbidden save property key: {key:?}"));
    }
    Ok(lua_string(key))
}

pub fn game_context(t: &mut dyn TunerExec) -> Result<Value, String> {
    let ser = lua_text("serialization.lua")?;
    let code = format!(
        r#"{ser}
local is_mp = GameConfiguration.IsAnyMultiplayer() and true or false
assert(not is_mp, "Single player only")
local okRs, rsVal = pcall(function() return GameConfiguration.GetValue("RULESET") end)
local ruleset = (okRs and type(rsVal)=="string" and rsVal~="") and rsVal or nil
local okAp, apVal = pcall(function() return AutoplayManager and AutoplayManager.IsActive() end)
local autoplay_active = (okAp and apVal) and true or false
local local_p = Game.GetLocalPlayer()
local origin_human_id = nil
if not autoplay_active and type(local_p)=="number" and local_p>=0 and local_p<62 then
 origin_human_id = local_p
else
 local okRp, rpVal = pcall(function() return AutoplayManager and AutoplayManager.GetReturnAsPlayer and AutoplayManager.GetReturnAsPlayer() or nil end)
 if okRp and type(rpVal)=="number" and rpVal>=0 and rpVal<62 then
  origin_human_id = rpVal
 elseif Players[0] and Players[0]:IsMajor() then
  origin_human_id = 0
 end
end
local okDiff, diffVal = pcall(function()
 local cid = origin_human_id or 0
 local cfg = PlayerConfigurations[cid] or PlayerConfigurations[0]
 local hid = cfg and cfg.GetHandicapTypeID and cfg:GetHandicapTypeID() or nil
 if hid ~= nil and GameInfo and GameInfo.Difficulties then
  local row = GameInfo.Difficulties[hid]
  if row and row.DifficultyType then return row.DifficultyType end
  for r in GameInfo.Difficulties() do
   if r.Hash == hid or r.Index == hid or r.DifficultyType == hid then return r.DifficultyType end
  end
 end
 local gh = GameConfiguration and GameConfiguration.GetValue and GameConfiguration.GetValue("GAME_HANDICAP") or nil
 if type(gh)=="string" and gh~="" then return gh end
 if gh ~= nil and GameInfo and GameInfo.Difficulties then
  local row = GameInfo.Difficulties[gh]
  if row and row.DifficultyType then return row.DifficultyType end
 end
 return nil
end)
local difficulty = (okDiff and type(diffVal)=="string" and diffVal~="") and diffVal or nil
local s={{game_id=Game:GetProperty("CIVAI_TEST_ID"),turn=Game.GetCurrentGameTurn(),human=local_p,autoplay_active=autoplay_active,origin_human_id=origin_human_id,difficulty=difficulty,is_multiplayer=is_mp,ruleset=ruleset,players=CivAIArray()}}
for id=0,61 do local p=Players[id];if p and p:IsMajor() then
 local cfg=PlayerConfigurations[id]
 table.insert(s.players,{{id=id,human=p:IsHuman(),active=p:IsTurnActive(),alive=p:IsAlive(),score=p.GetScore and p:GetScore() or 0,civ=cfg and cfg:GetCivilizationTypeName() or nil,leader=cfg and cfg:GetLeaderTypeName() or nil}})
end end
print("CIVAI_JSON|"..CivAIEncode(s))
"#
    );
    let lines = t.execute_gc(&code)?;
    read_blob(&lines)
}

pub fn mark_session(
    t: &mut dyn TunerExec,
    game_id: &str,
    map_mode: &str,
    quick_anim: bool,
) -> Result<Value, String> {
    static GID_RE: OnceLock<Regex> = OnceLock::new();
    let gid_re = GID_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_.:-]+$").unwrap());
    if game_id.is_empty() || !gid_re.is_match(game_id) {
        return Err("Invalid game_id marker".to_string());
    }
    if !matches!(map_mode, "live" | "terrain" | "none" | "fog") {
        return Err(format!("Invalid map_mode: {map_mode:?}"));
    }
    let mut gc_lua = vec![
        r#"assert(not GameConfiguration.IsAnyMultiplayer(), "Single player only")"#.to_string(),
        r#"local cur = Game:GetProperty("CIVAI_TEST_ID")"#.to_string(),
        format!(
            r#"if not cur or cur == "" then Game:SetProperty("CIVAI_TEST_ID", {}) end"#,
            lua_string(game_id)
        ),
        "local p0 = Game.GetLocalPlayer()".to_string(),
        "local pv = PlayersVisibility[p0]".to_string(),
    ];
    if map_mode == "live" || map_mode == "terrain" {
        gc_lua.push(
            r#"if pv and not Game:GetProperty("CIVAI_HUMAN_PLOTS_REVEALED") then pv:RevealAllPlots(); Game:SetProperty("CIVAI_HUMAN_PLOTS_REVEALED", 1); print("CIVAI_DID_REVEAL=1") end"#.to_string(),
        );
    }
    if map_mode == "live" {
        gc_lua.push(
            r#"if pv and not Game:GetProperty("CIVAI_HUMAN_LIVE_VISION") then for i = 0, Map.GetPlotCount() - 1 do pv:ChangeVisibilityCount(i, 1) end; Game:SetProperty("CIVAI_HUMAN_LIVE_VISION", 1) end"#.to_string(),
        );
    }
    gc_lua.push(r#"print("FINAL_GID=" .. tostring(Game:GetProperty("CIVAI_TEST_ID")))"#.to_string());
    let out = t.execute_gc(&gc_lua.join("\n"))?;
    let did_reveal = out.iter().any(|l| l.trim() == "CIVAI_DID_REVEAL=1");
    let final_gid = out
        .iter()
        .find_map(|l| l.strip_prefix("FINAL_GID=").map(|s| s.trim().to_string()))
        .unwrap_or_else(|| game_id.to_string());

    if map_mode == "live" || map_mode == "terrain" {
        // RevealAllPlots fires async Events.NaturalWonderRevealed into InGame which acquires
        // PopupManager event locks (UI.ReferenceCurrentEvent). Never use raw DequeuePopup here,
        // which hides the UI while leaking the event lock and freezing GameCore->InGame sync!
        // Instead unlock cleanly via NaturalWonderPopup's own OnLocalPlayerTurnEnd / OnClose.
        let rounds = if did_reveal { 3 } else { 1 };
        for _ in 0..rounds {
            if did_reveal {
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
            let _ = t.execute(
                r#"if type(OnLocalPlayerTurnEnd)=="function" then pcall(OnLocalPlayerTurnEnd) end
for _=1,16 do
 if (not ContextPtr:IsHidden()) or UIManager:IsInPopupQueue(ContextPtr) then
  if type(OnClose)=="function" then pcall(OnClose) elseif type(Close)=="function" then pcall(Close) else break end
 else
  break
 end
end"#,
                "NaturalWonderPopup",
            );
        }
    }
    if quick_anim {
        let _ = t.execute(
            r#"UserConfiguration.SetValue("QuickCombat", 1); UserConfiguration.SetValue("QuickMovement", 1)"#,
            "InGame",
        )?;
    }
    Ok(json!({"game_id": final_gid}))
}

/// Enable or disable Civ 6's official built-in Autoplay Observer seat (`PlayerTypes.OBSERVER` = 1000).
/// Locally initiated by the user selecting 看海模式; cleanly restores `return_player` when stopped.
pub fn set_observer_mode(
    t: &mut dyn TunerExec,
    enable: bool,
    return_player: i32,
) -> Result<Value, String> {
    let rp = if (0..62).contains(&return_player) {
        return_player
    } else {
        0
    };
    let code = if enable {
        format!(
            r#"assert(not GameConfiguration.IsAnyMultiplayer(), "Single player only")
assert(AutoplayManager, "AutoplayManager unavailable")
if not AutoplayManager.IsActive() then
 AutoplayManager.SetReturnAsPlayer({rp})
 AutoplayManager.SetObserveAsPlayer(PlayerTypes.OBSERVER or 1000)
 AutoplayManager.SetTurns(-1)
 AutoplayManager.SetActive(true)
end
print("CIVAI_OBS|"..tostring(AutoplayManager.IsActive()).."|"..tostring(Game.GetLocalPlayer()))"#
        )
    } else {
        r#"if AutoplayManager and AutoplayManager.IsActive() then
 AutoplayManager.SetActive(false)
end
print("CIVAI_OBS|"..tostring((AutoplayManager and AutoplayManager.IsActive()) or false).."|"..tostring(Game.GetLocalPlayer()))"#
            .to_string()
    };
    let lines = t.execute_gc(&code)?;
    // Guard against Firaxis's DiplomacyActionView.lua Observer Mode bug:
    // clicking a leader portrait while Game.GetLocalPlayer()==-1 calls BulkHide(true,"Diplomacy")
    // before SetupPlayers() fails, permanently hiding HUD/CityBanners/UnitFlags ("fake screenshot mode").
    let ui_guard_lua = if enable {
        r#"pcall(function()
 local function recover_stuck_bulkhide()
  local hud = ContextPtr:LookUpControl("/InGame/HUD")
  local wvc = ContextPtr:LookUpControl("/InGame/WorldViewControls")
  local diplo = ContextPtr:LookUpControl("/InGame/Diplomacy/DiplomacyActionView")
  local endm = ContextPtr:LookUpControl("/InGame/EndGameMenu")
  local nw = ContextPtr:LookUpControl("/InGame/NaturalWonderPopup")
  local wb = ContextPtr:LookUpControl("/InGame/WonderBuiltPopup")
  local suk = ExposedMembers and ExposedMembers.Suk_IsScreenshotMode
  if ((hud and hud:IsHidden()) or (wvc and wvc:IsHidden()))
     and (not diplo or diplo:IsHidden())
     and (not endm or endm:IsHidden())
     and (not nw or nw:IsHidden())
     and (not wb or wb:IsHidden())
     and not suk then
   if LuaEvents and LuaEvents.DiplomacyActionView_ShowIngameUI then
    LuaEvents.DiplomacyActionView_ShowIngameUI()
   end
  end
 end
 recover_stuck_bulkhide()
 if not _G.__civai_obs_bulkhide_guard and Events and Events.UIIdle then
  _G.__civai_obs_bulkhide_guard = true
  Events.UIIdle.Add(function()
   if AutoplayManager and AutoplayManager.IsActive and AutoplayManager.IsActive() then
    pcall(recover_stuck_bulkhide)
   end
  end)
 end
end)"#
    } else {
        r#"pcall(function()
 local hud = ContextPtr:LookUpControl("/InGame/HUD")
 local wvc = ContextPtr:LookUpControl("/InGame/WorldViewControls")
 local diplo = ContextPtr:LookUpControl("/InGame/Diplomacy/DiplomacyActionView")
 local endm = ContextPtr:LookUpControl("/InGame/EndGameMenu")
 local nw = ContextPtr:LookUpControl("/InGame/NaturalWonderPopup")
 local wb = ContextPtr:LookUpControl("/InGame/WonderBuiltPopup")
 local suk = ExposedMembers and ExposedMembers.Suk_IsScreenshotMode
 if ((hud and hud:IsHidden()) or (wvc and wvc:IsHidden()))
    and (not diplo or diplo:IsHidden())
    and (not endm or endm:IsHidden())
    and (not nw or nw:IsHidden())
    and (not wb or wb:IsHidden())
    and not suk then
  if LuaEvents and LuaEvents.DiplomacyActionView_ShowIngameUI then
   LuaEvents.DiplomacyActionView_ShowIngameUI()
  end
 end
end)"#
    };
    let _ = t.execute(ui_guard_lua, "InGame");
    let (active, local_p) = lines
        .iter()
        .find_map(|l| l.strip_prefix("CIVAI_OBS|"))
        .map(|rest| {
            let mut parts = rest.split('|');
            let act = parts.next() == Some("true");
            let lp = parts.next().and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(-1);
            (act, lp)
        })
        .unwrap_or((enable, if enable { 1000 } else { rp }));
    Ok(json!({"active": active, "local_player": local_p, "return_player": rp}))
}

pub fn detect_game_victory(
    t: &mut dyn TunerExec,
    controlled_players: &[i32],
    human: i32,
) -> Result<Value, String> {
    let ctrl: HashSet<i32> = controlled_players.iter().copied().collect();
    let ser = lua_text("serialization.lua")?;
    let code = format!(
        "{ser}\n{}",
        DETECT_VICTORY_LUA.replace("{human}", &human.to_string())
    );
    let lines = t.execute(&code, "InGame")?;
    let raw = lines
        .iter()
        .find_map(|l| l.strip_prefix("CIVAI_VICTORY|"));
    let Some(raw) = raw else {
        return Ok(Value::Null);
    };
    if raw == "NONE" {
        return Ok(Value::Null);
    }
    let mut data: Value =
        serde_json::from_str(raw).map_err(|e| format!("Invalid victory JSON: {e}"))?;
    let mut winners = Vec::new();
    let mut winner_ids = Vec::new();
    let mut ext_won = false;
    if let Some(arr) = data.get("winners").and_then(|v| v.as_array()) {
        for w in arr {
            if let Some(mut wo) = w.as_object().cloned() {
                let pid = wo.get("id").and_then(|v| v.as_i64()).map(|n| n as i32);
                let is_ext = pid.map(|p| ctrl.contains(&p)).unwrap_or(false);
                let is_hum = pid == Some(human);
                if is_ext {
                    ext_won = true;
                }
                if let Some(p) = pid {
                    winner_ids.push(json!(p));
                }
                wo.insert("is_external_ai".into(), json!(is_ext));
                wo.insert("is_human".into(), json!(is_hum));
                winners.push(Value::Object(wo));
            }
        }
    }
    if let Some(obj) = data.as_object_mut() {
        obj.insert("winners".into(), Value::Array(winners));
        obj.insert("winner_ids".into(), Value::Array(winner_ids));
        obj.insert("external_ai_won".into(), json!(ext_won));
    }
    Ok(data)
}

pub fn scoreboard_stats(
    t: &mut dyn TunerExec,
    controlled_players: &[i32],
    _human: i32,
) -> Result<Value, String> {
    let ctrl: HashSet<i32> = controlled_players.iter().copied().collect();
    let ser = lua_text("serialization.lua")?;
    let code = format!(
        r#"{ser}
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
    table.insert(rows, {{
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
      victory_progress = {{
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
      }}
    }})
  end
end
print("CIVAI_JSON|"..CivAIEncode(rows))
"#
    );
    let mut rows = read_blob(&t.execute(&code, "InGame")?)?;
    if let Some(arr) = rows.as_array_mut() {
        for r in arr {
            if let Some(obj) = r.as_object_mut() {
                let is_ext = obj
                    .get("id")
                    .and_then(|v| v.as_i64())
                    .map(|id| ctrl.contains(&(id as i32)))
                    .unwrap_or(false);
                obj.insert("is_external_ai".into(), json!(is_ext));
            }
        }
    }
    Ok(rows)
}

pub fn human_side_status(t: &mut dyn TunerExec) -> Result<Value, String> {
    let mut session: Option<Map<String, Value>> = None;
    for line in t.execute(HUMAN_SIDE_SESSION_LUA, "DiplomacyActionView")? {
        if let Some((tag, value)) = line.split_once('|') {
            if tag == "CIVAI_SESSION" {
                let parts: Vec<&str> = value.split('|').collect();
                if parts.len() == 3 {
                    if let (Ok(sid), Ok(from), Ok(to)) = (
                        parts[0].parse::<i64>(),
                        parts[1].parse::<i64>(),
                        parts[2].parse::<i64>(),
                    ) {
                        let mut m = Map::new();
                        m.insert("session".into(), json!(sid));
                        m.insert("from".into(), json!(from));
                        m.insert("to".into(), json!(to));
                        session = Some(m);
                    }
                }
            } else if tag == "CIVAI_SESSION_TEXT" {
                if let Some(ref mut m) = session {
                    m.insert("leader_text".into(), json!(value));
                }
            } else if tag == "CIVAI_SESSION_REASON" {
                if let Some(ref mut m) = session {
                    m.insert(
                        "reason_text".into(),
                        if value == "nil" { Value::Null } else { json!(value) },
                    );
                }
            }
        }
    }

    if session.is_none() {
        let open_lua = r#"local h=Game.GetLocalPlayer()
if h>=0 and h<62 then
  for i=0,61 do
    if i~=h then
      local sid=DiplomacyManager.FindOpenSessionID(h,i)
      if sid then print("CIVAI_OPEN_SESSION|"..tostring(sid).."|"..tostring(i).."|"..tostring(h)); break end
    end
  end
end"#;
        if let Ok(lines) = t.execute(open_lua, "InGame") {
            for line in lines {
                if let Some((tag, value)) = line.split_once('|') {
                    if tag == "CIVAI_OPEN_SESSION" {
                        let parts: Vec<&str> = value.split('|').collect();
                        if parts.len() == 3 {
                            if let (Ok(sid), Ok(from), Ok(to)) = (
                                parts[0].parse::<i64>(),
                                parts[1].parse::<i64>(),
                                parts[2].parse::<i64>(),
                            ) {
                                let mut m = Map::new();
                                m.insert("session".into(), json!(sid));
                                m.insert("from".into(), json!(from));
                                m.insert("to".into(), json!(to));
                                m.insert("source".into(), json!("engine_open"));
                                session = Some(m);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut deal: Option<Value> = None;
    for line in t.execute(HUMAN_SIDE_DEAL_LUA, "DiplomacyDealView")? {
        if let Some((tag, value)) = line.split_once('|') {
            if tag == "CIVAI_DEAL" {
                let parts: Vec<&str> = value.split('|').collect();
                if parts.len() == 3 {
                    if let (Ok(sid), Ok(from), Ok(to)) = (
                        parts[0].parse::<i64>(),
                        parts[1].parse::<i64>(),
                        parts[2].parse::<i64>(),
                    ) {
                        deal = Some(json!({"kind": "deal", "session": sid, "from": from, "to": to}));
                        break;
                    }
                }
            }
        }
    }

    let mut popup: Option<Value> = None;
    let avail: HashSet<String> = t.states().values().cloned().collect();
    for &ctx in HUMAN_MODAL_POPUP_CONTEXTS {
        if !avail.contains(ctx) {
            continue;
        }
        let Ok(lines) = t.execute(HUMAN_SIDE_POPUP_LUA, ctx) else {
            continue;
        };
        for line in lines {
            if line.starts_with("CIVAI_POPUP|open|") {
                let parts: Vec<&str> = line.split('|').collect();
                popup = Some(json!({
                    "kind": "popup",
                    "context": ctx,
                    "queued": parts.get(2).map(|&s| s == "true").unwrap_or(false),
                    "visible": parts.get(3).map(|&s| s == "true").unwrap_or(false),
                }));
                break;
            }
        }
        if popup.is_some() {
            break;
        }
    }

    Ok(json!({
        "session": session.map(Value::Object).unwrap_or(Value::Null),
        "deal": deal.unwrap_or(Value::Null),
        "popup": popup.unwrap_or(Value::Null),
    }))
}

pub fn memory_get(
    t: &mut dyn TunerExec,
    game_id: &str,
    human: i64,
    key: &str,
) -> Result<Value, String> {
    let name = valid_read_prop_key(key)?;
    let guard = guard_lua(game_id, human)?;
    let cached = prop_cache()
        .lock()
        .unwrap()
        .get(&(game_id.to_string(), key.to_string()))
        .cloned();
    if let Some((cached_raw, cached_nonce)) = cached {
        let probe = format!(
            "{guard}local cur=Game:GetProperty({name});local lc=CIVAI_PROP_LAST and CIVAI_PROP_LAST[{name}] or nil;if lc and lc.sig=={} and cur==lc.v then print(\"CIVAI_PROP_HIT\") else print(\"CIVAI_PROP_MISS\") end",
            lua_string(&cached_nonce)
        );
        if t.execute_gc(&probe)?.iter().any(|l| l == "CIVAI_PROP_HIT") {
            return Ok(cached_raw.map(Value::String).unwrap_or(Value::Null));
        }
        prop_cache()
            .lock()
            .unwrap()
            .remove(&(game_id.to_string(), key.to_string()));
    }
    let nonce = Uuid::new_v4().simple().to_string()[..16].to_string();
    let ser = lua_text("serialization.lua")?;
    let script = format!(
        "{guard}{ser}\nlocal cur=Game:GetProperty({name});CIVAI_PROP_LAST=CIVAI_PROP_LAST or {{}};CIVAI_PROP_LAST[{name}]={{v=cur,sig={}}};print(\"CIVAI_JSON|\"..CivAIEncode({{value=cur}}))",
        lua_string(&nonce)
    );
    let blob = read_blob(&t.execute_gc(&script)?)?;
    let val = blob.get("value").cloned().unwrap_or(Value::Null);
    let opt_str = match &val {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return Err("Unexpected save property type".to_string()),
    };
    prop_cache()
        .lock()
        .unwrap()
        .insert((game_id.to_string(), key.to_string()), (opt_str, nonce));
    Ok(val)
}

/// Probe and fetch multiple allowlisted save-property keys in ONE `GameCore_Tuner` round-trip.
/// Cache hits return only `{hit=true}` (zero payload re-serialization); misses fetch and re-arm
/// `CIVAI_PROP_LAST` atomically inside the same Lua call.
pub fn memory_get_multi(
    t: &mut dyn TunerExec,
    game_id: &str,
    human: i64,
    keys: &[&str],
) -> Result<Map<String, Value>, String> {
    if keys.is_empty() {
        return Ok(Map::new());
    }
    let guard = guard_lua(game_id, human)?;
    let ser = lua_text("serialization.lua")?;
    let mut key_specs: Vec<(String, String, Option<(Option<String>, String)>, String)> = Vec::new();
    {
        let cache = prop_cache().lock().unwrap();
        for &k in keys {
            let quoted = valid_read_prop_key(k)?;
            let cached = cache.get(&(game_id.to_string(), k.to_string())).cloned();
            let new_nonce = Uuid::new_v4().simple().to_string()[..16].to_string();
            key_specs.push((k.to_string(), quoted, cached, new_nonce));
        }
    }
    let mut lua = format!("{guard}{ser}\nCIVAI_PROP_LAST=CIVAI_PROP_LAST or {{}}\nlocal out={{}}\n");
    for (k, quoted, cached, new_nonce) in &key_specs {
        let k_q = lua_string(k);
        let new_n = lua_string(new_nonce);
        if let Some((_, ref cached_nonce)) = cached {
            let old_n = lua_string(cached_nonce);
            lua.push_str(&format!(
                "do local cur=Game:GetProperty({quoted}); local lc=CIVAI_PROP_LAST[{quoted}]; if lc and lc.sig=={old_n} and cur==lc.v then out[{k_q}]={{hit=true}} else CIVAI_PROP_LAST[{quoted}]={{v=cur,sig={new_n}}}; out[{k_q}]={{hit=false,value=cur}} end end\n"
            ));
        } else {
            lua.push_str(&format!(
                "do local cur=Game:GetProperty({quoted}); CIVAI_PROP_LAST[{quoted}]={{v=cur,sig={new_n}}}; out[{k_q}]={{hit=false,value=cur}} end\n"
            ));
        }
    }
    lua.push_str(r#"print("CIVAI_JSON|"..CivAIEncode(out))"#);
    let blob = read_blob(&t.execute_gc(&lua)?)?;
    let obj = blob
        .as_object()
        .ok_or_else(|| "Invalid memory_get_multi payload".to_string())?;
    let mut res = Map::new();
    let mut cache = prop_cache().lock().unwrap();
    for (k, _, cached, new_nonce) in key_specs {
        let Some(entry) = obj.get(&k).and_then(|v| v.as_object()) else {
            continue;
        };
        if entry.get("hit").and_then(|v| v.as_bool()) == Some(true) {
            if let Some((cached_raw, _)) = cached {
                res.insert(k, cached_raw.map(Value::String).unwrap_or(Value::Null));
            }
        } else {
            let val = entry.get("value").cloned().unwrap_or(Value::Null);
            let opt_str = match &val {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                _ => return Err("Unexpected save property type".to_string()),
            };
            cache.insert((game_id.to_string(), k.clone()), (opt_str, new_nonce));
            res.insert(k, val);
        }
    }
    Ok(res)
}

pub fn memory_cas_set(
    t: &mut dyn TunerExec,
    game_id: &str,
    human: i64,
    key: &str,
    previous: Option<&str>,
    value: &Value,
    nonhuman_player: Option<i64>,
) -> Result<Value, String> {
    let name = valid_write_prop_key(key)?;
    let guard = guard_lua(game_id, human)?;
    let extra_guard = if let Some(p) = nonhuman_player {
        if p == human {
            return Err("Refusing to write human player memory".to_string());
        }
        format!(r#"assert(Players[{p}] and not Players[{p}]:IsHuman(),"Nonhuman memory only");"#)
    } else {
        String::new()
    };
    let raw = match value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).map_err(|e| format!("serialize memory value: {e}"))?,
    };
    let quoted = lua_string(&raw);
    let new_nonce = Uuid::new_v4().simple().to_string()[..16].to_string();

    let cached = prop_cache()
        .lock()
        .unwrap()
        .get(&(game_id.to_string(), key.to_string()))
        .cloned();
    if let (Some((cached_raw, cached_nonce)), Some(prev_s)) = (cached, previous) {
        if cached_raw.as_deref() == Some(prev_s) && prev_s.len() > HALF_CAS_MIN_BYTES {
            let half_script = format!(
                "{guard}{extra_guard}local cur=Game:GetProperty({name});local lc=CIVAI_PROP_LAST and CIVAI_PROP_LAST[{name}] or nil;if lc and lc.sig=={} then assert(cur==lc.v,\"Concurrent save-state update\");local nxt={quoted};Game:SetProperty({name},nxt);assert(Game:GetProperty({name})==nxt,\"Save-state readback mismatch\");CIVAI_PROP_LAST[{name}]={{v=nxt,sig={}}};print(\"CIVAI_SET|OK\") else print(\"CIVAI_SET|NEED_PRIOR\") end",
                lua_string(&cached_nonce),
                lua_string(&new_nonce)
            );
            let lines = t.execute_gc(&half_script)?;
            if lines.iter().any(|l| l == "CIVAI_SET|OK") {
                prop_cache()
                    .lock()
                    .unwrap()
                    .insert((game_id.to_string(), key.to_string()), (Some(raw.clone()), new_nonce));
                return Ok(Value::String(raw));
            }
            if !lines.iter().any(|l| l == "CIVAI_SET|NEED_PRIOR") {
                return Err("Missing save-state CAS readback".to_string());
            }
            prop_cache()
                .lock()
                .unwrap()
                .remove(&(game_id.to_string(), key.to_string()));
        }
    }

    let prior = match previous {
        None => "nil".to_string(),
        Some(p) => lua_string(p),
    };
    let script = format!(
        "{guard}{extra_guard}local cur=Game:GetProperty({name});assert(cur=={prior},\"Concurrent save-state update\");local nxt={quoted};Game:SetProperty({name},nxt);assert(Game:GetProperty({name})==nxt,\"Save-state readback mismatch\");CIVAI_PROP_LAST=CIVAI_PROP_LAST or {{}};CIVAI_PROP_LAST[{name}]={{v=nxt,sig={}}};print('CIVAI_CAS|OK')",
        lua_string(&new_nonce)
    );
    let lines = t.execute_gc(&script)?;
    if !lines.iter().any(|l| l == "CIVAI_CAS|OK") {
        return Err("Missing save-state CAS confirmation".to_string());
    }
    prop_cache()
        .lock()
        .unwrap()
        .insert((game_id.to_string(), key.to_string()), (Some(raw.clone()), new_nonce));
    Ok(Value::String(raw))
}

fn sha256_16(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))[..16].to_string()
}

fn run_gc_snapshot(
    t: &mut dyn TunerExec,
    player: i32,
    snap_mode: &str,
    delta_base_seq: u64,
    include_core_res: bool,
) -> Result<Value, String> {
    let snap_src = lua_text("snapshot.lua")?;
    let sig = sha256_16(&format!("v2:{snap_src}"));
    let mode_lua = lua_string(snap_mode);
    let inc_res = if include_core_res { "true" } else { "false" };
    let call = format!(
        "if CIVAI_GC_H=={} then CIVAI_GC_SNAP({player},{mode_lua},{delta_base_seq},{inc_res}) else print(\"CIVAI_NEED_REG\") end",
        lua_string(&sig)
    );
    let mut lines = t.execute_gc(&call)?;
    if lines.iter().any(|l| l == "CIVAI_NEED_REG") {
        let reg = format!(
            "CIVAI_GC_SNAP=function(CIVAI_PLAYER,CIVAI_SNAP_MODE,CIVAI_DELTA_BASE_SEQ,CIVAI_INCLUDE_CORE_RES)\n{snap_src}\nend\nCIVAI_GC_H={}\nCIVAI_GC_SNAP({player},{mode_lua},{delta_base_seq},{inc_res})",
            lua_string(&sig)
        );
        lines = t.execute_gc(&reg)?;
    }
    read_blob(&lines)
}

fn strip_congress_print(src: &str) -> Result<String, String> {
    let marker = "print('CIVAI_JSON|'..CivAIEncode(";
    let idx = src
        .rfind(marker)
        .ok_or_else(|| "Missing congress CIVAI_JSON marker".to_string())?;
    let tail = src[idx + marker.len()..].trim();
    let expr = tail
        .strip_suffix("))")
        .ok_or_else(|| "Unexpected congress print suffix".to_string())?;
    Ok(format!("{}\nreturn {expr}\n", &src[..idx]))
}

struct InGameBundleResult {
    extra: Value,
    extended: Value,
    player_extra: Value,
    ui_resources: Option<Value>,
    congress_proposals: Option<Value>,
}

fn run_ingame_bundle(
    t: &mut dyn TunerExec,
    player: i32,
    snap_mode: &str,
    include_ui_res: bool,
    include_congress: bool,
    game_id: &str,
    human: i64,
    turn: i64,
) -> Result<InGameBundleResult, String> {
    let ser = lua_text("serialization.lua")?;
    let ig = lua_text("ingame_snapshot.lua")?;
    let cd = lua_text("city_details.lua")?;
    let ext = lua_text("extended_snapshot.lua")?;
    let esp = lua_text("espionage_snapshot.lua")?;
    let ps = lua_text("player_snapshot.lua")?;
    let mut bundle_src = String::from("v2:");
    bundle_src.push_str(ser);
    bundle_src.push_str(GREAT_WORK_SLOTS_LUA);
    bundle_src.push_str(ig);
    bundle_src.push_str(cd);
    bundle_src.push_str(ext);
    bundle_src.push_str(esp);
    bundle_src.push_str(ps);
    bundle_src.push_str(RESOURCE_LUA);
    bundle_src.push_str(CONGRESS_PROPOSALS_LUA);
    let sig = sha256_16(&bundle_src);
    let mode_lua = lua_string(snap_mode);
    let inc_res_b = if include_ui_res { "true" } else { "false" };
    let inc_cong_b = if include_congress { "true" } else { "false" };
    let gid_lua = if game_id.is_empty() {
        "nil".to_string()
    } else {
        lua_string(game_id)
    };
    let call = format!(
        "if CIVAI_IG_BUNDLE_H=={} then print(\"CIVAI_JSON|\"..CivAIEncode(CIVAI_IG_BUNDLE({player},{mode_lua},{inc_res_b},{inc_cong_b},{gid_lua},{human},{turn}))) else print(\"CIVAI_NEED_REG\") end",
        lua_string(&sig)
    );
    let mut lines = t.execute(&call, "InGame")?;
    if lines.iter().any(|l| l == "CIVAI_NEED_REG") {
        let marker = "print('CIVAI_JSON|'..CivAIEncode(out))";
        let res_body = strip_json_print(RESOURCE_LUA, r#"print("CIVAI_JSON|"..CivAIEncode(out))"#)?;
        let cong_body = strip_congress_print(CONGRESS_PROPOSALS_LUA)?;
        t.execute(
            &format!(
                "{ser}\n{GREAT_WORK_SLOTS_LUA}\nCIVAI_IG_RES=function(CIVAI_RESOURCE_PLAYER,CIVAI_RESOURCE_EXTENDED,CIVAI_RESOURCE_ALLOW_HUMAN)\n{res_body}end\nCIVAI_IG_CONGRESS=function(pid)\n{cong_body}end\nprint(\"CIVAI_REG_SER\")"
            ),
            "InGame",
        )?;
        t.execute(
            &format!(
                "CIVAI_IG_BASE=function(CIVAI_PLAYER,CIVAI_SNAP_MODE)\n{}end\nprint(\"CIVAI_REG_BASE\")",
                strip_json_print(ig, marker)?
            ),
            "InGame",
        )?;
        let details = format!("local CIVAI_CITY_DETAILS=(function()\n{cd}\nend)()\n");
        t.execute(
            &format!(
                "CIVAI_IG_EXT=function(CIVAI_PLAYER,CIVAI_SNAP_MODE)\n{details}{}end\nprint(\"CIVAI_REG_EXT\")",
                strip_json_print(ext, marker)?
            ),
            "InGame",
        )?;
        let spy_snap = format!("local CIVAI_ESPIONAGE=(function()\n{esp}\nend)()\n");
        t.execute(
            &format!(
                r#"CIVAI_IG_PLAYER=function(CIVAI_PLAYER,CIVAI_SNAP_MODE)
{spy_snap}{}end
CIVAI_IG_BUNDLE=function(pid,snapMode,incRes,incCong,expectedGid,human,turn)
 local c=os and os.clock; local t0=c and c()
 local a=CIVAI_IG_BASE(pid,snapMode); local t1=c and c()
 local b=CIVAI_IG_EXT(pid,snapMode); local t2=c and c()
 local d=CIVAI_IG_PLAYER(pid,snapMode); local t3=c and c()
 local r={{extra=a,extended=b,player=d}}
 local guardOk=(not GameConfiguration.IsAnyMultiplayer()) and (Game.GetLocalPlayer()==human) and (expectedGid==nil or Game:GetProperty("CIVAI_TEST_ID")==expectedGid)
 if incRes and guardOk then
  local curT=Game.GetCurrentGameTurn()
  if curT==turn or (curT==(turn-1) and (not Players[human] or not Players[human]:IsTurnActive())) then
   local okR,resVal=pcall(CIVAI_IG_RES,pid,true,false)
   if okR then r.ui_resources=resVal end
  end
 end
 if incCong and guardOk and expectedGid~=nil then
  local okC,congVal=pcall(CIVAI_IG_CONGRESS,pid)
  if okC then r.congress_proposals=congVal end
 end
 if c then local t4=c(); r.perf={{base_ms=math.floor((t1-t0)*1000),ext_ms=math.floor((t2-t1)*1000),player_ms=math.floor((t3-t2)*1000),tail_ms=math.floor((t4-t3)*1000)}} end
 return r
end
CIVAI_IG_BUNDLE_H={}
print("CIVAI_REG_ALL")"#,
                strip_json_print(ps, marker)?,
                lua_string(&sig)
            ),
            "InGame",
        )?;
        lines = t.execute(&call, "InGame")?;
    }
    let mut bundle = read_blob(&lines)?;
    let obj = bundle
        .as_object_mut()
        .ok_or_else(|| "InGame bundle not object".to_string())?;
    let mut extra = obj.remove("extra").unwrap_or(Value::Null);
    let extended = obj.remove("extended").unwrap_or(Value::Null);
    let player_extra = obj.remove("player").unwrap_or(Value::Null);
    let ui_resources = obj.remove("ui_resources").filter(|v| !v.is_null());
    let congress_proposals = obj.remove("congress_proposals").filter(|v| !v.is_null());
    if let (Some(perf), Some(eo)) = (obj.remove("perf"), extra.as_object_mut()) {
        // Section timings ride along with the base perf block; only ever logged, never sent to the brain.
        let mut merged = eo
            .remove("perf")
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if let Some(po) = perf.as_object() {
            for (k, v) in po {
                merged.insert(k.clone(), v.clone());
            }
        }
        eo.insert("perf".into(), Value::Object(merged));
    }
    Ok(InGameBundleResult {
        extra,
        extended,
        player_extra,
        ui_resources,
        congress_proposals,
    })
}

fn read_resource_bundle(
    t: &mut dyn TunerExec,
    state: &Value,
    actor: i32,
    extended: bool,
    allow_human: bool,
) -> Result<Value, String> {
    let human = req_i64(state.get("human_player_id"), "human")?;
    let turn = req_i64(state.get("turn"), "turn")?;
    let expected = match state.get("game_id").and_then(|v| v.as_str()) {
        Some(g) => lua_string(g),
        None => "nil".to_string(),
    };
    let turn_check = if extended {
        ui_turn_lua(turn, human)
    } else {
        format!("Game.GetCurrentGameTurn()=={turn}")
    };
    let guard = format!(
        "assert(Game:GetProperty(\"CIVAI_TEST_ID\")=={expected},\"Resource save changed\");assert({turn_check},\"Resource turn changed\");assert(Game.GetLocalPlayer()=={human},\"Human changed\");assert(not GameConfiguration.IsAnyMultiplayer(),\"Single player only\");"
    );
    let ctx = if extended { "InGame" } else { "GameCore_Tuner" };
    let ser = lua_text("serialization.lua")?;
    let sig = sha256_16(&format!("{ser}{RESOURCE_LUA}"));
    let ext_b = if extended { "true" } else { "false" };
    let allow_b = if allow_human { "true" } else { "false" };
    let call = format!(
        "{guard}if CIVAI_RES_H=={} then CIVAI_RES_READ({actor},{ext_b},{allow_b}) else print(\"CIVAI_NEED_REG\") end",
        lua_string(&sig)
    );
    let mut lines = t.execute(&call, ctx)?;
    if lines.iter().any(|l| l == "CIVAI_NEED_REG") {
        let reg = format!(
            "{ser}\nCIVAI_RES_READ=function(CIVAI_RESOURCE_PLAYER,CIVAI_RESOURCE_EXTENDED,CIVAI_RESOURCE_ALLOW_HUMAN)\n{RESOURCE_LUA}\nend\nCIVAI_RES_H={}\n{call}",
            lua_string(&sig)
        );
        lines = t.execute(&reg, ctx)?;
    }
    read_blob(&lines)
}

fn merge_resources(core: &Value, ui: &Value) -> Value {
    let mut left: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    if let Some(arr) = core.get("resources").and_then(|v| v.as_array()) {
        for r in arr {
            if let Some(o) = r.as_object() {
                if let Some(tp) = o.get("type").and_then(|v| v.as_str()) {
                    left.insert(tp.to_string(), o);
                }
            }
        }
    }
    let mut right: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(arr) = ui.get("resources").and_then(|v| v.as_array()) {
        for r in arr {
            if let Some(o) = r.as_object() {
                if let Some(tp) = o.get("type").and_then(|v| v.as_str()) {
                    right.insert(tp.to_string(), o);
                }
            }
        }
    }
    let mut inventory = Vec::new();
    for (name, a) in left {
        let Some(&b) = right.get(&name) else { continue };
        let mut row = Map::new();
        for &k in RESOURCE_META_KEYS {
            if let Some(v) = a.get(k) {
                row.insert(k.to_string(), v.clone());
            }
        }
        if let Some(v) = a.get("amount") {
            row.insert("amount".into(), v.clone());
        }
        if let Some(v) = b.get("amount") {
            row.insert("ui_amount".into(), v.clone());
        }
        if let Some(v) = a.get("revealed_by_tech") {
            row.insert("revealed_by_tech".into(), v.clone());
        }
        if let Some(v) = b.get("exported") {
            row.insert("exported".into(), v.clone());
        }
        if row.get("accumulates").and_then(|v| v.as_bool()).unwrap_or(false) {
            for &k in RESOURCE_FLOW_KEYS {
                if let Some(v) = b.get(k) {
                    row.insert(k.to_string(), v.clone());
                }
            }
        }
        let active = RESOURCE_ACTIVITY_KEYS.iter().any(|&k| {
            row.get(k)
                .and_then(|v| v.as_f64())
                .map(|n| n != 0.0)
                .unwrap_or(false)
        });
        if active {
            inventory.push(Value::Object(row));
        }
    }
    json!({
        "resource_inventory": inventory,
        "resource_inventory_complete_nonzero": true,
        "resource_inventory_sources": {
            "amount": "GameCore_Tuner ordinary resource getter",
            "ui_amount": "InGame UI cache resource getter (includes luxury imports)",
            "exported_and_flow_metadata": "InGame UI cache",
        },
    })
}

fn great_work_moves(
    t: &mut dyn TunerExec,
    state: &Value,
    snap_mode: &str,
) -> Result<Value, String> {
    if snap_mode == "offturn_spec" {
        return Ok(json!([]));
    }
    let has_work = state
        .get("great_work_slots")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .any(|s| s.get("work").and_then(|w| w.as_i64()).unwrap_or(-1) >= 0)
        })
        .unwrap_or(false);
    if !has_work {
        return Ok(json!([]));
    }
    let actor = req_i64(state.get("player_id"), "Great Work actor")?;
    let human = req_i64(state.get("human_player_id"), "human_player_id")?;
    let turn = state.get("turn").and_then(|v| v.as_i64()).unwrap_or(0);
    let gid = req_str(state.get("game_id"), "game_id")?;
    let slots_hash = sha256_16(
        &serde_json::to_string(state.get("great_work_slots").unwrap_or(&Value::Null))
            .unwrap_or_default(),
    );
    let cache_key = (gid.to_string(), actor, turn, slots_hash);
    if let Some(cached) = gw_moves_cache().lock().unwrap().get(&cache_key).cloned() {
        return Ok(cached);
    }
    let ser = lua_text("serialization.lua")?;
    let guard = guard_lua(gid, human)?;
    let code = format!(
        r#"{guard}{ser}{GREAT_WORK_SLOTS_LUA}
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
     local okGw,canGw=pcall(UI.CanStartPlayerOperation,{actor},PlayerOperations.MOVE_GREAT_WORK,params,true)
     if okGw and canGw==true then
      out[#out+1]={{source=s,destination=d}}
     end
    end
   end
  end
 end
end
print("CIVAI_JSON|"..CivAIEncode(out))"#
    );
    let res = read_blob(&t.execute(&code, "GreatWorksOverview")?)?;
    {
        let mut cache = gw_moves_cache().lock().unwrap();
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(cache_key, res.clone());
    }
    Ok(res)
}

const GC_AUTHORITATIVE_UNIT_KEYS: &[&str] = &[
    "spread_charges",
    "religious_heal_charges",
    "religion",
    "moves",
    "x",
    "y",
    "damage",
    "attacks_remaining",
    "build_charges",
];

fn merge_items_by_id(state_obj: &mut Map<String, Value>, key: &str, additions: &Value) {
    let mut by_id: HashMap<i64, Map<String, Value>> = HashMap::new();
    if let Some(arr) = additions.get(key).and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(o) = item.as_object() {
                if let Some(id) = o.get("id").and_then(|v| v.as_i64()) {
                    by_id.insert(id, o.clone());
                }
            }
        }
    }
    let protect_gc_unit = key == "units";
    if let Some(arr) = state_obj.get_mut(key).and_then(|v| v.as_array_mut()) {
        for item in arr {
            if let Some(o) = item.as_object_mut() {
                if let Some(id) = o.get("id").and_then(|v| v.as_i64()) {
                    if let Some(extra) = by_id.get(&id) {
                        for (ek, ev) in extra {
                            if protect_gc_unit
                                && GC_AUTHORITATIVE_UNIT_KEYS.contains(&ek.as_str())
                                && o.get(ek).map(|v| !v.is_null()).unwrap_or(false)
                            {
                                continue;
                            }
                            o.insert(ek.clone(), ev.clone());
                        }
                    }
                }
            }
        }
    }
}

/// Logs per-snapshot timing (GameCore part, InGame legality bundle, total incl. merge) to the client log
/// so soak runs can see where between-wave time goes. Never touches the state sent to the brain.
struct SnapTimer {
    t0: std::time::Instant,
    gc_ms: u128,
    ig_ms: u128,
    player: i32,
    mode: String,
    map_n: usize,
    is_delta: bool,
    lua_perf: String,
}

impl Drop for SnapTimer {
    fn drop(&mut self) {
        crate::diag::append_log(&format!(
            "[perf] snapshot p{} mode={} delta={} map_n={} gc_ms={} ingame_ms={} total_ms={} lua={}",
            self.player,
            self.mode,
            self.is_delta,
            self.map_n,
            self.gc_ms,
            self.ig_ms,
            self.t0.elapsed().as_millis(),
            self.lua_perf
        ));
    }
}

fn plot_key_index(plot: &Value) -> Option<i64> {
    if let Some(idx) = plot.get("index").and_then(|v| v.as_i64()) {
        return Some(idx);
    }
    let x = plot.get("x").and_then(|v| v.as_i64())?;
    let y = plot.get("y").and_then(|v| v.as_i64())?;
    Some(x * 10000 + y)
}

fn patch_city_plot_overlays(
    plot: &mut Value,
    def_by_xy: &HashMap<(i64, i64), &Map<String, Value>>,
    rel_by_xy: &HashMap<(i64, i64), &Map<String, Value>>,
) -> bool {
    let (Some(x), Some(y)) = (
        plot.get("x").and_then(|v| v.as_i64()),
        plot.get("y").and_then(|v| v.as_i64()),
    ) else {
        return false;
    };
    let Some(city) = plot.get_mut("city").and_then(|v| v.as_object_mut()) else {
        return false;
    };
    let mut enriched = false;
    if let Some(&d) = def_by_xy.get(&(x, y)) {
        enriched = true;
        for dk in [
            "garrison_damage",
            "max_garrison_hp",
            "outer_damage",
            "max_outer_hp",
            "defense_strength",
            "besieged",
        ] {
            if let Some(val) = d.get(dk) {
                city.insert(dk.to_string(), val.clone());
            }
        }
    }
    if let Some(&r) = rel_by_xy.get(&(x, y)) {
        enriched = true;
        city.insert(
            "religion".into(),
            json!({
                "majority": r.get("majority").cloned().unwrap_or(Value::Null),
                "followers": r.get("followers").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    enriched
}

pub fn snapshot_observe(
    t: &mut dyn TunerExec,
    hooks: Option<&mut (dyn NativeHooksApi + 'static)>,
    player: i32,
    for_interrupt: bool,
) -> Result<Value, String> {
    snapshot_observe_ex(
        t,
        hooks,
        player,
        SnapshotOptions {
            for_interrupt,
            snap_mode: "full_w1",
            delta_map: false,
            known_map_seq: 0,
        },
    )
}

pub fn snapshot_observe_ex(
    t: &mut dyn TunerExec,
    hooks: Option<&mut (dyn NativeHooksApi + 'static)>,
    player: i32,
    opts: SnapshotOptions<'_>,
) -> Result<Value, String> {
    let snap_t0 = std::time::Instant::now();
    let snap_mode = match opts.snap_mode {
        "fast_wave" | "offturn_spec" => opts.snap_mode,
        _ => "full_w1",
    };
    let cached_gc_seq = map_mirror_cache()
        .lock()
        .unwrap()
        .get(&player)
        .map(|m| m.gc_seq)
        .unwrap_or(0);
    let mut state = run_gc_snapshot(t, player, snap_mode, cached_gc_seq, true)?;
    let has_gc_seq = state.get("map_seq").and_then(|v| v.as_u64()).is_some();
    let gc_is_delta = state
        .get("map_is_delta")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let gc_base_seq = state
        .get("map_base_seq")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if has_gc_seq && gc_is_delta {
        let gid_key = format!(
            "{}:{}",
            state.get("game_id").and_then(|v| v.as_str()).unwrap_or(""),
            state
                .get("game_seed")
                .map(|v| v.to_string())
                .unwrap_or_default()
        );
        let mirror_ok = map_mirror_cache()
            .lock()
            .unwrap()
            .get(&player)
            .map(|m| m.gid_key == gid_key && m.gc_seq == gc_base_seq && !m.gc_plots.is_empty())
            .unwrap_or(false);
        if !mirror_ok {
            // Self-heal if Rust mirror does not match Lua delta base.
            state = run_gc_snapshot(t, player, snap_mode, 0, true)?;
        }
    }
    let gc_ms = snap_t0.elapsed().as_millis();

    let gid_str = state
        .get("game_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let human_id = state
        .get("human_player_id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let turn_num = state.get("turn").and_then(|v| v.as_i64()).unwrap_or(0);
    let want_congress = hooks
        .as_ref()
        .map(|h| h.world_congress() && !opts.for_interrupt)
        .unwrap_or(false);

    let ig_bundle = run_ingame_bundle(
        t,
        player,
        snap_mode,
        true,
        want_congress,
        &gid_str,
        human_id,
        turn_num,
    )?;
    let extra = ig_bundle.extra;
    let extended = ig_bundle.extended;
    let mut player_extra = ig_bundle.player_extra;
    let fused_ui_res = ig_bundle.ui_resources;
    let fused_congress = ig_bundle.congress_proposals;
    let ig_ms = snap_t0.elapsed().as_millis() - gc_ms;
    let lua_perf = extra.get("perf").map(|v| v.to_string()).unwrap_or_default();

    let st = state
        .as_object_mut()
        .ok_or_else(|| "GC snapshot not object".to_string())?;
    let fused_core_res = st.remove("_core_resources").filter(|v| !v.is_null());

    merge_items_by_id(st, "units", &extra);
    merge_items_by_id(st, "cities", &extra);
    if let Some(ms) = extra
        .get("map_script")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        st.insert("map_script".into(), Value::String(ms.to_string()));
    }

    let mut def_by_xy: HashMap<(i64, i64), &Map<String, Value>> = HashMap::new();
    if let Some(defs) = extra.get("visible_city_defenses").and_then(|v| v.as_array()) {
        for d in defs {
            if let Some(o) = d.as_object() {
                if let (Some(x), Some(y)) = (
                    o.get("x").and_then(|v| v.as_i64()),
                    o.get("y").and_then(|v| v.as_i64()),
                ) {
                    def_by_xy.insert((x, y), o);
                }
            }
        }
    }
    let mut rel_by_xy: HashMap<(i64, i64), &Map<String, Value>> = HashMap::new();
    if let Some(rels) = extended
        .get("visible_city_religions")
        .and_then(|v| v.as_array())
    {
        for r in rels {
            if let Some(o) = r.as_object() {
                if let (Some(x), Some(y)) = (
                    o.get("x").and_then(|v| v.as_i64()),
                    o.get("y").and_then(|v| v.as_i64()),
                ) {
                    rel_by_xy.insert((x, y), o);
                }
            }
        }
    }

    let mut out_map_is_delta = false;
    let mut out_map_len = 0usize;
    if has_gc_seq {
        let gid_key = format!(
            "{}:{}",
            st.get("game_id").and_then(|v| v.as_str()).unwrap_or(""),
            st.get("game_seed")
                .map(|v| v.to_string())
                .unwrap_or_default()
        );
        let in_is_delta = st
            .get("map_is_delta")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let in_gc_seq = st.get("map_seq").and_then(|v| v.as_u64()).unwrap_or(0);
        let incoming_plots = st
            .remove("map")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let mut mirrors = map_mirror_cache().lock().unwrap();
        let mirror = mirrors.entry(player).or_default();
        let mut dirty_idxs: HashSet<i64> = HashSet::new();
        let reset_mirror = !in_is_delta || mirror.gid_key != gid_key || mirror.gc_plots.is_empty();
        if reset_mirror {
            mirror.gid_key = gid_key;
            mirror.gc_plots.clear();
            mirror.merged_plots.clear();
            mirror.xy_to_idx.clear();
            mirror.city_enriched_idxs.clear();
            mirror.plot_seq.clear();
            mirror.merged_seq = 0;
            mirror.min_valid_seq = 1;
            mirror.found_sites = None;
        }
        for plot in incoming_plots {
            if let Some(idx) = plot_key_index(&plot) {
                if let (Some(x), Some(y)) = (
                    plot.get("x").and_then(|v| v.as_i64()),
                    plot.get("y").and_then(|v| v.as_i64()),
                ) {
                    mirror.xy_to_idx.insert((x, y), idx);
                }
                mirror.gc_plots.insert(idx, plot);
                dirty_idxs.insert(idx);
            }
        }
        mirror.gc_seq = in_gc_seq;

        // Track found_city_sites in mirror too.
        if let Some(sites) = st.get("found_city_sites").cloned() {
            mirror.found_sites = Some(sites);
        }

        // Re-merge GameCore plots + InGame city defense/religion overlays on all touched plots.
        let mut candidates: HashSet<i64> = dirty_idxs;
        for &(x, y) in def_by_xy.keys().chain(rel_by_xy.keys()) {
            if let Some(&idx) = mirror.xy_to_idx.get(&(x, y)) {
                candidates.insert(idx);
            }
        }
        for &idx in &mirror.city_enriched_idxs {
            candidates.insert(idx);
        }
        let next_merged_seq = mirror.merged_seq + 1;
        for idx in candidates {
            let Some(mut merged) = mirror.gc_plots.get(&idx).cloned() else {
                continue;
            };
            let enriched = patch_city_plot_overlays(&mut merged, &def_by_xy, &rel_by_xy);
            if enriched {
                mirror.city_enriched_idxs.insert(idx);
            } else {
                mirror.city_enriched_idxs.remove(&idx);
            }
            let changed = mirror.merged_plots.get(&idx) != Some(&merged);
            if changed {
                mirror.merged_plots.insert(idx, merged);
                mirror.plot_seq.insert(idx, next_merged_seq);
            }
        }
        mirror.merged_seq = next_merged_seq;

        let can_send_delta = opts.delta_map
            && opts.known_map_seq > 0
            && opts.known_map_seq >= mirror.min_valid_seq
            && opts.known_map_seq <= mirror.merged_seq;
        let out_plots: Vec<Value> = if can_send_delta {
            mirror
                .merged_plots
                .iter()
                .filter(|(idx, _)| {
                    mirror
                        .plot_seq
                        .get(idx)
                        .copied()
                        .unwrap_or(0)
                        > opts.known_map_seq
                })
                .map(|(_, p)| p.clone())
                .collect()
        } else {
            mirror.merged_plots.values().cloned().collect()
        };
        out_map_is_delta = can_send_delta;
        out_map_len = out_plots.len();
        st.insert("map".into(), Value::Array(out_plots));
        st.insert("map_is_delta".into(), json!(can_send_delta));
        st.insert(
            "map_base_seq".into(),
            json!(if can_send_delta { opts.known_map_seq } else { 0 }),
        );
        st.insert("map_seq".into(), json!(mirror.merged_seq));
        st.insert("map_total".into(), json!(mirror.merged_plots.len()));

        if !can_send_delta
            && st
                .get("found_city_sites_unchanged")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            if let Some(ref sites) = mirror.found_sites {
                st.insert("found_city_sites".into(), sites.clone());
                st.remove("found_city_sites_unchanged");
            }
        }
    } else if let Some(plots) = st.get_mut("map").and_then(|v| v.as_array_mut()) {
        out_map_len = plots.len();
        for plot in plots.iter_mut() {
            patch_city_plot_overlays(plot, &def_by_xy, &rel_by_xy);
        }
    }

    let _snap_timer = SnapTimer {
        t0: snap_t0,
        gc_ms,
        ig_ms,
        player,
        mode: snap_mode.to_string(),
        map_n: out_map_len,
        is_delta: out_map_is_delta,
        lua_perf,
    };

    let warnings = st
        .entry("warnings".to_string())
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .unwrap();
    if let Some(ew) = extra.get("warnings").and_then(|v| v.as_array()) {
        warnings.extend(ew.iter().cloned());
    }
    if let Some(extw) = extended.get("warnings").and_then(|v| v.as_array()) {
        warnings.extend(extw.iter().cloned());
    }
    if let Some(pe_obj) = player_extra.as_object_mut() {
        if let Some(Value::Array(pw)) = pe_obj.remove("warnings") {
            warnings.extend(pw);
        }
    }

    st.insert(
        "unit_operation_parameters".into(),
        extra
            .get("unit_operation_parameters")
            .cloned()
            .unwrap_or(Value::Null),
    );
    st.insert(
        "unit_command_parameters".into(),
        extra
            .get("unit_command_parameters")
            .cloned()
            .unwrap_or(Value::Null),
    );
    st.insert(
        "ui_legality_context".into(),
        extra.get("legality_context").cloned().unwrap_or(Value::Null),
    );
    st.insert(
        "unit_operation_move_modifiers".into(),
        extra
            .get("unit_operation_move_modifiers")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    st.insert(
        "trade_routes".into(),
        extra.get("trade_routes").cloned().unwrap_or_else(|| json!([])),
    );

    if let Some(cpo_val) = extra.get("civic_progress_options") {
        let allowed_civics: HashSet<&str> = if let Some(arr) = cpo_val.as_array() {
            arr.iter().filter_map(|v| v.as_str()).collect()
        } else if let Some(obj) = cpo_val.as_object() {
            obj.keys().map(String::as_str).collect()
        } else {
            HashSet::new()
        };
        let cprog = extra.get("civic_progress").and_then(|v| v.as_object());
        if let Some(opts) = st.get_mut("civic_options").and_then(|v| v.as_array_mut()) {
            if !allowed_civics.is_empty() {
                opts.retain(|c| {
                    c.get("type")
                        .and_then(|v| v.as_str())
                        .map(|t| allowed_civics.contains(t))
                        .unwrap_or(false)
                });
            }
            if let Some(cp) = cprog {
                for civic in opts.iter_mut() {
                    let tp = civic
                        .get("type")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    if let (Some(tp), Some(co)) = (tp, civic.as_object_mut()) {
                        if let Some(add) = cp.get(&tp).and_then(|v| v.as_object()) {
                            for (k, v) in add {
                                co.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    merge_items_by_id(st, "units", &extended);
    merge_items_by_id(st, "cities", &extended);

    for k in ["politics", "city_commands", "city_command_parameters"] {
        if let Some(v) = extended.get(k) {
            st.insert(k.to_string(), v.clone());
        }
    }
    for k in [
        "captured_city_choice",
        "rebellious_city_choice",
        "city_destroy_directives",
    ] {
        if let Some(v) = extended.get(k) {
            st.insert(k.to_string(), v.clone());
        }
    }
    st.insert(
        "great_work_slots".into(),
        extended
            .get("great_work_slots")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );

    // player_extra["religion"] = player_extra.get("religion", {}) | state.get("religion", {})
    let mut merged_rel = player_extra
        .get("religion")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    if let Some(st_rel) = st.get("religion").and_then(|v| v.as_object()) {
        for (k, v) in st_rel {
            merged_rel.insert(k.clone(), v.clone());
        }
    }
    if let Some(pe_obj) = player_extra.as_object_mut() {
        if let Some(pe_warns) = pe_obj.remove("warnings").and_then(|v| v.as_array().cloned()) {
            let w = st
                .entry("warnings".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = w.as_array_mut() {
                arr.extend(pe_warns);
            }
        }
        pe_obj.insert("religion".into(), Value::Object(merged_rel));
        for (k, v) in pe_obj.iter() {
            st.insert(k.clone(), v.clone());
        }
    }

    let core_res = match fused_core_res {
        Some(v) => v,
        None => read_resource_bundle(t, &state, player, false, false)?,
    };
    let ui_res = match fused_ui_res {
        Some(v) => v,
        None => read_resource_bundle(t, &state, player, true, false)?,
    };
    let res_merged = merge_resources(&core_res, &ui_res);
    if let Some(rm) = res_merged.as_object() {
        for (k, v) in rm {
            state.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
    }

    // Mirror prototype.py line 223: enable all UI-dispatched action interfaces whenever native hooks are armed!
    if let Some(caps) = state
        .as_object_mut()
        .and_then(|o| o.get_mut("capabilities"))
        .and_then(|v| v.as_object_mut())
    {
        let has_hooks = hooks.is_some();
        for k in [
            "city_command",
            "player_operation",
            "production",
            "set_government",
            "set_policies",
            "unit_command",
            "unit_operation",
        ] {
            caps.insert(k.to_string(), json!(has_hooks));
        }
    }

    if let Some(h) = hooks {
        let gw_moves = if opts.for_interrupt {
            json!([])
        } else {
            great_work_moves(t, &state, snap_mode)?
        };
        let status = h.status()?;
        let ext_ctrl = status
            .get("players")
            .and_then(|p| p.get(&player.to_string()))
            .cloned()
            .unwrap_or(Value::Null);
        let coverage = status.get("coverage").cloned().unwrap_or_else(|| json!({}));
        let st_mut = state.as_object_mut().unwrap();
        st_mut.insert("great_work_moves".into(), gw_moves);
        st_mut.insert("external_control".into(), ext_ctrl);
        st_mut.insert("control_coverage".into(), coverage);
        if let Some(caps) = st_mut
            .get_mut("capabilities")
            .and_then(|v| v.as_object_mut())
        {
            caps.insert("military_operation".into(), json!(false));
            caps.insert("set_military_rival".into(), json!(false));
            caps.insert("prepare_war".into(), json!(false));
        }
        if h.world_congress() && !opts.for_interrupt {
            let cp = match fused_congress {
                Some(v) => v,
                None => {
                    let gid = req_str(st_mut.get("game_id"), "game_id")?.to_string();
                    let hum = req_i64(st_mut.get("human_player_id"), "human_player_id")?;
                    let code = format!(
                        "{}{}\nlocal pid={player}\n{CONGRESS_PROPOSALS_LUA}",
                        guard_lua(&gid, hum)?,
                        lua_text("serialization.lua")?
                    );
                    read_blob(&t.execute(&code, "InGame")?)?
                }
            };
            st_mut.insert("congress_proposals".into(), cp);
        } else if h.world_congress() {
            st_mut.insert(
                "congress_proposals".into(),
                json!({
                    "items": [],
                    "favor": 0,
                    "competitions": [],
                    "diplomatic_victory_points": 0,
                    "in_session": false,
                    "special_wait": 0,
                    "already_proposed": 0,
                }),
            );
        }
    }

    Ok(state)
}

fn int_array_param(params: &Value, key: &str, label: &str) -> Result<Vec<i64>, String> {
    let mut out = Vec::new();
    if let Some(arr) = params.get(key).and_then(|v| v.as_array()) {
        for x in arr {
            out.push(req_i64(Some(x), label)?);
        }
    }
    Ok(out)
}

fn join_i64(vals: &[i64]) -> String {
    vals.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn build_diplomacy_details_body(params: &Value) -> Result<String, String> {
    let actor = req_i64(params.get("actor"), "actor")?;
    let human = req_i64(params.get("human"), "human")?;
    let rivals = int_array_param(params, "rivals", "rival")?;
    let native_rivals = int_array_param(params, "native_rivals", "native_rival")?;
    let req_types = params
        .get("request_types")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "Invalid request_types map".to_string())?;
    let mut opts = Vec::new();
    for (k, v) in req_types {
        let vs = v
            .as_str()
            .ok_or_else(|| "Invalid request_types value".to_string())?;
        opts.push(format!("{{type={},action={}}}", lua_string(k), lua_string(vs)));
    }
    Ok(format!(
        r#"local actor={actor};local human={human};local rivals={{{}}};local nativeRivals={{{}}};local kinds={{{}}}
local p=Players[actor];local d=p:GetDiplomacy();local out={{requests=CivAIArray(),sessions=CivAIArray()}}
for _,target in ipairs(rivals) do
 local session=DiplomacyManager.FindOpenSessionID(actor,target)
 if session then local s=DiplomacyManager.GetSessionInfo(session);if s then table.insert(out.sessions,{{id=session,from=s.FromPlayer,to=s.ToPlayer}}) end end
 for _,kind in ipairs(kinds) do
  local actRow=GameInfo.DiplomaticActions and GameInfo.DiplomaticActions[kind.action] or nil
  if actRow then
   local okL,legal=pcall(d.IsDiplomaticActionValid,d,kind.action,target,true)
   local isLegal=(okL and legal==true)
   local cost=0
   if isLegal then
    local okC,cVal=pcall(d.GetDiplomaticActionCost,d,kind.action)
    if okC and type(cVal)=='number' then cost=cVal end
   end
   table.insert(out.requests,{{target_player=target,type=kind.type,action_type=kind.action,cost=cost,valid_without_turn=isLegal and not session,can_start=p:IsTurnActive() and isLegal and not session}})
  end
 end
end
for _,target in ipairs(nativeRivals) do
 local other=Players[target]
 if other and other:IsMajor() and other:IsAlive() and not other:IsHuman() then
  local session=DiplomacyManager.FindOpenSessionID(actor,target)
  for _,kind in ipairs(kinds) do
   local actRow=GameInfo.DiplomaticActions and GameInfo.DiplomaticActions[kind.action] or nil
   if actRow then
    local okL,legal=pcall(d.IsDiplomaticActionValid,d,kind.action,target,true)
    local isLegal=(okL and legal==true)
    local extraOk=(kind.type~="DIPLOMATIC_DELEGATION" or not d:HasDelegationAt(target)) and (kind.type~="RESIDENT_EMBASSY" or not d:HasEmbassyAt(target))
    local can=p:IsTurnActive() and not session and extraOk and isLegal
    local cost=0
    if can then
     local okC,cVal=pcall(d.GetDiplomaticActionCost,d,kind.action)
     if okC and type(cVal)=='number' then cost=cVal end
    end
    local transport=kind.type=="DIPLOMATIC_DELEGATION" and "native_delegation" or "native_peer"
    table.insert(out.requests,{{target_player=target,type=kind.type,action_type=kind.action,cost=cost,can_start=can,transport=transport}})
   end
  end
 end
end"#,
        join_i64(&rivals),
        join_i64(&native_rivals),
        opts.join(",")
    ))
}

fn build_enacted_contracts_body(params: &Value) -> Result<String, String> {
    let actor = req_i64(params.get("actor"), "actor")?;
    let ids = int_array_param(params, "known_ids", "known_id")?;
    let allowed = ids
        .iter()
        .map(|i| format!("[{i}]=true"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        r#"local allowed={{{allowed}}};local out=CivAIArray();for _,p in ipairs(PlayerManager.GetAliveMajors()) do local other=p:GetID();if allowed[other] and other~={actor} then for _,i in ipairs(CivAIEnactedItems({actor},other)) do i.counterparty=other;i.remaining_turns=i.duration-(Game.GetCurrentGameTurn()-i.enacted_turn);table.insert(out,i) end end end"#
    ))
}

fn build_available_trade_terms_body(params: &Value) -> Result<Option<String>, String> {
    let actor = req_i64(params.get("actor"), "actor")?;
    let targets = int_array_param(params, "targets", "target")?;
    if targets.is_empty() {
        return Ok(None);
    }
    let cede_val = params
        .get("cede_subtype")
        .map(|v| req_i64(Some(v), "cede_subtype"))
        .transpose()?
        .unwrap_or(1);
    let ret_val = params
        .get("return_subtype")
        .map(|v| req_i64(Some(v), "return_subtype"))
        .transpose()?
        .unwrap_or(0);
    let city_transfer_val = params
        .get("city_transfer_subtype")
        .map(|v| req_i64(Some(v), "city_transfer_subtype"))
        .transpose()?
        .unwrap_or(2);
    let people = join_i64(&targets);
    Ok(Some(format!(
        r#"local out=CivAIArray()
local actor={actor}
local defaultLuxuryDuration=30
do
 local okSp,spMult=pcall(function()
  local gs=GameConfiguration and GameConfiguration.GetGameSpeedType and GameConfiguration.GetGameSpeedType()
  local spRow=gs and GameInfo and GameInfo.GameSpeeds and GameInfo.GameSpeeds[gs]
  return spRow and spRow.CostMultiplier
 end)
 if okSp and type(spMult)=='number' and spMult>0 then
  defaultLuxuryDuration=math.max(1,math.floor(30*spMult/100+0.5))
 end
end
for _,other in ipairs({{{people}}}) do
 local slots=CivAIArray()
 local works={{[actor]={{}},[other]={{}}}}
 local hasAlliance=false
 local draft=DealManager.GetWorkingDeal(DealDirection.OUTGOING,actor,other)
 for _,payer in ipairs({{actor,other}}) do
  local recipient=payer==actor and other or actor
  for _,kind in ipairs({{DealItemTypes.GOLD,DealItemTypes.RESOURCES,DealItemTypes.FAVOR,DealItemTypes.AGREEMENTS,DealItemTypes.CITIES,DealItemTypes.GREATWORK,DealItemTypes.CAPTIVE}}) do
   if kind~=nil then
   for _,entry in ipairs(DealManager.GetPossibleDealItems(payer,recipient,kind,draft) or {{}}) do
    local needsSlot=kind==DealItemTypes.GREATWORK and entry.IsValid==false and entry.ValidationResult==DealValidationResult.MISSING_DEPENDENCY
    local needsSub=kind==DealItemTypes.AGREEMENTS and (entry.SubType==DealAgreementTypes.ALLIANCE or entry.SubType==DealAgreementTypes.JOINT_WAR or entry.SubType==DealAgreementTypes.THIRD_PARTY_WAR or entry.SubType==DealAgreementTypes.RESEARCH_AGREEMENT) and (entry.IsValid~=false or entry.ValidationResult==DealValidationResult.MISSING_DEPENDENCY)
    if needsSub or ((entry.IsValid~=false or needsSlot) and type(entry.Duration)=='number' and type(entry.MaxAmount)=='number') then
     local duration,value,name,minimum,subtype=(type(entry.Duration)=='number' and entry.Duration or 0),-1,"Gold",nil,0
     local holder,workObject,maxOverride=nil,nil,nil
     if kind==DealItemTypes.RESOURCES then
      local row=GameInfo.Resources[entry.ForType]
      local use=row and GameInfo.Resource_Consumption and GameInfo.Resource_Consumption[row.ResourceType] or nil
      if row and row.ResourceClassType=='RESOURCECLASS_LUXURY' then
       duration=(type(entry.Duration)=='number' and entry.Duration>0) and math.floor(entry.Duration) or defaultLuxuryDuration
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
     elseif DealItemTypes.CAPTIVE and kind==DealItemTypes.CAPTIVE then
      subtype=0;value=entry.ForType;minimum=0
      if type(value)~='number' or value<0 or duration~=0 then duration=nil
      else
       local disp=entry.ForTypeDisplayName and Locale.Lookup(entry.ForTypeDisplayName) or entry.ForTypeName or ("Spy #"..tostring(value))
       name="Captured Spy: "..tostring(disp)
      end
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
 if GameInfo.DiplomaticActions and GameInfo.DiplomaticActions["DIPLOACTION_DEMAND_TRIBUTE"] then
  local okDem,demRes=pcall(function()return Players[actor]:GetDiplomacy():IsDiplomaticActionValid("DIPLOACTION_DEMAND_TRIBUTE",other,true)end)
  if okDem and demRes==true then canDemand=true end
 end
 out[#out+1]={{target=other,slots=slots,work_exchanges=CivAIGreatWorkExchanges(works,actor,other),can_demand=canDemand}}
end"#
    )))
}

/// Execute up to 4 `InGame` enrichment queries (`diplomacy_details`, `enacted_contracts`,
/// `human_deal_session`, `available_trade_terms`) in ONE FireTuner round-trip.
pub fn run_enrichment_ig_bundle(
    t: &mut dyn TunerExec,
    game_id: &str,
    human: i64,
    actor: i64,
    diplomacy_params: Option<&Value>,
    enacted_params: Option<&Value>,
    include_human_session: bool,
    trade_terms_params: Option<&Value>,
) -> Result<Map<String, Value>, String> {
    let ser = lua_text("serialization.lua")?;
    let guard = guard_lua(game_id, human)?;
    let mut lua = format!("{guard}{ser}");
    if enacted_params.is_some() {
        lua.push_str(TRADE_ITEMS_LUA);
        lua.push_str(ENACTED_ITEMS_LUA);
    }
    let trade_body = match trade_terms_params {
        Some(p) => build_available_trade_terms_body(p)?,
        None => None,
    };
    if trade_body.is_some() {
        lua.push_str(GREAT_WORK_SLOTS_LUA);
        lua.push_str(GREAT_WORK_EXCHANGES_LUA);
    }
    lua.push_str("\nlocal _bundle={}\n");
    if let Some(dp) = diplomacy_params {
        let b = build_diplomacy_details_body(dp)?;
        lua.push_str(&format!(
            "do local ok,res=pcall(function()\n{b}\nreturn out end); if ok then _bundle.diplomacy_details=res end end\n"
        ));
    }
    if let Some(ep) = enacted_params {
        let b = build_enacted_contracts_body(ep)?;
        lua.push_str(&format!(
            "do local ok,res=pcall(function()\n{b}\nreturn out end); if ok then _bundle.enacted_contracts=res end end\n"
        ));
    }
    if include_human_session {
        if (0..62).contains(&human) {
            lua.push_str(&format!(
                "do local ok,res=pcall(function() return {{id=DiplomacyManager.FindOpenSessionID({actor},{human}),pending=DealManager.HasPendingDeal({actor},{human})}} end); if ok then _bundle.human_deal_session=res end end\n"
            ));
        } else {
            lua.push_str("_bundle.human_deal_session={id=nil,pending=false}\n");
        }
    }
    if let Some(tb) = trade_body {
        lua.push_str(&format!(
            "do local ok,res=pcall(function()\n{tb}\nreturn out end); if ok then _bundle.available_trade_terms=res end end\n"
        ));
    }
    lua.push_str(r#"print("CIVAI_JSON|"..CivAIEncode(_bundle))"#);
    let blob = read_blob(&t.execute(&lua, "InGame")?)?;
    Ok(blob.as_object().cloned().unwrap_or_default())
}

pub fn run_named_query(
    t: &mut dyn TunerExec,
    _hooks: Option<&mut (dyn NativeHooksApi + 'static)>,
    query_name: &str,
    params: &Value,
) -> Result<Value, String> {
    let ser = lua_text("serialization.lua")?;

    match query_name {
        "diplomacy_details" => {
            let body = build_diplomacy_details_body(params)?;
            let code = format!("{ser}{body}\nprint(\"CIVAI_JSON|\"..CivAIEncode(out))");
            read_blob(&t.execute(&code, "InGame")?)
        }

        "diplomacy_choices" => {
            let human = params.get("human").and_then(|v| v.as_i64());
            let mut entries = Vec::new();
            if let Some(arr) = params.get("proposals").and_then(|v| v.as_array()) {
                for p in arr {
                    let sid = req_i64(p.get("session_id"), "session_id")?;
                    let tp = req_str(p.get("type"), "type")?;
                    let init_is_human =
                        human.is_some() && p.get("initiator").and_then(|v| v.as_i64()) == human;
                    let init_str = if init_is_human { "HUMAN" } else { "AI" };
                    entries.push(format!(
                        "{{session_id={sid},type={},initiator={}}}",
                        lua_string(tp),
                        lua_string(init_str)
                    ));
                }
            }
            let lua = format!(
                r#"{ser}local out=CivAIArray()
for _,p in ipairs({{{}}}) do
 local rows=DB.Query("SELECT Selections FROM DiplomacyStatements WHERE Type=? AND SubType='NONE' AND Initiator=? AND Leader='ANY' AND Mood='ANY'",p.type,p.initiator)
 local choices=CivAIArray()
 for _,r in ipairs(rows) do for _,c in ipairs(DB.Query("SELECT Key,Text,Tooltip FROM DiplomacySelections WHERE Type=? AND Leader='ANY' AND Mood='ANY' ORDER BY Sort",r.Selections)) do
  local response=({{CHOICE_POSITIVE="POSITIVE",CHOICE_NEGATIVE="NEGATIVE"}})[c.Key]
  if response then table.insert(choices,{{key=c.Key,response=response,text=Locale.Lookup(c.Text),tooltip=c.Tooltip and Locale.Lookup(c.Tooltip)}}) end
 end end
 table.insert(out,{{session_id=p.session_id,choices=choices}})
end
print("CIVAI_JSON|"..CivAIEncode(out))"#,
                entries.join(",")
            );
            read_blob(&t.execute(&lua, "InGame")?)
        }

        "diplomacy_session_open" => {
            let sid = req_i64(params.get("session_id"), "session_id")?;
            let lines = t.execute(
                &format!(
                    r#"print("CIVAI_SESSION_OPEN|"..tostring(DiplomacyManager.IsSessionIDOpen({sid})))"#
                ),
                "InGame",
            )?;
            Ok(json!(lines.iter().any(|l| l == "CIVAI_SESSION_OPEN|true")))
        }

        "diplomacy_pair_state" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let a = req_i64(params.get("a"), "a")?;
            let b = req_i64(params.get("b"), "b")?;
            let action_type = params
                .get("action_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let extra = if !action_type.is_empty() {
                format!(
                    ",still_valid=(GameInfo.DiplomaticActions and GameInfo.DiplomaticActions[{a_str}] and d:IsDiplomaticActionValid({a_str},{b},true)==true) or false",
                    a_str = lua_string(action_type)
                )
            } else {
                String::new()
            };
            let core_code = format!(
                r#"{guard}{ser}local d=Players[{a}]:GetDiplomacy();local e=Players[{b}]:GetDiplomacy()
print("CIVAI_JSON|"..CivAIEncode({{a_gold=Players[{a}]:GetTreasury():GetGoldBalance(),b_gold=Players[{b}]:GetTreasury():GetGoldBalance(),a_delegation=d:HasDelegationAt({b}),b_delegation=e:HasDelegationAt({a}),a_embassy=d:HasEmbassyAt({b}),b_embassy=e:HasEmbassyAt({a}),friends=d:HasDeclaredFriendship({b}),war=d:IsAtWarWith({b}),a_alive=Players[{a}]:IsAlive(),b_alive=Players[{b}]:IsAlive()}}))"#
            );
            let mut core = read_blob(&t.execute_gc(&core_code)?)?;
            let ig_code = format!(
                r#"{guard}{ser}local d=Players[{a}]:GetDiplomacy()
print("CIVAI_JSON|"..CivAIEncode({{denounced_turn=d:GetDenounceTurn({b}),alliance=d:GetAllianceType({b}){extra}}}))"#
            );
            let ingame = read_blob(&t.execute(&ig_code, "InGame")?)?;
            if let (Some(co), Some(igo)) = (core.as_object_mut(), ingame.as_object()) {
                for (k, v) in igo {
                    co.insert(k.clone(), v.clone());
                }
            }
            Ok(core)
        }

        "players_alive_peace" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let a = req_i64(params.get("actor"), "actor")?;
            let b = req_i64(params.get("other"), "other")?;
            let code = format!(
                r#"{guard}{ser}assert(Players[{a}]:IsAlive() and Players[{b}]:IsAlive());print("CIVAI_JSON|"..CivAIEncode({{at_war=Players[{a}]:GetDiplomacy():IsAtWarWith({b})}}))"#
            );
            read_blob(&t.execute_gc(&code)?)
        }

        "deal_items" => {
            let direction = if params.get("direction").and_then(|v| v.as_str()).unwrap_or("INCOMING")
                == "INCOMING"
            {
                "INCOMING"
            } else {
                "OUTGOING"
            };
            let actor = req_i64(params.get("actor"), "actor")?;
            let other = req_i64(params.get("other"), "other")?;
            let code = format!(
                r#"{ser}{TRADE_ITEMS_LUA}local d=assert(DealManager.GetWorkingDeal(DealDirection.{direction},{actor},{other}));print("CIVAI_JSON|"..CivAIEncode({{items=CivAITradeItems(d),valid=d:IsValid()}}))"#
            );
            read_blob(&t.execute(&code, "InGame")?)
        }

        "trade_peers" => {
            let human = req_i64(params.get("human"), "human")?;
            let guard = guard_lua(req_str(params.get("game_id"), "game_id")?, human)?;
            let actor = req_i64(params.get("actor"), "actor")?;
            let peers = int_array_param(params, "peers", "peer")?;
            let code = format!(
                r#"{guard}{ser}
local out=CivAIArray()
local actor=assert(Players[{actor}]);assert(not actor:IsHuman())
for _,id in ipairs({{{}}}) do
 local other=assert(Players[id]);assert(other:IsHuman()==(id=={human}))
 if other:IsMajor() and other:IsAlive() then
  out[#out+1]={{player=id,max_gold=math.floor(other:GetTreasury():GetGoldBalance())}}
 end
end
print("CIVAI_JSON|"..CivAIEncode({{turn_active=actor:IsTurnActive(),peers=out}}))
"#,
                join_i64(&peers)
            );
            read_blob(&t.execute_gc(&code)?)
        }

        "human_deal_session" => {
            let actor = req_i64(params.get("actor"), "actor")?;
            let human = req_i64(params.get("human"), "human")?;
            if !(0..62).contains(&human) {
                return Ok(json!({"id": Value::Null, "pending": false}));
            }
            let code = format!(
                r#"{ser}print("CIVAI_JSON|"..CivAIEncode({{id=DiplomacyManager.FindOpenSessionID({actor},{human}),pending=DealManager.HasPendingDeal({actor},{human})}}))"#
            );
            read_blob(&t.execute(&code, "InGame")?)
        }

        "trade_catalog" => {
            let gid = req_str(params.get("game_id"), "game_id")?;
            let human = req_i64(params.get("human"), "human")?;
            let turn = req_i64(params.get("turn"), "turn")?;
            let guard = guard_lua(gid, human)?;
            let mut ids = int_array_param(params, "resource_ids", "resource_id")?;
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() {
                return Ok(json!([]));
            }
            let missing: Vec<i64> = {
                let cache = catalog_cache().lock().unwrap();
                ids.iter()
                    .copied()
                    .filter(|rid| !cache.contains_key(&(gid.to_string(), *rid)))
                    .collect()
            };
            if !missing.is_empty() {
                let code = format!(
                    r#"{guard}assert(Game.GetCurrentGameTurn()=={turn},"Trade catalog turn changed"){ser}local out=CivAIArray();for _,id in ipairs({{{}}}) do local r=GameInfo.Resources and GameInfo.Resources[id] or nil;if r then local c=GameInfo.Resource_Consumption and GameInfo.Resource_Consumption[r.ResourceType] or nil;table.insert(out,{{index=r.Index,type=r.ResourceType,name=r.Name,class=r.ResourceClassType,accumulates=not not(c and c.Accumulate)}}) end end;print("CIVAI_JSON|"..CivAIEncode(out))"#,
                    join_i64(&missing)
                );
                let rows = read_blob(&t.execute(&code, "InGame")?)?;
                let mut cache = catalog_cache().lock().unwrap();
                if let Some(arr) = rows.as_array() {
                    for row in arr {
                        if let Some(idx) = row.get("index").and_then(|v| v.as_i64()) {
                            cache.insert((gid.to_string(), idx), row.clone());
                        }
                    }
                }
            }
            let cache = catalog_cache().lock().unwrap();
            let out: Vec<Value> = ids
                .iter()
                .filter_map(|rid| cache.get(&(gid.to_string(), *rid)).cloned())
                .collect();
            Ok(Value::Array(out))
        }

        "enacted_contracts" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let body = build_enacted_contracts_body(params)?;
            let code = format!(
                "{guard}{ser}{TRADE_ITEMS_LUA}{ENACTED_ITEMS_LUA}{body};print(\"CIVAI_JSON|\"..CivAIEncode(out))"
            );
            read_blob(&t.execute(&code, "InGame")?)
        }

        "available_trade_terms" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let Some(body) = build_available_trade_terms_body(params)? else {
                return Ok(json!([]));
            };
            let code = format!(
                "{guard}{ser}{GREAT_WORK_SLOTS_LUA}{GREAT_WORK_EXCHANGES_LUA}\n{body}\nprint(\"CIVAI_JSON|\"..CivAIEncode(out))"
            );
            read_blob(&t.execute(&code, "InGame")?)
        }

        "trade_pair_state" => {
            let gid = req_str(params.get("game_id"), "game_id")?;
            let human = req_i64(params.get("human"), "human")?;
            let guard = guard_lua(gid, human)?;
            let a = req_i64(params.get("a"), "a")?;
            let b = req_i64(params.get("b"), "b")?;
            let head = format!("{guard}{ser}");
            let mut res = read_blob(&t.execute_gc(&format!(
                r#"{head}local x=Players[{a}]:GetTreasury();local y=Players[{b}]:GetTreasury();print("CIVAI_JSON|"..CivAIEncode({{a_gold=x:GetGoldBalance(),b_gold=y:GetGoldBalance(),a_gold_yield=x:GetGoldYield(),b_gold_yield=y:GetGoldYield(),a_gold_per_turn=x:GetGoldYield()-x:GetTotalMaintenance(),b_gold_per_turn=y:GetGoldYield()-y:GetTotalMaintenance()}}))"#
            ))?)?;
            let agreements = read_blob(&t.execute(
                &format!(
                    r#"{head}{TRADE_ITEMS_LUA}{ENACTED_ITEMS_LUA}print("CIVAI_JSON|"..CivAIEncode(CivAIEnactedItems({a},{b})))"#
                ),
                "InGame",
            )?)?;
            res.as_object_mut()
                .unwrap()
                .insert("agreements".into(), agreements);

            if params
                .get("want_resources")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let turn = req_i64(params.get("turn"), "turn")?;
                for (side, key) in [(a as i32, "a"), (b as i32, "b")] {
                    let stub = json!({"game_id": gid, "human_player_id": human, "turn": turn, "player_id": side});
                    let c = read_resource_bundle(t, &stub, side, false, true)?;
                    let u = read_resource_bundle(t, &stub, side, true, true)?;
                    let merged = merge_resources(&c, &u);
                    let mut by_idx = Map::new();
                    if let Some(arr) = merged.get("resource_inventory").and_then(|v| v.as_array()) {
                        for r in arr {
                            if let Some(idx) = r.get("index").and_then(|v| v.as_i64()) {
                                by_idx.insert(idx.to_string(), r.clone());
                            }
                        }
                    }
                    res.as_object_mut()
                        .unwrap()
                        .insert(format!("{key}_resources"), Value::Object(by_idx));
                }
            }
            if params
                .get("want_favor")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let v = read_blob(&t.execute_gc(&format!(
                    r#"{head}local out=CivAIArray();out[1]=Players[{a}]:GetDiplomacy():GetFavor();out[2]=Players[{b}]:GetDiplomacy():GetFavor();print("CIVAI_JSON|"..CivAIEncode(out))"#
                ))?)?;
                res.as_object_mut().unwrap().insert("favor".into(), v);
            }
            if params
                .get("want_open_borders")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let v = read_blob(&t.execute(
                    &format!(
                        r#"{head}local out=CivAIArray();out[1]=Players[{a}]:GetDiplomacy():HasOpenBordersFrom({b});out[2]=Players[{b}]:GetDiplomacy():HasOpenBordersFrom({a});print("CIVAI_JSON|"..CivAIEncode(out))"#
                    ),
                    "InGame",
                )?)?;
                res.as_object_mut()
                    .unwrap()
                    .insert("open_borders".into(), v);
            }
            if params
                .get("want_alliance")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let v = read_blob(&t.execute(
                    &format!(
                        r#"{head}local out=CivAIArray();out[1]=Players[{a}]:GetDiplomacy():GetAllianceType({b});out[2]=Players[{b}]:GetDiplomacy():GetAllianceType({a});print("CIVAI_JSON|"..CivAIEncode(out))"#
                    ),
                    "InGame",
                )?)?;
                res.as_object_mut().unwrap().insert("alliance".into(), v);
            }
            let war_targets = int_array_param(params, "war_targets", "war_target")?;
            if !war_targets.is_empty() {
                let v = read_blob(&t.execute_gc(&format!(
                    r#"{head}local out={{}};for _,tid in ipairs({{{}}}) do local pair=CivAIArray();pair[1]=Players[{a}]:GetDiplomacy():IsAtWarWith(tid);pair[2]=Players[{b}]:GetDiplomacy():IsAtWarWith(tid);out[tostring(tid)]=pair end;print("CIVAI_JSON|"..CivAIEncode(out))"#,
                    join_i64(&war_targets)
                ))?)?;
                res.as_object_mut()
                    .unwrap()
                    .insert("third_party_wars".into(), v);
            }
            if let Some(creqs) = params.get("city_requests").and_then(|v| v.as_array()) {
                if !creqs.is_empty() {
                    let mut reqs = Vec::new();
                    for r in creqs {
                        let s = req_i64(r.get("seller"), "seller")?;
                        let sc = req_i64(r.get("source"), "source")?;
                        if r.get("x").is_some() {
                            let x = req_i64(r.get("x"), "x")?;
                            let y = req_i64(r.get("y"), "y")?;
                            reqs.push(format!("{{seller={s},source={sc},x={x},y={y}}}"));
                        } else {
                            reqs.push(format!("{{seller={s},source={sc}}}"));
                        }
                    }
                    let v = read_blob(&t.execute_gc(&format!(
                        r#"{head}
local out=CivAIArray()
for _,r in ipairs({{{}}}) do
 local city=nil
 if r.x then for _,p in ipairs({{{a},{b}}}) do for _,c in Players[p]:GetCities():Members() do if c:GetX()==r.x and c:GetY()==r.y then city=c end end end
 else city=Players[r.seller]:GetCities():FindID(r.source) end
 assert(city,"The traded city is missing"); local x,y=city:GetX(),city:GetY()
 out[#out+1]={{seller=r.seller,source_city=r.source,city_id=city:GetID(),x=x,y=y,owner=city:GetOwner(),plot_owner=Map.GetPlot(x,y):GetOwner()}}
end
print("CIVAI_JSON|"..CivAIEncode(out))"#,
                        reqs.join(",")
                    ))?)?;
                    res.as_object_mut()
                        .unwrap()
                        .insert("city_transfers".into(), v);
                }
            }
            if let Some(oreqs) = params.get("occupation_requests").and_then(|v| v.as_array()) {
                if !oreqs.is_empty() {
                    let mut reqs = Vec::new();
                    for r in oreqs {
                        let h = req_i64(r.get("holder"), "holder")?;
                        let f = req_i64(r.get("former"), "former")?;
                        let sc = req_i64(r.get("source"), "source")?;
                        if r.get("x").is_some() {
                            let x = req_i64(r.get("x"), "x")?;
                            let y = req_i64(r.get("y"), "y")?;
                            reqs.push(format!("{{holder={h},former={f},source={sc},x={x},y={y}}}"));
                        } else {
                            reqs.push(format!("{{holder={h},former={f},source={sc}}}"));
                        }
                    }
                    let v = read_blob(&t.execute(
                        &format!(
                            r#"{head}
local out=CivAIArray()
for _,r in ipairs({{{}}}) do
 local c=r.x and CityManager.GetCityAt(r.x,r.y) or CityManager.GetCity(r.holder,r.source)
 assert(c,"Missing occupied city"); local x,y=c:GetX(),c:GetY()
 out[#out+1]={{holder=r.holder,former=r.former,source_city=r.source,city_id=c:GetID(),x=x,y=y,owner=c:GetOwner(),plot_owner=Map.GetPlot(x,y):GetOwner(),occupied=c:IsOccupied(),previous=c:GetOwnerBeforeOccupation(),founder=c:GetOriginalOwner()}}
end
print("CIVAI_JSON|"..CivAIEncode(out))"#,
                            reqs.join(",")
                        ),
                        "InGame",
                    )?)?;
                    res.as_object_mut()
                        .unwrap()
                        .insert("occupation_sites".into(), v);
                }
            }
            if params
                .get("want_works")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let v = read_blob(&t.execute(
                    &format!(
                        r#"{head}{GREAT_WORK_SLOTS_LUA}local out=CivAIArray();for _,p in ipairs({{{a},{b}}}) do for _,row in ipairs(CivAIGreatWorkSlots(assert(Players[p]))) do out[#out+1]=row end end;print('CIVAI_JSON|'..CivAIEncode(out))"#
                    ),
                    "InGame",
                )?)?;
                res.as_object_mut()
                    .unwrap()
                    .insert("great_work_slots_pair".into(), v);
            }
            if params
                .get("want_war")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let v = read_blob(&t.execute_gc(&format!(
                    r#"{head}local p=Players[{a}]:GetDiplomacy();local q=Players[{b}]:GetDiplomacy();local rel=CivAIArray();rel[1]=p:IsAtWarWith({b});rel[2]=q:IsAtWarWith({a});print("CIVAI_JSON|"..CivAIEncode(rel))"#
                ))?)?;
                res.as_object_mut().unwrap().insert("war".into(), v);
            }
            Ok(res)
        }

        "great_work_slots" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let ids = int_array_param(params, "players", "gw_player")?;
            let code = format!(
                r#"{guard}{ser}{GREAT_WORK_SLOTS_LUA}local out=CivAIArray();for _,p in ipairs({{{}}}) do for _,row in ipairs(CivAIGreatWorkSlots(assert(Players[p]))) do out[#out+1]=row end end;print('CIVAI_JSON|'..CivAIEncode(out))"#,
                join_i64(&ids)
            );
            read_blob(&t.execute(&code, "InGame")?)
        }

        "congress_observe" => {
            let human = req_i64(params.get("human"), "human")?;
            let guard = guard_lua(req_str(params.get("game_id"), "game_id")?, human)?;
            let actor = req_i64(params.get("player"), "player")?;
            let turn = req_i64(params.get("turn"), "turn")?;
            let segment = req_i64(params.get("segment"), "segment")?;
            let full_guard = format!(
                r#"{guard}
local actorID={actor};local player=assert(Players[actorID])
assert(player:IsAlive() and player:IsMajor() and not player:IsHuman() and not player:IsTurnActive(),"Expected living nonhuman Congress participant")
assert(Game.GetCurrentGameTurn()=={turn},"Congress turn changed")
local wc=assert(Game.GetWorldCongress());assert(wc:IsInSession() and Game.GetCurrentTurnSegment()=={segment},"Voting phase closed")
"#
            );
            let script = format!("{full_guard}{ser}{CONGRESS_OBSERVE_LUA}");
            let mut last_err = String::new();
            for attempt in 0..20 {
                match t.execute(&script, "InGame") {
                    Ok(lines) => return read_blob(&lines),
                    Err(e)
                        if attempt < 19
                            && (e.contains("Congress turn changed")
                                || e.contains("Voting phase closed")) =>
                    {
                        last_err = e;
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    Err(e) => return Err(e),
                }
            }
            return Err(last_err);
        }

        "religion_city_result" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let owner = req_i64(params.get("owner"), "owner")?;
            let city = req_i64(params.get("city"), "city")?;
            let x = req_i64(params.get("x"), "x")?;
            let y = req_i64(params.get("y"), "y")?;
            let rel_expr = match params.get("religion").and_then(|v| v.as_i64()) {
                Some(rel_id) => rel_id.to_string(),
                None => "r:GetMajorityReligion()".to_string(),
            };
            let code = format!(
                r#"{guard}{ser}
local c=CityManager.GetCity({owner},{city}) or CityManager.GetCityAt({x},{y})
assert(c,"Missing target city"); local r=c:GetReligion()
local out={{owner=c:GetOwner(),city=c:GetID(),religion={rel_expr},pressure=0,followers=0,majority=r:GetMajorityReligion(),other_religions=CivAIArray()}}
for _,row in pairs(r:GetReligionsInCity() or {{}}) do
 local fid=row.Religion; local pr=row.Pressure
 if fid==out.religion then out.pressure=pr or 0; out.followers=row.Followers or 0 elseif fid and fid>=0 and fid~=out.religion and pr and pr>0 then out.other_religions[#out.other_religions+1]={{Religion=fid,Pressure=pr}} end
end
print("CIVAI_JSON|"..CivAIEncode(out))"#
            );
            read_blob(&t.execute(&code, "InGame")?)
        }

        "religion_combat_result" => {
            let guard = guard_lua(
                req_str(params.get("game_id"), "game_id")?,
                req_i64(params.get("human"), "human")?,
            )?;
            let owner = req_i64(params.get("owner"), "owner")?;
            let uid = req_i64(params.get("id"), "id")?;
            let code = format!(
                r#"{guard}{ser}
local e=UnitManager.GetUnit({owner},{uid})
local out={{owner={owner},id={uid},retired=not e or e:IsDead() or e:IsDelayedDeath()}}
if e then out.damage=e:GetDamage() end
print("CIVAI_JSON|"..CivAIEncode(out))"#
            );
            read_blob(&t.execute_gc(&code)?)
        }

        "lightweight_wave_probe" => lightweight_wave_probe(t, params),
        "lightweight_action_probe" => lightweight_action_probe(t, params),

        other => Err(format!("Unknown or forbidden query_name: {other:?}")),
    }
}

fn lightweight_wave_probe(t: &mut dyn TunerExec, params: &Value) -> Result<Value, String> {
    let player = req_i64(params.get("player"), "player")?;
    let turn = req_i64(params.get("turn"), "turn")?;
    let ser = lua_text("serialization.lua")?;
    let need_res = params.get("need_res").and_then(|v| v.as_bool()).unwrap_or(false);
    let need_civ = params.get("need_civ").and_then(|v| v.as_bool()).unwrap_or(false);
    let prod_cids = int_array_param(params, "prod_cids", "cid")?;
    let focus_cids = int_array_param(params, "focus_cids", "cid")?;
    let promo_uids = int_array_param(params, "promo_uids", "uid")?;
    let unit_ids = int_array_param(params, "unit_ids", "uid")?;
    let cs_ids = int_array_param(params, "cs_ids", "cs")?;
    let need_gov_state = params
        .get("need_gov_state")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let need_pol = params.get("need_pol").and_then(|v| v.as_bool()).unwrap_or(false);
    let need_pan = params.get("need_pan").and_then(|v| v.as_bool()).unwrap_or(false);
    let gov_types: Vec<String> = params
        .get("gov_types")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut imp_specs: Vec<(i64, i64, i64)> = Vec::new();
    if let Some(arr) = params.get("imp_specs").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(triple) = item.as_array() {
                if triple.len() == 3 {
                    imp_specs.push((
                        req_i64(Some(&triple[0]), "uid")?,
                        req_i64(Some(&triple[1]), "x")?,
                        req_i64(Some(&triple[2]), "y")?,
                    ));
                }
            }
        }
    }

    let mut gc_parts = vec![format!(
        "local p=Players[{player}]; local out={{turn=Game.GetCurrentGameTurn()}}"
    )];
    if need_res {
        gc_parts.push("local tr=GameInfo.Technologies[p:GetTechs():GetResearchingTech()]; out.current_research=tr and tr.TechnologyType or nil".into());
    }
    if need_civ {
        gc_parts.push("local cr=GameInfo.Civics[p:GetCulture():GetProgressingCivic()]; out.current_civic=cr and cr.CivicType or nil".into());
    }
    if !prod_cids.is_empty() {
        gc_parts.push("out.city_prod={}".into());
        for cid in &prod_cids {
            gc_parts.push(format!(
                r#"local c=p:GetCities():FindID({cid}); out.city_prod["{cid}"]=c and c:GetBuildQueue():CurrentlyBuilding() or nil"#
            ));
        }
    }
    if !imp_specs.is_empty() {
        gc_parts.push("out.imp_plots={}; out.imp_units={}".into());
        for (uid, tx, ty) in &imp_specs {
            gc_parts.push(format!(
                r#"do local pl=Map.GetPlot({tx},{ty})
if pl then
  local ir=GameInfo.Improvements[pl:GetImprovementType()]
  out.imp_plots["{tx},{ty}"]={{improvement=ir and ir.ImprovementType or nil,improvement_pillaged=(ir~=nil) and pl:IsImprovementPillaged() or false,improvement_observed=true}}
end
local u=p:GetUnits():FindID({uid})
if u and not u:IsDead() and not u:IsDelayedDeath() then
  out.imp_units["{uid}"]={{alive=true,build_charges=u:GetBuildCharges(),moves=u:GetMovesRemaining()}}
else
  out.imp_units["{uid}"]={{alive=false}}
end end"#
            ));
        }
    }
    if !unit_ids.is_empty() {
        gc_parts.push(
            "out.gc_units={}; local uc=0; for _,mu in p:GetUnits():Members() do if not mu:IsDead() and not mu:IsDelayedDeath() then uc=uc+1 end end; out.unit_count=uc".into(),
        );
        for uid in &unit_ids {
            gc_parts.push(format!(
                r#"do local u=p:GetUnits():FindID({uid})
if u and not u:IsDead() and not u:IsDelayedDeath() then
  local ptype=nil; local ptarget=nil
  if u:HasPendingOperations() then
    local opHash=u:GetOperationType()
    for r in GameInfo.UnitOperations() do if r.Hash==opHash then ptype=r.OperationType; break end end
    local px,py=u:GetOperationParameter(UnitOperationTypes.PARAM_TARGET_LOCATION)
    if px and py then ptarget={{x=px,y=py}} end
  end
  out.gc_units["{uid}"]={{x=u:GetX(),y=u:GetY(),moves=u:GetMovesRemaining(),damage=u:GetDamage(),pending_operation_type=ptype,pending_target=ptarget}}
end end"#
            ));
        }
    }
    gc_parts.push(r#"print("CIVAI_JSON|"..CivAIEncode(out))"#.into());
    let gc = read_blob(&t.execute_gc(&format!("{ser}\n{}", gc_parts.join("\n")))?)?;
    if gc.get("turn").and_then(|v| v.as_i64()) != Some(turn) {
        return Ok(Value::Null);
    }

    let mut ig = Value::Null;
    if !focus_cids.is_empty()
        || !promo_uids.is_empty()
        || need_gov_state
        || need_pol
        || need_pan
        || !cs_ids.is_empty()
        || !gov_types.is_empty()
        || !unit_ids.is_empty()
    {
        let mut ig_parts = vec![format!("local p=Players[{player}]; local out={{}}")];
        if !focus_cids.is_empty() {
            ig_parts.push("out.focus={}".into());
            for cid in &focus_cids {
                ig_parts.push(format!(
                    r#"local c=CityManager.GetCity({player},{cid}); if c then local g=c:GetGrowth(); out.focus["{cid}"]=g:GetCityGrowthFocus() end"#
                ));
            }
        }
        if !promo_uids.is_empty() {
            ig_parts.push("out.promos={}".into());
            for uid in &promo_uids {
                ig_parts.push(format!(
                    r#"local u=UnitManager.GetUnit({player},{uid}); if u then local pr=u:GetExperience(); local e=CivAIArray(); for row in GameInfo.UnitPromotions() do if pr:HasPromotion(row.Index) then e[#e+1]=row.UnitPromotionType end end; out.promos["{uid}"]={{promotions=e,can_promote=pr:CanPromote(),moves=u:GetMovesRemaining()}} end"#
                ));
            }
        }
        if need_gov_state || need_pol {
            ig_parts.push(
                "local cu=p:GetCulture(); local tr=p:GetTreasury(); local gr=GameInfo.Governments[cu:GetCurrentGovernment()]; local sl=CivAIArray(); for si=0,cu:GetNumPolicySlots()-1 do local pi=cu:GetSlotPolicy(si); local pr=pi and pi>=0 and GameInfo.Policies[pi] or nil; sl[#sl+1]={slot=si,policy=pr and pr.PolicyType or nil} end; out.politics={government=gr and gr.GovernmentType or nil,policy_change_cost=cu:GetCostToUnlockPolicies(),policy_unlock_yield=cu:GetUnlockPoliciesYield(),can_change_policies=cu:CanChangePolicies(),can_unlock_policies=cu:CanUnlockPolicies(),slots=sl}; out.treasury=tr and tr:GetGoldBalance() or nil; local rel=p:GetReligion(); out.faith=rel and rel:GetFaithBalance() or nil".into(),
            );
        }
        if need_pan {
            ig_parts.push("local rel=p:GetReligion(); local pb=rel and rel:GetPantheon() or -1; local brow=pb>=0 and GameInfo.Beliefs[pb] or nil; out.pantheon=brow and brow.BeliefType or nil".into());
        }
        if !cs_ids.is_empty() {
            ig_parts.push(
                "out.envoys_available=p:GetInfluence():GetTokensToGive(); out.cs_envoys={}".into(),
            );
            for csid in &cs_ids {
                ig_parts.push(format!(
                    r#"local cs=Players[{csid}]; if cs then local inf=cs:GetInfluence(); out.cs_envoys["{csid}"]={{envoys=inf:GetTokensReceived({player}),suzerain=inf:GetSuzerain()}} end"#
                ));
            }
        }
        if !gov_types.is_empty() {
            ig_parts.push("local gv=p:GetGovernors(); out.governors={points_available=gv:GetGovernorPoints()-gv:GetGovernorPointsSpent(),types={}}; for _,m in gv:GetGovernorList():Members() do local gt=GameInfo.Governors[m:GetType()]; if gt then local prs=CivAIArray(); for pr in GameInfo.GovernorPromotions() do if m:HasPromotion(pr.Index) then prs[#prs+1]=pr.GovernorPromotionType end end; local cid=m:GetAssignedCity() and m:GetAssignedCity():GetID() or nil; out.governors.types[#out.governors.types+1]={type=gt.GovernorType,appointed=true,assigned_city=cid,established=m:IsEstablished(),promotions=prs} end end".into());
        }
        if !unit_ids.is_empty() {
            ig_parts.push("out.ig_units={}".into());
            for uid in &unit_ids {
                ig_parts.push(format!(
                    r#"do local u=UnitManager.GetUnit({player},{uid}); if u then local act=u:GetActivityType(); local an=nil; for r in GameInfo.ActivityTypes or {{}} do end; local okMv,canMv=pcall(UnitManager.CanStartOperation,u,UnitOperationTypes.MOVE_TO,nil,{{}},true); out.ig_units["{uid}"]={{x=u:GetX(),y=u:GetY(),moves=u:GetMovesRemaining(),damage=u:GetDamage(),ready_to_move=(okMv and canMv==true) or false}} end end"#
                ));
            }
        }
        ig_parts.push(r#"print("CIVAI_JSON|"..CivAIEncode(out))"#.into());
        ig = read_blob(&t.execute(&format!("{ser}\n{}", ig_parts.join("\n")), "InGame")?)?;
    }
    Ok(json!({"gc": gc, "ig": ig}))
}

fn lightweight_action_probe(t: &mut dyn TunerExec, params: &Value) -> Result<Value, String> {
    let player = req_i64(params.get("player"), "player")?;
    let kind = req_str(params.get("kind"), "kind")?;
    let ser = lua_text("serialization.lua")?;
    match kind {
        "set_research" => {
            let lines = t.execute_gc(&format!(
                r#"local te=Players[{player}]:GetTechs();local r=GameInfo.Technologies[te:GetResearchingTech()];print("CIVAI_LW|"..tostring(r and r.TechnologyType or "NONE"))"#
            ))?;
            let val = lines.iter().find_map(|l| l.strip_prefix("CIVAI_LW|"));
            Ok(json!({"val": val}))
        }
        "set_civic" => {
            let lines = t.execute_gc(&format!(
                r#"local cu=Players[{player}]:GetCulture();local r=GameInfo.Civics[cu:GetProgressingCivic()];print("CIVAI_LW|"..tostring(r and r.CivicType or "NONE"))"#
            ))?;
            let val = lines.iter().find_map(|l| l.strip_prefix("CIVAI_LW|"));
            Ok(json!({"val": val}))
        }
        "production" => {
            let cid = req_i64(params.get("city_id"), "city_id")?;
            let lines = t.execute_gc(&format!(
                r#"local c=Players[{player}]:GetCities():FindID({cid});print("CIVAI_LW|"..tostring(c and c:GetBuildQueue():CurrentlyBuilding() or "NONE"))"#
            ))?;
            let val = lines.iter().find_map(|l| l.strip_prefix("CIVAI_LW|"));
            Ok(json!({"val": val}))
        }
        "move_to" => {
            let uid = req_i64(params.get("unit_id"), "unit_id")?;
            read_blob(&t.execute_gc(&format!(
                r#"{ser}
local p=Players[{player}]; local u=p:GetUnits():FindID({uid})
if not u or u:IsDead() or u:IsDelayedDeath() then print("CIVAI_JSON|"..CivAIEncode({{missing=true}})); return end
local ptype=nil; local ptarget=nil
if u:HasPendingOperations() then
 local oh=u:GetOperationType(); for r in GameInfo.UnitOperations() do if r.Hash==oh then ptype=r.OperationType; break end end
 local px,py=u:GetOperationParameter(UnitOperationTypes.PARAM_TARGET_LOCATION)
 if px and py then ptarget={{x=px,y=py}} end
end
local uc=0; for _,mu in p:GetUnits():Members() do if not mu:IsDead() and not mu:IsDelayedDeath() then uc=uc+1 end end
print("CIVAI_JSON|"..CivAIEncode({{x=u:GetX(),y=u:GetY(),moves=u:GetMovesRemaining(),damage=u:GetDamage(),pending_operation_type=ptype,pending_target=ptarget,unit_count=uc}}))"#
            ))?)
        }
        "unit_stance" => {
            let uid = req_i64(params.get("unit_id"), "unit_id")?;
            read_blob(&t.execute(
                &format!(
                    r#"{ser}
local u=UnitManager.GetUnit({player},{uid})
if not u then print("CIVAI_JSON|"..CivAIEncode({{missing=true}})); return end
local at=u:GetActivityType()
local actName=nil
if at==ActivityTypes.ACTIVITY_SLEEP then actName="ACTIVITY_SLEEP"
elseif at==ActivityTypes.ACTIVITY_HOLD then actName="ACTIVITY_HOLD"
elseif at==ActivityTypes.ACTIVITY_FORTIFY then actName="ACTIVITY_FORTIFY"
elseif at==ActivityTypes.ACTIVITY_HEAL then actName="ACTIVITY_HEAL"
elseif at==ActivityTypes.ACTIVITY_SENTRY then actName="ACTIVITY_SENTRY" end
print("CIVAI_JSON|"..CivAIEncode({{activity=actName,moves=u:GetMovesRemaining(),x=u:GetX(),y=u:GetY()}}))"#
                ),
                "InGame",
            )?)
        }
        _ => Ok(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_items_by_id_preserves_gamecore_unit_spread_charges() {
        let mut state = json!({
            "units": [{
                "id": 5373980,
                "moves": 0,
                "spread_charges": 3,
                "religious_heal_charges": 0,
                "religion": 7
            }]
        });
        let stale_ingame = json!({
            "units": [{
                "id": 5373980,
                "moves": 4,
                "spread_charges": 4,
                "religious_heal_charges": 1,
                "religion": 7,
                "activity": "ACTIVITY_AWAKE"
            }]
        });
        merge_items_by_id(state.as_object_mut().unwrap(), "units", &stale_ingame);
        let u = &state["units"][0];
        assert_eq!(u["moves"], 0);
        assert_eq!(u["spread_charges"], 3);
        assert_eq!(u["religious_heal_charges"], 0);
        assert_eq!(u["activity"], "ACTIVITY_AWAKE");
    }

    #[test]
    fn mark_session_unlocks_natural_wonder_popup_instead_of_raw_dequeue() {
        struct RecordingTuner {
            st: BTreeMap<i32, String>,
            calls: Vec<(String, String)>,
        }
        impl TunerExec for RecordingTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                lua: &str,
                context: &str,
                _timeout: Option<std::time::Duration>,
            ) -> Result<Vec<String>, String> {
                self.calls.push((context.to_string(), lua.to_string()));
                if context == "GameCore_Tuner" {
                    return Ok(vec![
                        "CIVAI_DID_REVEAL=1".to_string(),
                        "FINAL_GID=CivAI_Test".to_string(),
                    ]);
                }
                Ok(vec![])
            }
        }
        let mut t = RecordingTuner {
            st: BTreeMap::new(),
            calls: Vec::new(),
        };
        let res = mark_session(&mut t, "CivAI_Test", "live", true).unwrap();
        assert_eq!(res["game_id"], "CivAI_Test");
        assert!(t.calls[0].1.contains("CIVAI_HUMAN_PLOTS_REVEALED"));
        assert!(t
            .calls
            .iter()
            .any(|(ctx, lua)| ctx == "NaturalWonderPopup" && lua.contains("OnLocalPlayerTurnEnd")));
        assert!(!t
            .calls
            .iter()
            .any(|(_, lua)| lua.contains("UIManager:DequeuePopup")));
    }

    #[test]
    fn game_context_queries_difficulty_and_origin_human_readonly() {
        struct ContextTuner {
            st: BTreeMap<i32, String>,
            captured_lua: String,
        }
        impl TunerExec for ContextTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                lua: &str,
                _context: &str,
                _timeout: Option<std::time::Duration>,
            ) -> Result<Vec<String>, String> {
                self.captured_lua = lua.to_string();
                Ok(vec![
                    r#"CIVAI_JSON|{"game_id":"g1","turn":1,"human":0,"autoplay_active":false,"origin_human_id":0,"difficulty":"DIFFICULTY_DEITY","is_multiplayer":false,"ruleset":"RULESET_EXPANSION_2","players":[{"id":0,"human":true,"alive":true},{"id":1,"human":false,"alive":true}]}"#.to_string(),
                ])
            }
        }
        let mut t = ContextTuner {
            st: BTreeMap::new(),
            captured_lua: String::new(),
        };
        let ctx = game_context(&mut t).unwrap();
        assert_eq!(ctx["difficulty"], "DIFFICULTY_DEITY");
        assert_eq!(ctx["origin_human_id"], 0);
        assert!(t.captured_lua.contains("GetHandicapTypeID"));
        assert!(t.captured_lua.contains("GameInfo.Difficulties"));
        assert!(t.captured_lua.contains("origin_human_id=origin_human_id"));
        assert!(t.captured_lua.contains("difficulty=difficulty"));
        assert!(!t.captured_lua.contains("AttachModifierByID"));
        assert!(!t.captured_lua.contains("InitUnit"));
    }

    #[test]
    fn congress_observe_supports_observer_mode_and_nil_safe_proposals() {
        struct ObserveTuner {
            st: BTreeMap<i32, String>,
            captured_lua: String,
        }
        impl TunerExec for ObserveTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                lua: &str,
                _context: &str,
                _timeout: Option<std::time::Duration>,
            ) -> Result<Vec<String>, String> {
                self.captured_lua = lua.to_string();
                Ok(vec![
                    r#"CIVAI_JSON|{"turn":51,"segment":-1255512453,"actor":1,"resolutions":[],"proposals":[]}"#.to_string(),
                ])
            }
        }
        let mut t = ObserveTuner {
            st: BTreeMap::new(),
            captured_lua: String::new(),
        };
        let params = json!({
            "game_id": "CivAI_obs_wc",
            "human": 1000,
            "player": 1,
            "turn": 51,
            "segment": -1255512453
        });
        let out = run_named_query(&mut t, None, "congress_observe", &params).unwrap();
        assert_eq!(out["turn"], 51);
        assert!(t.captured_lua.contains("Game.GetCurrentGameTurn()==51"));
        assert!(t.captured_lua.contains("wc:IsInSession() and Game.GetCurrentTurnSegment()==-1255512453"));
        assert!(!t.captured_lua.contains("Players[1000]:IsTurnActive()"));
        assert!(t.captured_lua.contains("proposals and proposals.Proposals or {}"));
    }

    #[test]
    fn great_work_slots_lua_extracts_era_and_origin_civ() {
        assert!(GREAT_WORK_SLOTS_LUA.contains("Game.GetGreatWorkPlayer"));
        assert!(GREAT_WORK_SLOTS_LUA.contains("Game.GetGreatWorkDataFromIndex"));
        assert!(GREAT_WORK_SLOTS_LUA.contains("data.era"));
        assert!(GREAT_WORK_SLOTS_LUA.contains("data.origin_civ"));
        assert!(GREAT_WORK_SLOTS_LUA.contains("GetCivilizationTypeName"));
    }

    #[test]
    fn lua_snapshot_assets_use_verified_apis_and_preserve_fow_guard() {
        let ingame = lua_text("ingame_snapshot.lua").unwrap();
        for cmd in [
            "UNITCOMMAND_PROJECT_PRODUCTION",
            "UNITCOMMAND_WONDER_PRODUCTION",
            "UNITCOMMAND_DISTRICT_PRODUCTION",
            "UNITCOMMAND_BUILDING_PRODUCTION",
            "UNITCOMMAND_CONDEMN_HERETIC",
            "UNITCOMMAND_PLUNDER_TRADE_ROUTE",
            "UNITCOMMAND_AIRLIFT",
            "UNITCOMMAND_PARADROP",
        ] {
            assert!(ingame.contains(cmd), "ingame_snapshot.lua missing {cmd}");
        }
        for legacy in [
            "UNITOPERATION_PROJECT_PRODUCTION",
            "UNITOPERATION_WONDER_PRODUCTION",
            "UNITOPERATION_DISTRICT_PRODUCTION",
            "UNITOPERATION_BUILDING_PRODUCTION",
            "UNITOPERATION_CONDEMN_HERETIC",
            "UNITOPERATION_PLUNDER_TRADE_ROUTE",
            "UNITOPERATION_AIRLIFT",
            "UNITOPERATION_PARADROP",
        ] {
            assert!(
                !ingame.contains(legacy),
                "ingame_snapshot.lua must not probe legacy {legacy}"
            );
        }

        let ext = lua_text("extended_snapshot.lua").unwrap();
        assert!(ext.contains("GetPower"));
        assert!(ext.contains("GetRequiredPower"));
        assert!(ext.contains("GetFreePower"));
        assert!(ext.contains("GetTemporaryPower"));
        assert!(ext.contains("IsFullyPowered"));
        assert!(ext.contains("IsFullyPoweredByActiveProject"));
        assert!(ext.contains("power_required"));
        assert!(ext.contains("power_generated"));
        assert!(ext.contains("is_powered"));
        assert!(
            !ext.contains("GetGeneratedPower("),
            "Civ 6 CityPower has no GetGeneratedPower() method"
        );

        let ps = lua_text("player_snapshot.lua").unwrap();
        assert!(ps.contains("second_most_envoys"));
        assert!(ps.contains("PlayerManager.GetAliveMajorIDs"));
        assert!(ps.contains("GetTokensReceived"));

        let snap = lua_text("snapshot.lua").unwrap();
        assert!(snap.contains("game_speed=read("));
        assert!(snap.contains("speed_cost_multiplier=read("));
        assert!(snap.contains("enabled_game_modes=read("));
        assert!(ingame.contains("MapConfiguration.GetScript"));
        assert!(snap.contains("GI.wonders"));
        assert!(snap.contains("wondersReady"));
        assert!(snap.contains("GetWonderType"));
        assert!(snap.contains("IsWonderComplete"));
        assert!(snap.contains("IsNationalPark"));
        assert!(snap.contains("tile.national_park"));
        let vis_guard = snap
            .find("if tile.visible or tile.owner==pid then")
            .expect("missing FOW visibility guard in snapshot.lua");
        let vis_block = &snap[vis_guard..];
        let next_vis = vis_block
            .find("if tile.visible then")
            .expect("missing visible-only block after visibility guard");
        let guarded = &vis_block[..next_vis];
        assert!(guarded.contains("tile.district"));
        assert!(guarded.contains("tile.wonder"));
        assert!(guarded.contains("tile.national_park"));
        assert!(
            !snap[..vis_guard].contains("tile.district")
                && !snap[..vis_guard].contains("tile.wonder")
                && !snap[..vis_guard].contains("tile.national_park"),
            "district/wonder/national_park must not be emitted outside FOW guard"
        );
    }

    #[test]
    fn available_trade_terms_uses_engine_luxury_duration_with_game_speed_fallback() {
        struct CaptureTuner {
            st: BTreeMap<i32, String>,
            captured_lua: String,
        }
        impl TunerExec for CaptureTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                lua: &str,
                _context: &str,
                _timeout: Option<std::time::Duration>,
            ) -> Result<Vec<String>, String> {
                self.captured_lua = lua.to_string();
                Ok(vec![
                    r#"CIVAI_JSON|[{"target":0,"slots":[{"type":-1069574269,"subtype":0,"from":1,"duration":45,"value_type":5,"minimum":null,"maximum":1,"name":"RESOURCE_SILK"}],"work_exchanges":[],"can_demand":false}]"#.to_string(),
                ])
            }
        }
        let mut t = CaptureTuner {
            st: BTreeMap::new(),
            captured_lua: String::new(),
        };
        let params = json!({
            "game_id": "CivAI_epic_lux",
            "human": 0,
            "actor": 1,
            "targets": [0]
        });
        let res = run_named_query(&mut t, None, "available_trade_terms", &params).unwrap();
        assert_eq!(res[0]["slots"][0]["duration"], 45);
        assert!(
            !t.captured_lua.contains("RESOURCECLASS_LUXURY' then duration=30"),
            "luxury duration must not be hardcoded to 30 turns"
        );
        assert!(t.captured_lua.contains("entry.Duration>0"));
        assert!(t.captured_lua.contains("GameConfiguration.GetGameSpeedType"));
        assert!(t.captured_lua.contains("GameInfo.GameSpeeds"));
        assert!(t.captured_lua.contains("CostMultiplier"));
        assert!(t.captured_lua.contains("30*spMult/100+0.5"));
    }

    #[test]
    fn snapshot_observe_ex_delta_mirror_tracks_gc_and_ingame_city_overlays() {
        clear_property_cache();
        struct DeltaMockTuner {
            st: BTreeMap<i32, String>,
            step: usize,
            calls: Vec<(String, String)>,
        }
        impl TunerExec for DeltaMockTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                lua: &str,
                context: &str,
                _timeout: Option<std::time::Duration>,
            ) -> Result<Vec<String>, String> {
                self.calls.push((context.to_string(), lua.to_string()));
                if context == "GameCore_Tuner" {
                    self.step += 1;
                    let payload = if self.step == 1 {
                        json!({
                            "game_id": "CivAI_delta_1",
                            "game_seed": 42,
                            "player_id": 1,
                            "human_player_id": 0,
                            "turn": 15,
                            "map": [
                                {"index": 0, "x": 1, "y": 1, "terrain": "TERRAIN_PLAINS", "visible": true, "units": []},
                                {"index": 1, "x": 2, "y": 1, "terrain": "TERRAIN_GRASS", "visible": true, "units": [], "city": {"owner": 2, "id": 10, "name": "CityA", "population": 4}}
                            ],
                            "map_is_delta": false,
                            "map_base_seq": 0,
                            "map_seq": 1,
                            "map_total": 2,
                            "units": [],
                            "cities": [],
                            "capabilities": {},
                            "warnings": [],
                            "_core_resources": {"player": 1, "resources": [{"type": "RESOURCE_IRON", "index": 1, "hash": 1, "name": "Iron", "class": "RESOURCECLASS_STRATEGIC", "accumulates": true, "revealed_by_tech": true, "amount": 10}]}
                        })
                    } else {
                        // Step 2: GameCore saw zero tile changes, so Lua returns empty delta!
                        json!({
                            "game_id": "CivAI_delta_1",
                            "game_seed": 42,
                            "player_id": 1,
                            "human_player_id": 0,
                            "turn": 15,
                            "map": [],
                            "map_is_delta": true,
                            "map_base_seq": 1,
                            "map_seq": 2,
                            "map_total": 2,
                            "units": [],
                            "cities": [],
                            "capabilities": {},
                            "warnings": [],
                            "_core_resources": {"player": 1, "resources": [{"type": "RESOURCE_IRON", "index": 1, "hash": 1, "name": "Iron", "class": "RESOURCECLASS_STRATEGIC", "accumulates": true, "revealed_by_tech": true, "amount": 10}]}
                        })
                    };
                    return Ok(vec![format!("CIVAI_JSON|{payload}")]);
                }
                // InGame bundle: on step 2, city at (2,1) took outer_damage=35!
                let outer_dmg = if self.step == 1 { 0 } else { 35 };
                let ig = json!({
                    "extra": {
                        "units": [],
                        "cities": [],
                        "visible_city_defenses": [
                            {"x": 2, "y": 1, "garrison_damage": 0, "max_garrison_hp": 200, "outer_damage": outer_dmg, "max_outer_hp": 50, "defense_strength": 30, "besieged": false}
                        ],
                        "warnings": []
                    },
                    "extended": {
                        "units": [],
                        "cities": [],
                        "visible_city_religions": [],
                        "great_work_slots": [],
                        "warnings": []
                    },
                    "player": {"religion": {}, "warnings": []},
                    "ui_resources": {"player": 1, "resources": [{"type": "RESOURCE_IRON", "index": 1, "amount": 10, "exported": 0, "cap": 50, "reserved": 0, "accumulation_per_turn": 2, "import_per_turn": 0, "bonus_per_turn": 0, "unit_demand_per_turn": 0, "power_demand_per_turn": 0}]}
                });
                Ok(vec![format!("CIVAI_JSON|{ig}")])
            }
        }
        let mut t = DeltaMockTuner {
            st: BTreeMap::new(),
            step: 0,
            calls: Vec::new(),
        };
        // First observe: full map + fused resources (ONLY 2 FireTuner calls total!)
        let s1 = snapshot_observe_ex(
            &mut t,
            None,
            1,
            SnapshotOptions {
                for_interrupt: false,
                snap_mode: "full_w1",
                delta_map: true,
                known_map_seq: 0,
            },
        )
        .unwrap();
        assert_eq!(t.calls.len(), 2, "fused GC+InGame snapshot must take only 2 FireTuner calls");
        assert_eq!(s1["map_is_delta"], json!(false));
        assert_eq!(s1["map_seq"], json!(1));
        assert_eq!(s1["map"].as_array().unwrap().len(), 2);
        assert_eq!(s1["map"][1]["city"]["outer_damage"], json!(0));
        assert_eq!(s1["resource_inventory"][0]["type"], json!("RESOURCE_IRON"));

        // Second observe with delta_map=true, known_map_seq=1:
        // GameCore sent 0 tiles, but InGame outer_damage changed -> WS delta MUST contain ONLY the city tile!
        let s2 = snapshot_observe_ex(
            &mut t,
            None,
            1,
            SnapshotOptions {
                for_interrupt: false,
                snap_mode: "fast_wave",
                delta_map: true,
                known_map_seq: 1,
            },
        )
        .unwrap();
        assert_eq!(t.calls.len(), 4);
        assert_eq!(s2["map_is_delta"], json!(true));
        assert_eq!(s2["map_base_seq"], json!(1));
        assert_eq!(s2["map_seq"], json!(2));
        assert_eq!(s2["map_total"], json!(2));
        let delta_tiles = s2["map"].as_array().unwrap();
        assert_eq!(delta_tiles.len(), 1);
        assert_eq!(delta_tiles[0]["index"], json!(1));
        assert_eq!(delta_tiles[0]["city"]["outer_damage"], json!(35));
    }

    #[test]
    fn memory_get_multi_batches_keys_into_single_roundtrip_and_caches_hits() {
        clear_property_cache();
        struct MemTuner {
            st: BTreeMap<i32, String>,
            calls: usize,
        }
        impl TunerExec for MemTuner {
            fn states(&self) -> &BTreeMap<i32, String> {
                &self.st
            }
            fn execute_with_timeout(
                &mut self,
                lua: &str,
                _context: &str,
                _timeout: Option<std::time::Duration>,
            ) -> Result<Vec<String>, String> {
                self.calls += 1;
                if self.calls == 1 {
                    assert!(lua.contains("CIVAI_DEAL_JOURNAL_V1"));
                    assert!(lua.contains("CIVAI_DIPLOMACY_V1"));
                    return Ok(vec![
                        r#"CIVAI_JSON|{"CIVAI_DEAL_JOURNAL_V1":{"hit":false,"value":"{\"j\":1}"},"CIVAI_DIPLOMACY_V1":{"hit":false,"value":null}}"#.to_string(),
                    ]);
                }
                // Second call: both keys report hit=true without returning raw payload!
                Ok(vec![
                    r#"CIVAI_JSON|{"CIVAI_DEAL_JOURNAL_V1":{"hit":true},"CIVAI_DIPLOMACY_V1":{"hit":true}}"#.to_string(),
                ])
            }
        }
        let mut t = MemTuner {
            st: BTreeMap::new(),
            calls: 0,
        };
        let keys = ["CIVAI_DEAL_JOURNAL_V1", "CIVAI_DIPLOMACY_V1"];
        let r1 = memory_get_multi(&mut t, "CivAI_mem_test", 0, &keys).unwrap();
        assert_eq!(t.calls, 1);
        assert_eq!(r1["CIVAI_DEAL_JOURNAL_V1"], json!("{\"j\":1}"));
        assert_eq!(r1["CIVAI_DIPLOMACY_V1"], Value::Null);

        let r2 = memory_get_multi(&mut t, "CivAI_mem_test", 0, &keys).unwrap();
        assert_eq!(t.calls, 2);
        assert_eq!(r2["CIVAI_DEAL_JOURNAL_V1"], json!("{\"j\":1}"));
        assert_eq!(r2["CIVAI_DIPLOMACY_V1"], Value::Null);
    }

    #[test]
    fn action_receipt_property_is_readable_only() {
        assert!(valid_read_prop_key("CIVAI_ACTION_int-t58-p2-255448-0").is_ok());
        assert!(valid_write_prop_key("CIVAI_ACTION_int-t58-p2-255448-0").is_err());
        assert!(valid_read_prop_key("ARBITRARY_KEY").is_err());
    }
}
