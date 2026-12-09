-- Observations and interface discovery only; no recommendations or scores.
local pid = CIVAI_PLAYER
local p = assert(Players[pid], "Target player missing")
assert(not p:IsHuman(), "Refusing to target a human civilization")
assert(not GameConfiguration.IsAnyMultiplayer(), "Single-player prototype only")
local function arr() return setmetatable({}, {__jsonarray=true}) end
local function quote(s)
  return '"'..tostring(s):gsub('\\','\\\\'):gsub('"','\\"'):gsub('[%z\1-\31]',function(c) return string.format('\\u%04x',string.byte(c)) end)..'"'
end
local function json(v)
  if v == nil then return 'null' end
  if type(v)=='string' then return quote(v) end
  if type(v)=='number' or type(v)=='boolean' then return tostring(v) end
  assert(type(v)=='table','Unsupported JSON type')
  local parts={}
  if getmetatable(v) and getmetatable(v).__jsonarray then
    for _,x in ipairs(v)do parts[#parts+1]=json(x)end
    return '['..table.concat(parts,',')..']'
  end
  for k,x in pairs(v)do parts[#parts+1]=quote(k)..':'..json(x)end
  table.sort(parts)
  return '{'..table.concat(parts,',')..'}'
end
local warnings=arr()
local function read(label,fn)
  local ok,v=pcall(fn)
  if ok then return v end
  warnings[#warnings+1]=label..': '..tostring(v)
  return nil
end
local function method(obj,name) return read('method.'..name,function()return type(obj[name])=='function'end)==true end
local cfg=PlayerConfigurations[pid]
local techs=p:GetTechs()
local culture=p:GetCulture()
local mil=p:GetAi_Military()
local diplo=p:GetDiplomacy()
local aiDiplo=p:GetAi_Diplomacy()
local out={
  schema_version=1, player_id=pid, human_player_id=Game.GetLocalPlayer(),
  turn=Game.GetCurrentGameTurn(),
  religion={inquisition_launched=read('religion.inquisition_launched',function()
    return p:GetReligion():HasLaunchedInquisition()
  end)},
  game_seed=GameConfiguration.GetValue('GAME_SYNC_RANDOM_SEED'), game_id=Game:GetProperty('CIVAI_TEST_ID'),
  game_speed=read('game_speed',function() local gs=GameConfiguration.GetGameSpeedType(); local r=gs and GameInfo.GameSpeeds[gs]; return r and r.GameSpeedType end),
  speed_cost_multiplier=read('speed_cost_multiplier',function() local gs=GameConfiguration.GetGameSpeedType(); local r=gs and GameInfo.GameSpeeds[gs]; return r and r.CostMultiplier end),
  enabled_game_modes=read('enabled_game_modes',function()
    local modes=arr()
    for _,k in ipairs({'GAMEMODE_SECRETSOCIETIES','GAMEMODE_MONOPOLIES','GAMEMODE_HEROES','GAMEMODE_BARBARIAN_CLANS','GAMEMODE_TREE_RANDOMIZER','GAMEMODE_DRAMATICAGES','GAMEMODE_APOCALYPSE','GAMEMODE_TOWERDEFENSE'}) do
      local v=GameConfiguration.GetValue(k)
      if v==1 or v==true then modes[#modes+1]=k end
    end
    return modes
  end),
  map_width=read('map_width',function()local w,_=Map.GetGridSize();return w end),
  map_height=read('map_height',function()local _,h=Map.GetGridSize();return h end),
  leader=cfg:GetLeaderTypeName(), civilization=cfg:GetCivilizationTypeName(),
  current_research=read('research',function() local r=GameInfo.Technologies[techs:GetResearchingTech()];return r and r.TechnologyType end),
  current_civic=read('civic',function() local r=GameInfo.Civics[culture:GetProgressingCivic()];return r and r.CivicType end),
  treasury=read('gold',function()return p:GetTreasury():GetGoldBalance()end),
  gold_yield=read('gold_yield',function()return p:GetTreasury():GetGoldYield()end),
  total_maintenance=read('total_maintenance',function()return p:GetTreasury():GetTotalMaintenance()end),
  gold_per_turn=read('gold_per_turn',function()return p:GetTreasury():GetGoldYield()-p:GetTreasury():GetTotalMaintenance()end),
  science=read('science',function()return techs:GetScienceYield()end),
  culture=read('culture',function()return culture:GetCultureYield()end),
  capabilities={set_research=method(techs,'SetResearchingTech'),set_civic=method(culture,'SetProgressingCivic'),
    military_operation=method(mil,'StartScriptedOperationWithTargetAndRally'),
    assign_military_unit=method(mil,'AddUnitToScriptedOperation'),
    prepare_war=method(mil,'PrepareForWarWith'),set_military_rival=method(mil,'SetRival'),
    declare_war=method(diplo,'DeclareWarOn') and method(diplo,'CanDeclareWarOn'),
    -- Production/unit/local-player APIs are probed separately in InGame.
    production=false,unit_operation=false},
  research_options=arr(),civic_options=arr(),completed_techs=arr(),completed_civics=arr(),
  cities=arr(),units=arr(),retired_units=arr(),known_players=arr(),map=arr(),military_operation_types=arr(),warnings=warnings
}
-- Cache static GameInfo lookup tables once per GameCore Lua VM to avoid ~15,000 SQLite lookups per snapshot.
local GI=CIVAI_SNAP_GI_CACHE
if not GI or not GI.wondersReady then
  GI={terrains={},features={},resources={},improvements={},districts={},districtBase={},wonders={},units={},continents={},techIdx={},civicIdx={},builderImps={},techBoosts={},civicBoosts={},techBoostPct={},civicBoostPct={},techLeads={},civicLeads={},techUnlocks={},civicPrereqs={},boostsReady=true,unlocksReady=true,continentsReady=true,wondersReady=true}
  for r in GameInfo.Terrains() do GI.terrains[r.Index]=r.TerrainType end
  for r in GameInfo.Features() do GI.features[r.Index]=r.FeatureType end
  pcall(function() for r in GameInfo.Continents() do GI.continents[r.Index]=r.ContinentType end end)
  for r in GameInfo.Technologies() do GI.techIdx[r.TechnologyType]=r.Index end
  for r in GameInfo.Civics() do GI.civicIdx[r.CivicType]=r.Index end
  for r in GameInfo.Resources() do GI.resources[r.Index]={type=r.ResourceType,techIdx=r.PrereqTech and GI.techIdx[r.PrereqTech] or nil} end
  for r in GameInfo.Improvements() do GI.improvements[r.Index]=r.ImprovementType end
  for r in GameInfo.Districts() do GI.districts[r.Index]=r.DistrictType end
  for r in GameInfo.DistrictReplaces() do GI.districtBase[r.CivUniqueDistrictType]=r.ReplacesDistrictType end
  for r in GameInfo.Units() do GI.units[r.Index]=r.UnitType end
  for u in GameInfo.Units() do
    if u.PrereqTech then local t=GI.techUnlocks[u.PrereqTech]; if not t then t={}; GI.techUnlocks[u.PrereqTech]=t end; t[#t+1]=u.UnitType end
  end
  for b in GameInfo.Buildings() do
    if b.IsWonder then GI.wonders[b.Index]=b.BuildingType end
    if b.PrereqTech then local t=GI.techUnlocks[b.PrereqTech]; if not t then t={}; GI.techUnlocks[b.PrereqTech]=t end; t[#t+1]=b.BuildingType end
  end
  for d in GameInfo.Districts() do
    if d.PrereqTech then local t=GI.techUnlocks[d.PrereqTech]; if not t then t={}; GI.techUnlocks[d.PrereqTech]=t end; t[#t+1]=d.DistrictType end
  end
  for b in GameInfo.Boosts() do
    local raw=b.TriggerDescription
    local txt=raw and (Locale and Locale.Lookup and Locale.Lookup(raw) or raw) or nil
    if txt and txt~='' then
      if b.TechnologyType then GI.techBoosts[b.TechnologyType]=txt end
      if b.CivicType then GI.civicBoosts[b.CivicType]=txt end
    end
    local pct=tonumber(b.Boost)
    if pct then
      if b.TechnologyType then GI.techBoostPct[b.TechnologyType]=pct end
      if b.CivicType then GI.civicBoostPct[b.CivicType]=pct end
    end
  end
  for pr in GameInfo.TechnologyPrereqs() do
    local t=GI.techLeads[pr.PrereqTech]; if not t then t={}; GI.techLeads[pr.PrereqTech]=t end
    t[#t+1]=pr.Technology
  end
  for pr in GameInfo.CivicPrereqs() do
    local t=GI.civicLeads[pr.PrereqCivic]; if not t then t={}; GI.civicLeads[pr.PrereqCivic]=t end
    t[#t+1]=pr.Civic
    local req=GI.civicPrereqs[pr.Civic]; if not req then req={}; GI.civicPrereqs[pr.Civic]=req end
    local preIdx=GI.civicIdx[pr.PrereqCivic]
    if preIdx~=nil then req[#req+1]=preIdx end
  end
  for row in GameInfo.Improvement_ValidBuildUnits() do
    if row.UnitType=='UNIT_BUILDER' then
      local imp=GameInfo.Improvements[row.ImprovementType]
      if imp then
        GI.builderImps[#GI.builderImps+1]={type=imp.ImprovementType,index=imp.Index,
          techIdx=imp.PrereqTech and GI.techIdx[imp.PrereqTech] or nil,
          civicIdx=imp.PrereqCivic and GI.civicIdx[imp.PrereqCivic] or nil}
      end
    end
  end
  CIVAI_SNAP_GI_CACHE=GI
end
local treeShuffled=GameConfiguration.GetValue('GAMEMODE_TREE_RANDOMIZER')
treeShuffled=(treeShuffled==1 or treeShuffled==true)
for r in GameInfo.Technologies()do
  if techs:HasTech(r.Index) then out.completed_techs[#out.completed_techs+1]=r.TechnologyType
  elseif techs:CanResearch(r.Index) then
    local unlocks=arr()
    if GI.techUnlocks[r.TechnologyType] then
      for _,x in ipairs(GI.techUnlocks[r.TechnologyType]) do unlocks[#unlocks+1]=x end
    end
    local boosted=read('tech.boosted',function()return techs:HasBoostBeenTriggered(r.Index)end)
    local item={type=r.TechnologyType,cost=techs:GetResearchCost(r.Index),progress=techs:GetResearchProgress(r.Index),boosted=boosted,unlocks=unlocks}
    if not boosted and GI.techBoosts[r.TechnologyType] then item.boost_trigger=GI.techBoosts[r.TechnologyType] end
    if not boosted and GI.techBoostPct[r.TechnologyType] then item.boost_pct=GI.techBoostPct[r.TechnologyType] end
    if not treeShuffled and GI.techLeads[r.TechnologyType] then
      local lt=arr(); for _,x in ipairs(GI.techLeads[r.TechnologyType]) do lt[#lt+1]=x end
      item.leads_to=lt
    end
    out.research_options[#out.research_options+1]=item
  end
end
for r in GameInfo.Civics()do
  if culture:HasCivic(r.Index)then out.completed_civics[#out.completed_civics+1]=r.CivicType
  else
    -- In Tech & Civic Shuffle mode, static CivicPrereqs do not match the randomized tree;
    -- emit all uncompleted civics here so InGame CanProgress() filters exact legal options.
    local legal=true
    if not treeShuffled and GI.civicPrereqs[r.CivicType] then
      for _,preIdx in ipairs(GI.civicPrereqs[r.CivicType]) do
        if not culture:HasCivic(preIdx) then legal=false; break end
      end
    end
    if legal then
      local boosted=read('civic.boosted',function()return culture:HasBoostBeenTriggered(r.Index)end)
      local item={type=r.CivicType,cost=culture:GetCultureCost(r.Index),boosted=boosted}
      if not boosted and GI.civicBoosts[r.CivicType] then item.boost_trigger=GI.civicBoosts[r.CivicType] end
      if not boosted and GI.civicBoostPct[r.CivicType] then item.boost_pct=GI.civicBoostPct[r.CivicType] end
      if not treeShuffled and GI.civicLeads[r.CivicType] then
        local lc=arr(); for _,x in ipairs(GI.civicLeads[r.CivicType]) do lc[#lc+1]=x end
        item.leads_to=lc
      end
      out.civic_options[#out.civic_options+1]=item
    end
  end
end
local capByOwner={}
for id,other in pairs(Players) do
  if other and other:IsAlive() then
    local cap=read('cap',function()return other:GetCities():GetCapitalCity()end)
    if cap then capByOwner[id]=cap:GetID() end
  end
end
for _,c in p:GetCities():Members()do
  out.cities[#out.cities+1]={id=c:GetID(),name=c:GetName(),x=c:GetX(),y=c:GetY(),population=c:GetPopulation(),
    is_capital=(capByOwner[pid]==c:GetID()) or nil,
    production=read('city.production',function()return c:GetBuildQueue():CurrentlyBuilding()end),
    food=read('city.food',function()return c:GetYield(YieldTypes.FOOD)end),
    production_yield=read('city.production_yield',function()return c:GetYield(YieldTypes.PRODUCTION)end)}
end
for _,u in p:GetUnits():Members()do
  local row=GameInfo.Units[u:GetType()]
  if u:IsDelayedDeath() or u:IsDead() then
    out.retired_units[#out.retired_units+1]={id=u:GetID(),type=row.UnitType,delayed_death=u:IsDelayedDeath(),dead=u:IsDead()}
  else
  local uItem={id=u:GetID(),type=row.UnitType,x=u:GetX(),y=u:GetY(),damage=u:GetDamage(),moves=u:GetMovesRemaining(),
    range=read('unit.range',function()return u:GetRange()end),
    attacks_remaining=read('unit.attacks_remaining',function()return u:GetAttacksRemaining()end),
    build_charges=read('unit.charges',function()return u:GetBuildCharges()end),
    xp=read('unit.xp',function()local e=u:GetExperience();return e and e:GetExperiencePoints() or nil end),
    xp_next=read('unit.xp_next',function()local e=u:GetExperience();return e and e:GetExperienceForNextLevel() or nil end),
    pending_operation=read('unit.pending',function()return u:HasPendingOperations() and u:GetOperationType() or nil end),
    pending_operation_type=read('unit.pending_type',function()
      if u:HasPendingOperations() then for op in GameInfo.UnitOperations() do if op.Hash==u:GetOperationType() then return op.OperationType end end end
    end),
    pending_target=read('unit.pending_target',function()
      if u:HasPendingOperations() then local x,y=u:GetOperationParameter(UnitOperationTypes.PARAM_TARGET_LOCATION);if x and y then return {x=x,y=y} end end
    end)}
  if row.TrackReligion then
    local uRel=read('unit.religion_obj',function()return u:GetReligion()end)
    if uRel then
      uItem.religion=read('unit.religion',function()return uRel:GetReligionType()end)
      uItem.spread_charges=read('unit.spread_charges',function()return uRel:GetSpreadCharges()end)
      uItem.religious_heal_charges=read('unit.religious_heal_charges',function()return uRel:GetReligiousHealCharges()end)
    end
  end
  out.units[#out.units+1]=uItem
  end
end
local visibility=PlayersVisibility[pid]
local hasTechCache={}
local function hasTech(idx)
  local v=hasTechCache[idx]
  if v==nil then v=techs:HasTech(idx); hasTechCache[idx]=v end
  return v
end
local allowedBuilderImps={}
for _,bi in ipairs(GI.builderImps) do
  local okT=(not bi.techIdx) or hasTech(bi.techIdx)
  local okC=(not bi.civicIdx) or culture:HasCivic(bi.civicIdx)
  if okT and okC then allowedBuilderImps[#allowedBuilderImps+1]=bi end
end
local Y_FOOD,Y_PROD,Y_GOLD,Y_SCI,Y_CUL,Y_FAITH=YieldTypes.FOOD,YieldTypes.PRODUCTION,YieldTypes.GOLD,YieldTypes.SCIENCE,YieldTypes.CULTURE,YieldTypes.FAITH
local hasCoastalFn=TerrainManager and TerrainManager.GetCoastalLowlandType
local defDistByPlot={}
for oid,other in pairs(Players) do
  if other:IsAlive() and other.GetDistricts then
    local dists=other:GetDistricts()
    if dists then
      for _,d in dists:Members() do
        if d:IsComplete() then
          local gm=d:GetMaxDamage(DefenseTypes.DISTRICT_GARRISON)
          local om=d:GetMaxDamage(DefenseTypes.DISTRICT_OUTER)
          if (gm and gm>0) or (om and om>0) then
            local dp=Map.GetPlot(d:GetX(),d:GetY())
            if dp and not dp:IsCity() then
              defDistByPlot[dp:GetIndex()]={
                owner=oid,id=d:GetID(),type=GI.districts[d:GetType()],
                garrison_damage=d:GetDamage(DefenseTypes.DISTRICT_GARRISON),
                garrison_max=gm or 0,
                outer_damage=d:GetDamage(DefenseTypes.DISTRICT_OUTER),
                outer_max=om or 0,
              }
            end
          end
        end
      end
    end
  end
end
for i=0,Map.GetPlotCount()-1 do
  local plot=Map.GetPlotByIndex(i)
  local x,y=plot:GetX(),plot:GetY()
  if visibility:IsRevealed(x,y)then
    local trType=GI.terrains[plot:GetTerrainType()]
    local frType=GI.features[plot:GetFeatureType()]
    local resInfo=GI.resources[plot:GetResourceType()]
    local resourceKnown=resInfo and (not resInfo.techIdx or hasTech(resInfo.techIdx))
    local tile={index=i,x=x,y=y,terrain=trType,feature=frType,
      resource=resourceKnown and resInfo.type or nil,owner=plot:GetOwner(),river=plot:IsRiver(),
      visible=visibility:IsVisible(x,y),units=arr()}
    if plot.IsFreshWater and plot:IsFreshWater() then tile.fresh_water=true end
    if plot.IsCoastalLand and plot:IsCoastalLand() then tile.coastal=true end
    local yf,yp,yg,ys,yc,yfa=plot:GetYield(Y_FOOD),plot:GetYield(Y_PROD),plot:GetYield(Y_GOLD),plot:GetYield(Y_SCI),plot:GetYield(Y_CUL),plot:GetYield(Y_FAITH)
    if (yf+yp+yg+ys+yc+yfa)>0 then
      local ysArr=arr();ysArr[1]=yf;ysArr[2]=yp;ysArr[3]=yg;ysArr[4]=ys;ysArr[5]=yc;ysArr[6]=yfa
      tile.yields=ysArr
    end
    local appeal=plot.GetAppeal and plot:GetAppeal() or 0
    if appeal~=0 then tile.appeal=appeal end
    if plot.GetContinentType then
      local cid=plot:GetContinentType()
      if type(cid)=='number' and cid>=0 and GI.continents[cid] then tile.continent=GI.continents[cid] end
    end
    if hasCoastalFn then
      local low=hasCoastalFn(plot)
      if type(low)=='number' and low>=0 then tile.coastal_lowland=low end
    end
    if tile.visible or tile.owner==pid then
      tile.improvement_observed=true
      local impType=GI.improvements[plot:GetImprovementType()]
      tile.improvement=impType or false
      tile.improvement_pillaged=impType and plot:IsImprovementPillaged() or false
      tile.route=plot:GetRouteType()
      tile.route_pillaged=tile.route>=0 and plot:IsRoutePillaged() or false
      if plot:GetDistrictType()>=0 then
        -- Base district type (a civilization's unique district counts as the one it replaces).
        -- Emitted for own tiles and currently visible foreign tiles (strictly respecting fog of war).
        local base=GI.districts[plot:GetDistrictType()]
        if base and GI.districtBase[base] then base=GI.districtBase[base] end
        if base then tile.district=base end
      end
      local wt=plot.GetWonderType and plot:GetWonderType() or -1
      if type(wt)=='number' and wt>=0 and GI.wonders[wt] then
        if (not plot.IsWonderComplete) or plot:IsWonderComplete() then
          tile.wonder=GI.wonders[wt]
        end
      end
      if plot.IsNationalPark and plot:IsNationalPark() then
        tile.national_park=true
      end
      if tile.owner==pid and not impType and plot:GetDistrictType()<0 then
        -- Engine terrain/feature/resource check plus the improvement's own tech/civic prerequisite; no ranking.
        local list=read('plot.builder_improvements',function()
          local found=arr()
          for _,bi in ipairs(allowedBuilderImps) do
            if ImprovementBuilder.CanHaveImprovement(plot,bi.index,pid) then found[#found+1]=bi.type end
          end
          return found
        end)
        if list and #list>0 then tile.builder_improvements=list end
      end
    end
    if tile.visible then
      local us=Map.GetUnitsAt(plot)
      if us then for u in us:Units()do
        local mu={owner=u:GetOwner(),type=GI.units[u:GetType()],id=u:GetID(),damage=u:GetDamage()}
        local fm=u.GetMilitaryFormation and u:GetMilitaryFormation() or -1
        if fm>0 then mu.military_formation=fm end
        local ft=u.GetFortifyTurns and u:GetFortifyTurns() or 0
        if ft>0 then mu.fortify_turns=ft end
        tile.units[#tile.units+1]=mu
      end end
      local c=Cities.GetCityInPlot(x,y)
      if c then local co=c:GetOwner(); tile.city={owner=co,id=c:GetID(),name=c:GetName(),population=c:GetPopulation(),is_capital=(capByOwner[co]==c:GetID()) or nil} end
      local dd=defDistByPlot[i]
      if dd then tile.defensible_district=dd end
    else
      -- Revealed cities remain visible on the map through fog of war (name, owner, population for loyalty/planning).
      local c=Cities.GetCityInPlot(x,y)
      if c then local co=c:GetOwner(); tile.city={owner=co,id=c:GetID(),name=c:GetName(),population=c:GetPopulation(),is_capital=(capByOwner[co]==c:GetID()) or nil} end
    end
    out.map[#out.map+1]=tile
  end
end
local founders={}
for _,u in p:GetUnits():Members()do
  local row=GameInfo.Units[u:GetType()]
  if row and row.FoundCity and not u:IsDelayedDeath() and not u:IsDead() then founders[u:GetID()]=true end
end
if next(founders)~=nil then
  local citiesObj=p:GetCities()
  local sites=arr()
  local legalSites={}
  for i=0,Map.GetPlotCount()-1 do
    local plot=Map.GetPlotByIndex(i)
    if plot and visibility:IsRevealed(plot:GetX(),plot:GetY()) and citiesObj:IsValidFoundLocation(plot:GetX(),plot:GetY()) then
      local px,py=plot:GetX(),plot:GetY()
      sites[#sites+1]={x=px,y=py}
      legalSites[px..','..py]=true
    end
  end
  out.found_city_sites=sites
  for _,u in ipairs(out.units) do
    if founders[u.id] then u.city_can_be_founded_here=(legalSites[u.x..','..u.y]==true) end
  end
end
for id,other in pairs(Players)do
  if id~=pid and other:IsAlive() and diplo:HasMet(id)then
    local warTypes=arr()
    read('war_types',function()
      if type(WarTypes)=='table' then
        for name,wt in pairs(WarTypes) do
          if type(wt)=='number' and diplo:CanDeclareWarOn(id,wt) then warTypes[#warTypes+1]=name end
        end
        table.sort(warTypes)
      end
    end)
    out.known_players[#out.known_players+1]={id=id,leader=PlayerConfigurations[id]:GetLeaderTypeName(),
      civilization=PlayerConfigurations[id]:GetCivilizationTypeName(),at_war=diplo:IsAtWarWith(id),
      has_delegation_at=read('has_delegation_at',function()return diplo:HasDelegationAt(id)end),
      has_embassy_at=read('has_embassy_at',function()return diplo:HasEmbassyAt(id)end),
      has_received_delegation=read('has_received_delegation',function()return other:GetDiplomacy():HasDelegationAt(pid)end),
      has_received_embassy=read('has_received_embassy',function()return other:GetDiplomacy():HasEmbassyAt(pid)end),
      declared_friend=read('declared_friend',function()return diplo:HasDeclaredFriendship(id)end),
      diplomatic_state=read('diplomatic_state',function()return aiDiplo:GetDiplomaticState(id)end),
      can_make_peace=read('can_make_peace',function()return diplo:CanMakePeaceWith(id)end),
      can_declare_war=read('can_declare_war',function()return diplo:CanDeclareWarOn(id)end),
      war_types=warTypes}
  end
end
for r in GameInfo.AiOperationDefs()do
  out.military_operation_types[#out.military_operation_types+1]={name=r.OperationName,target_type=r.TargetType,behavior=r.BehaviorTree,
    must_be_at_war=r.MustBeAtWar,operation_type=r.OperationType}
end
print('CIVAI_JSON|'..json(out))
out=nil
if collectgarbage then collectgarbage('collect') end
