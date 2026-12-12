-- Read the target civilization without changing the human's local-player context.
local pid=CIVAI_PLAYER
local snapMode=CIVAI_SNAP_MODE or 'full_w1'
local p=Players[pid]
local arr=CivAIArray
local sameContext=Game.GetLocalPlayer()==pid
local out={units=arr(),cities=arr(),trade_routes=arr(),visible_city_defenses=arr(),civic_progress_options=arr(),civic_progress={},unit_operation_parameters=arr(),unit_command_parameters=arr(),unit_operation_move_modifiers={},warnings=arr(),legality_context=sameContext and 'target_player' or 'different_local_player'}
pcall(function() local ms=MapConfiguration and MapConfiguration.GetScript and MapConfiguration.GetScript(); if type(ms)=='string' and ms~='' then out.map_script=ms end end)
local visibility=PlayersVisibility[pid]
local function L(s) return type(s)=='string' and s~='' and Locale.Lookup(s) or '' end
local gidKey=tostring(Game:GetProperty('CIVAI_TEST_ID') or '')..':'..tostring(GameConfiguration.GetValue('GAME_SYNC_RANDOM_SEED') or '')
local curTurn=Game.GetCurrentGameTurn()
local IG=CIVAI_IG_STATIC_CACHE
if not IG or not IG.v2 then
  IG={v2=true,activities={},unitOpParams=arr(),unitCmdParams=arr(),moveMods={},worksByCreator={},noArgOps={},noArgCmds={},heroNoArgCmds={},techIdx={},civicIdx={},unitRows={},prodCats={},adjYields={}}
  for name,id in pairs(ActivityTypes) do IG.activities[id]=name end
  for k,v in pairs(UnitOperationMoveModifiers) do if type(v)=='number' then IG.moveMods[k]=v end end
  for k,v in pairs(UnitOperationTypes) do if tostring(k):find('PARAM_')==1 then IG.unitOpParams[#IG.unitOpParams+1]=k end end
  for k,v in pairs(UnitCommandTypes) do if tostring(k):find('PARAM_')==1 then IG.unitCmdParams[#IG.unitCmdParams+1]=k end end
  for work in GameInfo.GreatWorks() do
    if work.GreatPersonIndividualType then
      local author=work.GreatPersonIndividualType
      if not IG.worksByCreator[author] then IG.worksByCreator[author]=arr() end
      table.insert(IG.worksByCreator[author],work.GreatWorkType)
    end
  end
  for r in GameInfo.Technologies() do IG.techIdx[r.TechnologyType]=r.Index end
  for r in GameInfo.Civics() do IG.civicIdx[r.CivicType]=r.Index end
  for r in GameInfo.Units() do IG.unitRows[r.Index]=r end
  local probeNoArgOp={
    UNITOPERATION_FOUND_CITY=true,UNITOPERATION_SLEEP=true,UNITOPERATION_SKIP_TURN=true,
    UNITOPERATION_FORTIFY=true,UNITOPERATION_HEAL=true,UNITOPERATION_ALERT=true,UNITOPERATION_REST_REPAIR=true,
    UNITOPERATION_HARVEST_RESOURCE=true,UNITOPERATION_REMOVE_FEATURE=true,
    UNITOPERATION_PILLAGE=true,UNITOPERATION_REPAIR=true,UNITOPERATION_PILLAGE_ROUTE=true,UNITOPERATION_REPAIR_ROUTE=true,
    UNITOPERATION_REMOVE_IMPROVEMENT=true,UNITOPERATION_CLEAR_CONTAMINATION=true,
    UNITOPERATION_CONVERT_BARBARIANS=true,UNITOPERATION_EXCAVATE=true,
    UNITOPERATION_TOURISM_BOMB=true,
    UNITOPERATION_SPREAD_RELIGION=true,UNITOPERATION_REMOVE_HERESY=true,UNITOPERATION_RELIGIOUS_HEAL=true,
    UNITOPERATION_FOUND_RELIGION=true,UNITOPERATION_EVANGELIZE_BELIEF=true,UNITOPERATION_LAUNCH_INQUISITION=true,
  }
  for row in GameInfo.UnitOperations() do
    if probeNoArgOp[row.OperationType] then
      IG.noArgOps[#IG.noArgOps+1]={type=row.OperationType,hash=row.Hash}
    end
  end
  local probeNoArgCmd={
    UNITCOMMAND_UPGRADE=true,UNITCOMMAND_DELETE=true,UNITCOMMAND_CANCEL=true,UNITCOMMAND_WAKE=true,
    UNITCOMMAND_ENTER_FORMATION=true,UNITCOMMAND_EXIT_FORMATION=true,UNITCOMMAND_ACTIVATE_GREAT_PERSON=true,
    UNITCOMMAND_PROJECT_PRODUCTION=true,UNITCOMMAND_WONDER_PRODUCTION=true,
    UNITCOMMAND_DISTRICT_PRODUCTION=true,UNITCOMMAND_BUILDING_PRODUCTION=true,
    UNITCOMMAND_CONDEMN_HERETIC=true,UNITCOMMAND_PLUNDER_TRADE_ROUTE=true,
  }
  local heroSet={
    UNITCOMMAND_GRANT_ENVOY=true,UNITCOMMAND_FORCE_LEVY_MILITARY=true,
    UNITCOMMAND_COMPLETE_DISTRICT=true,UNITCOMMAND_DESTROY_DEVELOPMENT=true,
    UNITCOMMAND_RESOURCE_INSPIRE=true,UNITCOMMAND_AREA_DAMAGE_HEAL=true,
    UNITCOMMAND_CREATE_RANDOM_RESOURCE=true,
  }
  for row in GameInfo.UnitCommands() do
    if probeNoArgCmd[row.CommandType] then
      IG.noArgCmds[#IG.noArgCmds+1]={type=row.CommandType,hash=row.Hash}
    elseif heroSet[row.CommandType] then
      IG.heroNoArgCmds[#IG.heroNoArgCmds+1]={type=row.CommandType,hash=row.Hash}
    end
  end
  for _,ay in ipairs({{'YIELD_FOOD','F'},{'YIELD_PRODUCTION','P'},{'YIELD_GOLD','G'},{'YIELD_SCIENCE','SCI'},{'YIELD_CULTURE','CUL'},{'YIELD_FAITH','FAI'}}) do
    local yr=GameInfo.Yields[ay[1]]
    if yr then IG.adjYields[#IG.adjYields+1]={ay[1],ay[2],yr.Index} end
  end
  for _,cat in ipairs({{table='Units',kind='UNIT',field='UnitType',param='PARAM_UNIT_TYPE'},{table='Buildings',kind='BUILDING',field='BuildingType',param='PARAM_BUILDING_TYPE'},{table='Districts',kind='DISTRICT',field='DistrictType',param='PARAM_DISTRICT_TYPE'},{table='Projects',kind='PROJECT',field='ProjectType',param='PARAM_PROJECT_TYPE'}}) do
    local rows={}
    for row in GameInfo[cat.table]() do
      rows[#rows+1]={
        Hash=row.Hash,Index=row.Index,Item=row[cat.field],Cost=row.Cost,Maintenance=row.Maintenance,
        Combat=row.Combat,RangedCombat=row.RangedCombat,BaseMoves=row.BaseMoves,
        IsWonder=row.IsWonder,Desc=(cat.kind=='BUILDING' and row.IsWonder and row.Description) and L(row.Description) or nil,
        PrereqTechIdx=row.PrereqTech and IG.techIdx[row.PrereqTech] or nil,
        PrereqCivicIdx=row.PrereqCivic and IG.civicIdx[row.PrereqCivic] or nil,
      }
    end
    IG.prodCats[#IG.prodCats+1]={kind=cat.kind,param=cat.param,rows=rows}
  end
  CIVAI_IG_STATIC_CACHE=IG
end
local function districtDefense(d)
  if not d then return nil end
  local ok,res=pcall(function()
    local maxG=d:GetMaxDamage(DefenseTypes.DISTRICT_GARRISON)
    local curG=d:GetDamage(DefenseTypes.DISTRICT_GARRISON)
    local maxO=d:GetMaxDamage(DefenseTypes.DISTRICT_OUTER)
    local curO=d:GetDamage(DefenseTypes.DISTRICT_OUTER)
    local str=math.floor(d:GetDefenseStrength()+0.5)
    local r={garrison_damage=curG,max_garrison_hp=maxG,outer_damage=curO,max_outer_hp=maxO,defense_strength=str}
    local okS,siege=pcall(function()return d:IsUnderSiege()end)
    if okS and siege==true then r.besieged=true end
    return r
  end)
  return ok and res or nil
end
local function cityCenterDistrict(city)
  local ok,d=pcall(function()
    local cc=GameInfo.Districts['DISTRICT_CITY_CENTER']
    return cc and city:GetDistricts():GetDistrict(cc.Index) or nil
  end)
  if ok and d then return d end
  local ok2,d2=pcall(function()return CityManager.GetDistrictAt(city:GetX(),city:GetY())end)
  return ok2 and d2 or nil
end
pcall(function()
  for _,other in ipairs(Game.GetPlayers()) do
    if other:IsAlive() then
      for _,city in other:GetCities():Members() do
        local cx,cy=city:GetX(),city:GetY()
        if other:GetID()==pid or visibility:IsVisible(cx,cy) then
          local def=districtDefense(cityCenterDistrict(city))
          if def then
            def.x=cx;def.y=cy;def.owner=other:GetID();def.id=city:GetID()
            out.visible_city_defenses[#out.visible_city_defenses+1]=def
          end
        end
      end
    end
  end
end)
local activities=IG.activities
local function coordinates(plot)
  return {index=plot:GetIndex(),x=plot:GetX(),y=plot:GetY()}
end
local MAX_QUEUE_ITEMS=8 -- the active item plus the seven queue slots in ProductionHelper.lua
local function productionQueue(queue)
  local rows=arr()
  local kinds={[CityProductionDirectives.TRAIN]={'Units','UnitType','UNIT'},
               [CityProductionDirectives.CONSTRUCT]={'Buildings','BuildingType','BUILDING'},
               [CityProductionDirectives.ZONE]={'Districts','DistrictType','DISTRICT'},
               [CityProductionDirectives.PROJECT]={'Projects','ProjectType','PROJECT'}}
  for i=0,queue:GetSize()-1 do
    local entry=assert(queue:GetAt(i))
    local kind=assert(kinds[entry.Directive])
    local item=assert(GameInfo[kind[1]][entry[kind[2]]])
    rows[#rows+1]={item=item[kind[2]],item_type=kind[3],formation=entry.MilitaryFormationType}
  end
  return rows
end

-- Same start/path checks and coordinate order as TradeRouteChooser.lua.
local function tradeOptions(u)
  local options=arr()
  local origin=Cities.GetCityInPlot(u:GetX(),u:GetY())
  if not origin or origin:GetOwner()~=pid then return options end
  local manager=Game.GetTradeManager()
  for _,other in ipairs(Game.GetPlayers()) do
    if other:GetID()==pid or p:GetDiplomacy():HasMet(other:GetID()) then
      for _,city in other:GetCities():Members() do
        local x,y=city:GetX(),city:GetY()
        if other:GetID()==pid or visibility:IsRevealed(x,y) then
          local params={[UnitOperationTypes.PARAM_X0]=x,[UnitOperationTypes.PARAM_Y0]=y,
                        [UnitOperationTypes.PARAM_X1]=u:GetX(),[UnitOperationTypes.PARAM_Y1]=u:GetY()}
          local okTr,canTr=pcall(UnitManager.CanStartOperation,u,UnitOperationTypes.MAKE_TRADE_ROUTE,nil,params,true)
          if okTr and canTr==true then
            local path=manager:GetTradeRoutePath(pid,origin:GetID(),city:GetOwner(),city:GetID())
            if type(path)=='table' and #path>0 then
              local yields=arr()
              local values=manager:CalculateOriginYieldsFromPotentialRoute(pid,origin:GetID(),city:GetOwner(),city:GetID())
              if type(values)=='table' then
                for _,value in ipairs(values) do yields[#yields+1]=value end
              end
              options[#options+1]={owner=city:GetOwner(),id=city:GetID(),name=city:GetName(),x=x,y=y,
                                   origin_city=origin:GetID(),path_length=#path,base_origin_yields=yields}
            end
          end
        end
      end
    end
  end
  return options
end
out.unit_operation_move_modifiers=IG.moveMods
out.unit_operation_parameters=IG.unitOpParams
out.unit_command_parameters=IG.unitCmdParams
local pCulture=p:GetCulture()
for row in GameInfo.Civics() do
  if pCulture:CanProgress(row.Index) then
   out.civic_progress_options[#out.civic_progress_options+1]=row.CivicType
   out.civic_progress[row.CivicType]={progress=pCulture:GetCulturalProgress(row.Index),turns=pCulture:GetTurnsToProgressCivic(row.Index)}
  end
end
local claimed={}
for _,entry in ipairs(Game.GetGreatPeople():GetPastTimeline()) do
  if entry.Claimant==pid then claimed[entry.Individual]=entry end
end
local worksByCreator=IG.worksByCreator
local function religionCityTarget(u, operation, ownOnly)
  local x,y=u:GetX(),u:GetY()
  local candidates=arr()
  local function observeCity(cx,cy)
    local city=Cities.GetCityInPlot(cx,cy)
    if city and (city:GetOwner()==pid or (not ownOnly and visibility:IsVisible(cx,cy))) then
      candidates[#candidates+1]=city
    end
  end
  observeCity(x,y)
  for direction=0,5 do
    local plot=Map.GetAdjacentPlot(x,y,direction)
    if plot then observeCity(plot:GetX(),plot:GetY()) end
  end
  if #candidates~=1 then return nil end
  local city=candidates[1]
  local religion=u:GetReligionType()
  local cityReligion=city:GetReligion()
  local others=arr()
  local pressure,followers=0,0
  for _,entry in ipairs(cityReligion:GetReligionsInCity()) do
    if entry.Religion==religion then pressure,followers=entry.Pressure,entry.Followers end
    if ownOnly and entry.Religion>=0 and entry.Religion~=religion and entry.Pressure>0 then
      others[#others+1]=entry
    end
  end
  local details=UnitManager.GetOperationTargets(u,operation,{})
  return {owner=city:GetOwner(),city=city:GetID(),x=city:GetX(),y=city:GetY(),
          plot=Map.GetPlotIndex(city:GetX(),city:GetY()),
          name=L(city:GetName()),religion=religion,pressure=pressure,followers=followers,
          majority=cityReligion:GetMajorityReligion(),other_religions=ownOnly and others or nil,
          preview=details and details[UnitOperationResults.ADDITIONAL_DESCRIPTION]}
end
local religionTargetFields={
  UNITOPERATION_SPREAD_RELIGION='spread_target',
  UNITOPERATION_REMOVE_HERESY='purge_target'
}
-- The stock combat preview (UnitPanel.lua shows it before a human attacks): strengths and expected damage.
-- Facts from the engine's own simulation; no outcome label or advice (2026-11-28).
local function combatPreview(attacker,combatType,x,y)
  local ok,result=pcall(CombatManager.SimulateAttackInto,attacker,combatType,x,y)
  if not ok or type(result)~='table' then return nil end
  local P=CombatResultParameters
  local a,d=result[P.ATTACKER],result[P.DEFENDER]
  if type(a)~='table' or type(d)~='table' then return nil end
  local id=d[P.ID]
  if type(id)~='table' or id.player==pid then return nil end
  local okWar,war=pcall(CombatManager.IsAttackChangeWarState,attacker,x,y)
  return {defender_owner=id.player,defender_kind=(id.type==ComponentType.UNIT and 'unit') or (id.type==ComponentType.DISTRICT and 'district') or tostring(id.type),
    attacker_strength=(a[P.COMBAT_STRENGTH] or 0)+(a[P.STRENGTH_MODIFIER] or 0),
    defender_strength=(d[P.COMBAT_STRENGTH] or 0)+(d[P.STRENGTH_MODIFIER] or 0),
    damage_to_attacker=a[P.DAMAGE_TO],attacker_damage_after=a[P.FINAL_DAMAGE_TO],attacker_max_hit_points=a[P.MAX_HIT_POINTS],
    damage_to_defender=d[P.DAMAGE_TO],defender_damage_after=d[P.FINAL_DAMAGE_TO],defender_max_hit_points=d[P.MAX_HIT_POINTS],
    damage_to_defender_walls=d[P.DEFENSE_DAMAGE_TO],defender_wall_damage_after=d[P.FINAL_DEFENSE_DAMAGE_TO],
    defender_max_wall_points=d[P.MAX_DEFENSE_HIT_POINTS],changes_war_state=okWar and type(war)=='table' and #war>0 or nil}
end
local function religiousCombatTargets(u)
  local targets=arr()
  local attacker=u:GetComponentID()
  local modifier=UnitOperationMoveModifiers.ATTACK
  for direction=0,5 do
    local plot=Map.GetAdjacentPlot(u:GetX(),u:GetY(),direction)
    if plot and visibility:IsVisible(plot:GetIndex()) then
      local x,y=plot:GetX(),plot:GetY()
      -- The plot's default unit layer omits religious opponents. Use the stock
      -- combat preview, which resolves the same defender as a normal attack.
      local preview=CombatManager.SimulateAttackInto(attacker,nil,x,y)
      local defender=type(preview)=='table' and preview[CombatResultParameters.DEFENDER]
      local id=defender and defender[CombatResultParameters.ID]
      if id and id.type==ComponentType.UNIT and id.player~=pid
         and preview[CombatResultParameters.COMBAT_TYPE]==CombatTypes.RELIGIOUS
         and CombatManager.CanAttackTarget(attacker,id,CombatTypes.RELIGIOUS) then
        local war=CombatManager.IsAttackChangeWarState(attacker,x,y)
        local other=UnitManager.GetUnit(id.player,id.id)
        local params={[UnitOperationTypes.PARAM_X]=x,[UnitOperationTypes.PARAM_Y]=y,
                      [UnitOperationTypes.PARAM_MODIFIERS]=modifier}
        local okRel,canRel=pcall(UnitManager.CanStartOperation,u,UnitOperationTypes.MOVE_TO,nil,params,true)
        if other and (not war or #war==0) and okRel and canRel==true then
          targets[#targets+1]={x=x,y=y,plot=plot:GetIndex(),owner=id.player,id=id.id,
             religion=other:GetReligionType(),damage=other:GetDamage(),modifier=modifier,
             type=GameInfo.Units[other:GetType()].UnitType}
        end
      end
    end
  end
  return targets
end
local function religiousHealTargets(u)
  local targets=arr()
  for _,other in p:GetUnits():Members() do
    if GameInfo.Units[other:GetType()].TrackReligion and other:GetDamage()>0
       and Map.GetPlotDistance(u:GetX(),u:GetY(),other:GetX(),other:GetY())<=1 then
      targets[#targets+1]={id=other:GetID(),damage=other:GetDamage()}
    end
  end
  return targets
end
out.perf={clock=(os and os.clock) and true or false}
if out.perf.clock then out.perf.t0=os.clock() end
for _,u in p:GetUnits():Members()do
  local item={id=u:GetID(),operations=arr(),commands=arr()}
  local person=u:GetGreatPerson()
  local row=person and GameInfo.GreatPersonIndividuals[person:GetIndividual()]
  if row then
    local info=claimed[row.Index] or {}
    local class=GameInfo.GreatPersonClasses[row.GreatPersonClassType]
    item.great_person={id=row.Index,type=row.GreatPersonIndividualType,name=L(row.Name),
      class=class.Index,charges=person:GetActionCharges(),required_district=row.ActionRequiresCompletedDistrictType,
      action=info.ActionEffectText,passive=info.PassiveEffectText,works=worksByCreator[row.GreatPersonIndividualType]}
  end
  local charges=u:GetActionCharges()
  if charges>0 then item.action_charges=charges end
  if GameInfo.Units[u:GetType()].TrackReligion then
    item.religion=u:GetReligionType()
    item.spread_charges=u:GetSpreadCharges()
    item.religious_heal_charges=u:GetReligiousHealCharges()
    if p:IsTurnActive() and item.religion>=0 and u:GetReligiousStrength()>0 and u:GetMovesRemaining()>0 then
      local ok,targets=pcall(religiousCombatTargets,u)
      if ok then item.religious_attack_targets=targets
      else out.warnings[#out.warnings+1]='religious_attack_targets unavailable for '..u:GetID()..': '..tostring(targets) end
    end
  end
  item.activity=activities[UnitManager.GetActivityType(u)]
  item.ready_to_move=u:IsReadyToMove()
  item.fortify_turns=u:GetFortifyTurns()
  pcall(function() item.military_formation=u:GetMilitaryFormation() end)
  pcall(function() item.formation_unit_count=u:GetFormationUnitCount() end)
  pcall(function() item.max_moves=u:GetMaxMoves() end)
  pcall(function() item.is_embarked=u:IsEmbarked() end)
  pcall(function() item.is_embarked=u:IsEmbarked() end)
  -- Stock UI movement ring and attack ring (SelectedUnit.lua): exact engine reachable plots for this turn.
  if p:IsTurnActive() and u:GetMovesRemaining()>0 then
    local uRow=GameInfo.Units[u:GetType()]
    local uForm=uRow and uRow.FormationClass or nil
    local uIsTrader=uRow and uRow.UnitType=='UNIT_TRADER'
    local okM,mPlots=pcall(UnitManager.GetReachableMovement,u)
    if okM and type(mPlots)=='table' then
      local rm=arr()
      for _,idx in ipairs(mPlots) do
        local pl=Map.GetPlotByIndex(idx)
        if pl and (pl:GetX()~=u:GetX() or pl:GetY()~=u:GetY()) and visibility:IsRevealed(pl:GetX(),pl:GetY()) then
          -- Exclude pass-through tiles occupied by a friendly same-formation unit (GetMoveToPathEx rejects ending there).
          local blocked=false
          if uForm and not uIsTrader then
            local okU,pUnits=pcall(Units.GetUnitsInPlot,pl)
            if okU and type(pUnits)=='table' then
              for _,ou in ipairs(pUnits) do
                if ou:GetOwner()==p:GetID() and ou:GetID()~=u:GetID() then
                  local oRow=GameInfo.Units[ou:GetType()]
                  if oRow and oRow.FormationClass==uForm and oRow.UnitType~='UNIT_TRADER' then
                    blocked=true; break
                  end
                end
              end
            end
          end
          if not blocked then rm[#rm+1]={x=pl:GetX(),y=pl:GetY()} end
        end
      end
      item.reachable_moves=rm
    end
    local okA,aPlots=pcall(UnitManager.GetReachableTargets,u)
    if okA and type(aPlots)=='table' then
      local ra=arr()
      for _,idx in ipairs(aPlots) do
        local pl=Map.GetPlotByIndex(idx)
        if pl and visibility:IsVisible(pl:GetX(),pl:GetY()) then
          ra[#ra+1]={x=pl:GetX(),y=pl:GetY()}
        end
      end
      if #ra>0 then item.reachable_attacks=ra end
    end
    -- Special target-based unit operations (only query targets when engine reports operation possible).
    local special={}
    local targetOps={'UNITOPERATION_SWAP_UNITS','UNITOPERATION_TELEPORT_TO_CITY','UNITOPERATION_AIR_ATTACK',
      'UNITOPERATION_DEPLOY','UNITOPERATION_REBASE',
      'UNITOPERATION_COASTAL_RAID','UNITOPERATION_DESIGNATE_PARK','UNITOPERATION_PLANT_FOREST','UNITOPERATION_BUILD_ROUTE'}
    for _,opName in ipairs(targetOps) do
      local opRow=GameInfo.UnitOperations[opName]
      if opRow then
        local okPre,canPre=pcall(UnitManager.CanStartOperation,u,opRow.Hash,nil,{},true)
        if okPre and canPre==true then
          local okT,tRes=pcall(UnitManager.GetOperationTargets,u,opRow.Hash)
          local tPlots=okT and type(tRes)=='table' and tRes[UnitOperationResults.PLOTS]
          if type(tPlots)=='table' and #tPlots>0 then
            local found=arr()
            for _,idx in ipairs(tPlots) do
              local pl=Map.GetPlotByIndex(idx)
              if pl and visibility:IsRevealed(pl:GetX(),pl:GetY()) then
                local tp={[UnitOperationTypes.PARAM_X]=pl:GetX(),[UnitOperationTypes.PARAM_Y]=pl:GetY()}
                local okC,canC=pcall(UnitManager.CanStartOperation,u,opRow.Hash,nil,tp,true)
                if okC and canC==true then found[#found+1]={x=pl:GetX(),y=pl:GetY()} end
              end
            end
            if #found>0 then special[opName]=found end
          end
        end
      end
    end
    if next(special)~=nil then item.special_operation_targets=special end
    -- WMD strike targets (only emitted when player owns WMDs and unit can launch WMD_STRIKE).
    local wmdMgr=p.GetWMDs and p:GetWMDs() or nil
    local wmdOp=GameInfo.UnitOperations['UNITOPERATION_WMD_STRIKE']
    if wmdMgr and wmdOp and GameInfo.WMDs then
      local wTargets=arr()
      local ux,uy=u:GetX(),u:GetY()
      for wrow in GameInfo.WMDs() do
        local cnt=0
        local okCnt,vCnt=pcall(wmdMgr.GetWeaponCount,wmdMgr,wrow.Index)
        if okCnt and type(vCnt)=='number' then cnt=vCnt end
        if cnt>0 then
          local preP={[UnitOperationTypes.PARAM_WMD_TYPE]=wrow.Index}
          local okPre,canPre=pcall(UnitManager.CanStartOperation,u,wmdOp.Hash,nil,preP,true)
          if okPre and canPre==true then
            local okT,tRes=pcall(UnitManager.GetOperationTargets,u,wmdOp.Hash,preP)
            if not okT or type(tRes)~='table' then okT,tRes=pcall(UnitManager.GetOperationTargets,u,wmdOp.Hash) end
            local tPlots=okT and type(tRes)=='table' and tRes[UnitOperationResults.PLOTS]
            if type(tPlots)=='table' and #tPlots>0 then
              local cand={}
              for _,idx in ipairs(tPlots) do
                local pl=Map.GetPlotByIndex(idx)
                if pl and visibility:IsRevealed(pl:GetX(),pl:GetY()) then
                  local tx,ty=pl:GetX(),pl:GetY()
                  local tp={[UnitOperationTypes.PARAM_X]=tx,[UnitOperationTypes.PARAM_Y]=ty,[UnitOperationTypes.PARAM_WMD_TYPE]=wrow.Index}
                  local okC,canC=pcall(UnitManager.CanStartOperation,u,wmdOp.Hash,nil,tp,true)
                  if okC and canC==true then
                    cand[#cand+1]={x=tx,y=ty,wmd=wrow.WMDType,d=Map.GetPlotDistance(ux,uy,tx,ty)}
                  end
                end
              end
              table.sort(cand,function(a,b) return (a.d or 0)<(b.d or 0) end)
              for i=1,math.min(#cand,30) do
                wTargets[#wTargets+1]={x=cand[i].x,y=cand[i].y,wmd=cand[i].wmd}
              end
            end
          end
        end
      end
      if #wTargets>0 then item.wmd_strike_targets=wTargets end
    end
    -- Corps / Army merge command targets (only when engine reports command possible).
    for _,fc in ipairs({{'UNITCOMMAND_FORM_CORPS','form_corps_targets'},{'UNITCOMMAND_FORM_ARMY','form_army_targets'}}) do
      local cmdRow=GameInfo.UnitCommands[fc[1]]
      if cmdRow then
        local okPre,canPre=pcall(UnitManager.CanStartCommand,u,cmdRow.Hash,{},true)
        if okPre and canPre==true then
          local okF,fRes=pcall(UnitManager.GetCommandTargets,u,cmdRow.Hash)
          local fPlots=okF and type(fRes)=='table' and fRes[UnitCommandResults.PLOTS]
          if type(fPlots)=='table' and #fPlots>0 then
            local targets=arr()
            for _,idx in ipairs(fPlots) do
              local pl=Map.GetPlotByIndex(idx)
              if pl then
                local cp={[UnitCommandTypes.PARAM_X]=pl:GetX(),[UnitCommandTypes.PARAM_Y]=pl:GetY()}
                local okC,canC=pcall(UnitManager.CanStartCommand,u,cmdRow.Hash,cp,true)
                if okC and canC==true then targets[#targets+1]={x=pl:GetX(),y=pl:GetY()} end
              end
            end
            if #targets>0 then item[fc[2]]=targets end
          end
        end
      end
    end
    -- Target-based unit commands: Airlift, Paradrop, plus Heroes & Legends active abilities (gated to UNIT_HERO_*).
    local specialCmds={}
    local targetCmds={'UNITCOMMAND_AIRLIFT','UNITCOMMAND_PARADROP'}
    local heroUnitType=uRow and uRow.UnitType or nil
    if type(heroUnitType)=='string' and heroUnitType:find('UNIT_HERO_')==1 then
      for _,hc in ipairs({'UNITCOMMAND_KILL_WEAKER_UNIT','UNITCOMMAND_TRANSFORM_UNIT','UNITCOMMAND_RESTORE_UNIT_MOVES','UNITCOMMAND_NAVAL_GOLD_RAID'}) do
        targetCmds[#targetCmds+1]=hc
      end
    end
    for _,cName in ipairs(targetCmds) do
      local cmdRow=GameInfo.UnitCommands[cName]
      if cmdRow then
        local okPre,canPre=pcall(UnitManager.CanStartCommand,u,cmdRow.Hash,{},true)
        if okPre and canPre==true then
          local okF,fRes=pcall(UnitManager.GetCommandTargets,u,cmdRow.Hash)
          local fPlots=okF and type(fRes)=='table' and fRes[UnitCommandResults.PLOTS]
          if type(fPlots)=='table' and #fPlots>0 then
            local targets=arr()
            for _,idx in ipairs(fPlots) do
              local pl=Map.GetPlotByIndex(idx)
              if pl and visibility:IsRevealed(pl:GetX(),pl:GetY()) then
                local cp={[UnitCommandTypes.PARAM_X]=pl:GetX(),[UnitCommandTypes.PARAM_Y]=pl:GetY()}
                local okC,canC=pcall(UnitManager.CanStartCommand,u,cmdRow.Hash,cp,true)
                if okC and canC==true then targets[#targets+1]={x=pl:GetX(),y=pl:GetY()} end
              end
            end
            if #targets>0 then specialCmds[cName]=targets end
          end
        end
      end
    end
    if next(specialCmds)~=nil then item.special_command_targets=specialCmds end
  end
  if p:IsTurnActive() and GameInfo.Units[u:GetType()].MakeTradeRoute then
    local ok,options=pcall(tradeOptions,u)
    if ok then item.trade_route_options=options
    else out.warnings[#out.warnings+1]='trade_route_options unavailable for '..u:GetID()..': '..tostring(options) end
  end
  item.build_improvement_options=arr()
  item.build_improvement_options_available=p:IsTurnActive()
  if p:IsTurnActive() and u:GetMovesRemaining()>0 then
    -- Same legal-option query as the normal UnitPanel; no BEST_IMPROVEMENT ranking.
    local params={[UnitOperationTypes.PARAM_X]=u:GetX(),[UnitOperationTypes.PARAM_Y]=u:GetY()}
    local ok,can,results=pcall(UnitManager.CanStartOperation,u,UnitOperationTypes.BUILD_IMPROVEMENT,nil,params,true)
    if not ok or (can==true and type(results)~='table') then
      item.build_improvement_options_available=false
      out.warnings[#out.warnings+1]='build_improvement_options unavailable for '..u:GetID()
    elseif can==true then
      for _,id in ipairs(results[UnitOperationResults.IMPROVEMENTS] or {}) do
        local row=GameInfo.Improvements[id]
        if row then
          params[UnitOperationTypes.PARAM_IMPROVEMENT_TYPE]=row.Hash
          local allowed,legal=pcall(UnitManager.CanStartOperation,u,UnitOperationTypes.BUILD_IMPROVEMENT,nil,params,true)
          if not allowed then
            item.build_improvement_options_available=false
            out.warnings[#out.warnings+1]='build_improvement_option unavailable for '..u:GetID()..':'..row.ImprovementType
          elseif legal==true then
            item.build_improvement_options[#item.build_improvement_options+1]={type=row.ImprovementType,name=L(row.Name),hash=row.Hash,x=u:GetX(),y=u:GetY(),parameters=setmetatable({{key='PARAM_X',value=u:GetX()},{key='PARAM_Y',value=u:GetY()},{key='PARAM_IMPROVEMENT_TYPE',value=row.ImprovementType}},{__jsonarray=true})}
          end
        end
      end
      table.sort(item.build_improvement_options,function(a,b)return a.type<b.type end)
    end
  end
  if p:IsTurnActive() then
    local ok,targets=pcall(UnitManager.GetOperationTargets,u,UnitOperationTypes.RANGE_ATTACK)
    if ok and type(targets)=='table' then
      item.ranged_attack_targets_available=true;item.ranged_attack_targets=arr()
      for i,index in ipairs(targets[UnitOperationResults.PLOTS] or {}) do
        if (targets[UnitOperationResults.MODIFIERS] or {})[i]==UnitOperationResults.MODIFIER_IS_TARGET and PlayersVisibility[pid]:IsVisible(index) then
          local plot=Map.GetPlotByIndex(index)
          local params={[UnitOperationTypes.PARAM_X]=plot:GetX(),[UnitOperationTypes.PARAM_Y]=plot:GetY()}
          local okRng,canRng=pcall(UnitManager.CanStartOperation,u,UnitOperationTypes.RANGE_ATTACK,nil,params,true)
          if okRng and canRng==true then
            local combat=u:GetBombardCombat()>0 and CombatTypes.BOMBARD or CombatTypes.RANGED
            item.ranged_attack_targets[#item.ranged_attack_targets+1]={index=index,x=plot:GetX(),y=plot:GetY(),
              preview=combatPreview(u:GetComponentID(),combat,plot:GetX(),plot:GetY())}
          end
        end
      end
    else
      out.warnings[#out.warnings+1]='ranged_attack_targets unavailable for '..u:GetID()
    end
  else item.ranged_attack_targets_available=false end
  -- Melee previews against adjacent visible defenders, for units that can still attack this turn.
  if p:IsTurnActive() and u:GetCombat()>0 and u:GetRangedCombat()==0 and u:GetMovesRemaining()>0 and u:GetAttacksRemaining()>0 then
    local previews=arr()
    for direction=0,5 do
      local plot=Map.GetAdjacentPlot(u:GetX(),u:GetY(),direction)
      if plot and PlayersVisibility[pid]:IsVisible(plot:GetIndex()) then
        local preview=combatPreview(u:GetComponentID(),CombatTypes.MELEE,plot:GetX(),plot:GetY())
        if preview then preview.x=plot:GetX();preview.y=plot:GetY();previews[#previews+1]=preview end
      end
    end
    if #previews>0 then item.melee_attack_previews=previews end
  end
  -- Fast-path unit operations/commands: only probe whitelisted no-arg ops/cmds (skipping 24 move-gated
  -- ops for 0-MP/0-attack units), and emit ONLY legal no-arg entries plus active parameterized markers.
  local turnAct=p:IsTurnActive()
  local uMovesRem=u:GetMovesRemaining()
  local uAtkRem=u:GetAttacksRemaining()
  local uHasMP=(uMovesRem and uMovesRem>0) or (uAtkRem and uAtkRem>0)
  local _uRowCmd=IG.unitRows[u:GetType()] or GameInfo.Units[u:GetType()]
  local uTypeName=_uRowCmd and _uRowCmd.UnitType or ''
  local isSpyUnit=(uTypeName=='UNIT_SPY')
  if turnAct then
    if uHasMP then
      item.operations[#item.operations+1]={type='UNITOPERATION_MOVE_TO',legal_without_parameters=false}
      if item.ranged_attack_targets and #item.ranged_attack_targets>0 then
        item.operations[#item.operations+1]={type='UNITOPERATION_RANGE_ATTACK',legal_without_parameters=false}
      end
      if item.build_improvement_options and #item.build_improvement_options>0 then
        item.operations[#item.operations+1]={type='UNITOPERATION_BUILD_IMPROVEMENT',legal_without_parameters=false}
      end
      if item.trade_route_options and #item.trade_route_options>0 then
        item.operations[#item.operations+1]={type='UNITOPERATION_MAKE_TRADE_ROUTE',legal_without_parameters=false}
      end
      if item.wmd_strike_targets and #item.wmd_strike_targets>0 then
        item.operations[#item.operations+1]={type='UNITOPERATION_WMD_STRIKE',legal_without_parameters=false}
      end
      if item.special_operation_targets then
        for spOp,_ in pairs(item.special_operation_targets) do
          item.operations[#item.operations+1]={type=spOp,legal_without_parameters=false}
        end
      end
      for _,opDef in ipairs(IG.noArgOps) do
        local ok,can=pcall(UnitManager.CanStartOperation,u,opDef.hash,nil,{},true)
        if ok and can==true then
          local entry={type=opDef.type,legal_without_parameters=true}
          local targetField=religionTargetFields[opDef.type]
          if targetField and item.spread_charges and item.spread_charges>0 and item.religion>=0 then
            local targetOk,target=pcall(religionCityTarget,u,opDef.hash,targetField=='purge_target')
            if targetOk then item[targetField]=target
            else out.warnings[#out.warnings+1]=targetField..' unavailable for '..u:GetID()..': '..tostring(target) end
          end
          if opDef.type=='UNITOPERATION_RELIGIOUS_HEAL' and (item.religious_heal_charges or 0)>0 then
            item.religious_heal_targets=religiousHealTargets(u)
          end
          item.operations[#item.operations+1]=entry
        end
      end
    end
    if isSpyUnit then
      for row in GameInfo.UnitOperations() do
        if type(row.OperationType)=='string' and row.OperationType:find('UNITOPERATION_SPY_')==1 then
          item.operations[#item.operations+1]={type=row.OperationType,legal_without_parameters=false}
        end
      end
    end
    -- Always include parameterized command markers when targets exist or promotion is available.
    item.commands[#item.commands+1]={type='UNITCOMMAND_PROMOTE',legal_without_parameters=false}
    if item.form_corps_targets and #item.form_corps_targets>0 then
      item.commands[#item.commands+1]={type='UNITCOMMAND_FORM_CORPS',legal_without_parameters=false}
    end
    if item.form_army_targets and #item.form_army_targets>0 then
      item.commands[#item.commands+1]={type='UNITCOMMAND_FORM_ARMY',legal_without_parameters=false}
    end
    if item.special_command_targets then
      for spCmd,_ in pairs(item.special_command_targets) do
        item.commands[#item.commands+1]={type=spCmd,legal_without_parameters=false}
      end
    end
    local zeroMpCmds={UNITCOMMAND_WAKE=true,UNITCOMMAND_CANCEL=true,UNITCOMMAND_UPGRADE=true,UNITCOMMAND_DELETE=true,UNITCOMMAND_ACTIVATE_GREAT_PERSON=true,UNITCOMMAND_EXIT_FORMATION=true}
    for _,cmdDef in ipairs(IG.noArgCmds) do
      if uHasMP or zeroMpCmds[cmdDef.type] then
        local ok,can,cmdResults=pcall(UnitManager.CanStartCommand,u,cmdDef.hash,{},true)
        if ok and can==true then
          item.commands[#item.commands+1]={type=cmdDef.type,legal_without_parameters=true}
          if cmdDef.type=='UNITCOMMAND_UPGRADE' then
            local target=type(cmdResults)=='table' and GameInfo.Units[cmdResults[UnitCommandResults.UNIT_TYPE]]
            local cost=u:GetUpgradeCost()
            if target and type(cost)=='number' then item.upgrade_option={unit_type=target.UnitType,gold_cost=cost}
            else out.warnings[#out.warnings+1]='upgrade_option unavailable for '..u:GetID() end
          end
        end
      end
    end
    if uHasMP and type(uTypeName)=='string' and uTypeName:find('UNIT_HERO_')==1 then
      for _,cmdDef in ipairs(IG.heroNoArgCmds) do
        local ok,can=pcall(UnitManager.CanStartCommand,u,cmdDef.hash,{},true)
        if ok and can==true then
          item.commands[#item.commands+1]={type=cmdDef.type,legal_without_parameters=true}
        end
      end
    end
  end
  out.units[#out.units+1]=item
end
if out.perf.clock then out.perf.t1=os.clock() end
local pTechs=p:GetTechs()
local hasTechIg={}
local function igHasTech(idx)
  local v=hasTechIg[idx]
  if v==nil then v=pTechs:HasTech(idx); hasTechIg[idx]=v end
  return v
end
local hasCivicIg={}
local function igHasCivic(idx)
  local v=hasCivicIg[idx]
  if v==nil then v=pCulture:HasCivic(idx); hasCivicIg[idx]=v end
  return v
end
local eligProdCats={}
for _,cat in ipairs(IG.prodCats) do
  local list={}
  for _,r in ipairs(cat.rows) do
    local okT=(not r.PrereqTechIdx) or igHasTech(r.PrereqTechIdx)
    local okC=(not r.PrereqCivicIdx) or igHasCivic(r.PrereqCivicIdx)
    if okT and okC then list[#list+1]=r end
  end
  eligProdCats[#eligProdCats+1]={kind=cat.kind,param=cat.param,rows=list}
end
local hasCorpsUnlock=(IG.civicIdx['CIVIC_NATIONALISM']~=nil and igHasCivic(IG.civicIdx['CIVIC_NATIONALISM'])) or (IG.civicIdx['CIVIC_MERCENARIES']~=nil and igHasCivic(IG.civicIdx['CIVIC_MERCENARIES']))
local hasArmyUnlock=(IG.civicIdx['CIVIC_MOBILIZATION']~=nil and igHasCivic(IG.civicIdx['CIVIC_MOBILIZATION']))
-- Always allow formation probe if civ has unique corps/army ability (e.g. Zulu Impi/Ikanda -> Mercenaries, Spain -> Mercantilism, Macedon, etc.)
local checkFormations=(type(MilitaryFormationTypes)=='table' and CityOperationTypes.MILITARY_FORMATION_TYPE~=nil and (hasCorpsUnlock or hasArmyUnlock or pCulture:HasCivic(IG.civicIdx['CIVIC_MERCANTILISM'] or -1)))
CIVAI_IG_CITY_PROD_CACHE=CIVAI_IG_CITY_PROD_CACHE or {}
if CIVAI_IG_CITY_PROD_CACHE._gid~=gidKey or CIVAI_IG_CITY_PROD_CACHE._turn~=curTurn then
  CIVAI_IG_CITY_PROD_CACHE={_gid=gidKey,_turn=curTurn}
end
local cityProdCache=CIVAI_IG_CITY_PROD_CACHE
local adjYields=IG.adjYields
local pTurnActive=p:IsTurnActive()
for _,c in p:GetCities():Members()do
  local item={id=c:GetID(),production_options=arr()}
  item.defense=districtDefense(cityCenterDistrict(c))
  if p:IsTurnActive() then
    local function rangedTargetsFor(targetObj, attackerComp)
      local found=arr()
      local okCan,canFire=pcall(CityManager.CanStartCommand,targetObj,CityCommandTypes.RANGE_ATTACK,{},true)
      if not okCan or canFire~=true then return found end
      local okT,tRes=pcall(CityManager.GetCommandTargets,targetObj,CityCommandTypes.RANGE_ATTACK,{})
      if okT and type(tRes)=='table' then
        for i,idx in ipairs(tRes[CityCommandResults.PLOTS] or {}) do
          local mods=tRes[CityCommandResults.MODIFIERS] or {}
          if (mods[i]==nil or mods[i]==CityCommandResults.MODIFIER_IS_TARGET) and visibility:IsVisible(idx) then
            local pl=Map.GetPlotByIndex(idx)
            local cp={[CityCommandTypes.PARAM_X]=pl:GetX(),[CityCommandTypes.PARAM_Y]=pl:GetY()}
            local okL,canL=pcall(CityManager.CanStartCommand,targetObj,CityCommandTypes.RANGE_ATTACK,cp,true)
            if okL and canL==true then
              found[#found+1]={index=idx,x=pl:GetX(),y=pl:GetY(),
                preview=attackerComp and combatPreview(attackerComp,CombatTypes.RANGED,pl:GetX(),pl:GetY()) or nil}
            end
          end
        end
      end
      return found
    end
    local cityTargets=rangedTargetsFor(c,c:GetComponentID())
    if #cityTargets>0 then item.ranged_attack_targets=cityTargets end
    local combatDistricts=arr()
    pcall(function()
      for _,d in c:GetDistricts():Members() do
        local dRow=GameInfo.Districts[d:GetType()]
        if dRow and dRow.DistrictType~='DISTRICT_CITY_CENTER' and d:GetMaxDamage(DefenseTypes.DISTRICT_GARRISON)>0 then
          local dt=rangedTargetsFor(d,d:GetComponentID())
          local dInfo={id=d:GetID(),type=dRow.DistrictType,x=d:GetX(),y=d:GetY(),defense=districtDefense(d)}
          if #dt>0 then dInfo.ranged_attack_targets=dt end
          combatDistricts[#combatDistricts+1]=dInfo
        end
      end
    end)
    if #combatDistricts>0 then item.combat_districts=combatDistricts end
  end
  local queue=c:GetBuildQueue()
  local hasQueue,rows=pcall(productionQueue,queue)
  if hasQueue then
    item.production_queue=rows
    item.production_queue_limit=MAX_QUEUE_ITEMS
    if #rows>0 then
      local location=queue:GetAt(0).Location
      if type(location)=='table' and type(location.x)=='number' and type(location.y)=='number'
          and location.x>=0 and location.y>=0 then
        item.production_location={x=location.x,y=location.y}
      end
    end
  else
    out.warnings[#out.warnings+1]='production queue unavailable for '..c:GetID()..': '..tostring(rows)
  end
  for _,route in ipairs(c:GetTrade():GetOutgoingRoutes()) do
    out.trade_routes[#out.trade_routes+1]={unit_id=route.TraderUnitID,origin_city=c:GetID(),
      destination_owner=route.DestinationCityPlayer,destination_city=route.DestinationCityID}
  end
  local ownedPlotsN=0
  pcall(function() local pp=Map.GetCityPlots():GetPurchasedPlots(c); if type(pp)=='table' then ownedPlotsN=#pp end end)
  local distN=0
  pcall(function() for _ in c:GetDistricts():Members() do distN=distN+1 end end)
  local curPItem=(hasQueue and #rows>0) and tostring(rows[1].item or '') or ''
  local cpSig=pid..':'..c:GetID()..':'..(pTurnActive and '1' or '0')..':'..curPItem..':'..(hasQueue and #rows or 0)..':'..c:GetPopulation()..':'..ownedPlotsN..':'..distN
  -- Read placement candidates only for an empty queue or a single item
  -- finishing next turn. The active turn still rebuilds and verifies legality.
  local readPlacement=pTurnActive
  if not readPlacement and snapMode=='offturn_spec' and hasQueue then
    readPlacement=#rows==0
    if #rows==1 then
      local qItem=GameInfo.Units[curPItem] or GameInfo.Buildings[curPItem] or GameInfo.Projects[curPItem]
      if qItem then
        local okLeft,left=pcall(queue.GetTurnsLeft,queue,qItem.Hash)
        readPlacement=okLeft and left==1
      end
    end
  end
  local cachedProd=cityProdCache[cpSig]
  if cachedProd and snapMode=='fast_wave' and hasQueue and #rows>0 then
    item.production_options=cachedProd
  else
  for _,category in ipairs(eligProdCats)do
    for _,row in ipairs(category.rows)do
      if queue:CanProduce(row.Hash,true)then
        local params={};params[CityOperationTypes[category.param]]=row.Hash
        local ok,can=pcall(CityManager.CanStartOperation,c,CityOperationTypes.BUILD,params,true)
        local entry={item=row.Item,item_type=category.kind,cost=row.Cost,legal_without_coordinates=ok and can==true}
        if type(row.Maintenance)=='number' and row.Maintenance>0 then entry.maintenance=row.Maintenance end
        if category.kind=='UNIT' then
          if type(row.Combat)=='number' and row.Combat>0 then entry.combat=row.Combat end
          if type(row.RangedCombat)=='number' and row.RangedCombat>0 then entry.ranged=row.RangedCombat end
          if type(row.BaseMoves)=='number' and row.BaseMoves>0 then entry.moves=row.BaseMoves end
        elseif category.kind=='BUILDING' and row.IsWonder then
          entry.is_wonder=true
          if row.Desc then entry.desc=row.Desc end
        end
        local okTrn,trn=pcall(queue.GetTurnsLeft,queue,row.Hash)
        if okTrn and type(trn)=='number' and trn>=0 then entry.turns=trn end
        if category.kind=='DISTRICT' then
          entry.repair=c:GetDistricts():IsPillaged(row.Index)
        elseif category.kind=='BUILDING' then
          entry.repair=c:GetBuildings():IsPillaged(row.Hash)
        end
        if category.kind=='DISTRICT' or (category.kind=='BUILDING' and row.IsWonder) then
          entry.placement_required=not queue:HasBeenPlaced(row.Hash)
          if entry.placement_required and readPlacement then
            local success,results=pcall(CityManager.GetOperationTargets,c,CityOperationTypes.BUILD,params)
            if success and type(results)=='table' then
              entry.placement_targets=arr()
              params[CityOperationTypes.PARAM_INSERT_MODE]=CityOperationTypes.VALUE_EXCLUSIVE
              for _,index in ipairs(results[CityOperationResults.PLOTS] or {}) do
                local plot=Map.GetPlotByIndex(index)
                if plot and plot:GetOwner()==pid then
                  params[CityOperationTypes.PARAM_X]=plot:GetX()
                  params[CityOperationTypes.PARAM_Y]=plot:GetY()
                  local okPl,canPl=pcall(CityManager.CanStartOperation,c,CityOperationTypes.BUILD,params,true)
                  if okPl and canPl==true then
                    local tgt=coordinates(plot)
                    if category.kind=='DISTRICT' and plot.GetAdjacencyYield then
                      local adj={}
                      for _,ay in ipairs(adjYields) do
                        local okA,av=pcall(plot.GetAdjacencyYield,plot,pid,c:GetID(),row.Index,ay[3])
                        if okA and type(av)=='number' and av~=0 then adj[ay[2]]=av end
                      end
                      if next(adj)~=nil then tgt.adj=adj end
                    end
                    entry.placement_targets[#entry.placement_targets+1]=tgt
                  end
                end
              end
            else
              out.warnings[#out.warnings+1]='production placement targets unavailable for '..entry.item..':'..c:GetID()
            end
          end
        end
        if hasQueue and #rows<MAX_QUEUE_ITEMS and not entry.placement_required and pTurnActive then
          params[CityOperationTypes.PARAM_INSERT_MODE]=CityOperationTypes.VALUE_APPEND
          local okAp,canAp=pcall(CityManager.CanStartOperation,c,CityOperationTypes.BUILD,params,true)
          entry.can_append=okAp and canAp==true
        end
        if category.kind=='UNIT' and pTurnActive and checkFormations then
          local forms=arr()
          for _,fname in ipairs({'CORPS_MILITARY_FORMATION','ARMY_MILITARY_FORMATION'}) do
            local fval=MilitaryFormationTypes[fname]
            if fval~=nil then
              local fp={[CityOperationTypes.PARAM_UNIT_TYPE]=row.Hash,[CityOperationTypes.MILITARY_FORMATION_TYPE]=fval,[CityOperationTypes.PARAM_INSERT_MODE]=CityOperationTypes.VALUE_EXCLUSIVE}
              local okF,canF=pcall(CityManager.CanStartOperation,c,CityOperationTypes.BUILD,fp,true)
              if okF and canF==true then forms[#forms+1]=fname end
            end
          end
          if #forms>0 then entry.formations=forms end
        end
        item.production_options[#item.production_options+1]=entry
      end
    end
  end
  cityProdCache[cpSig]=item.production_options
  end
  out.cities[#out.cities+1]=item
end
if out.perf.clock then
  local t2=os.clock()
  out.perf={units_ms=math.floor((out.perf.t1-out.perf.t0)*1000),cities_ms=math.floor((t2-out.perf.t1)*1000),units=#out.units,cities=#out.cities}
else
  out.perf=nil
end
print('CIVAI_JSON|'..CivAIEncode(out))
out=nil
if collectgarbage then collectgarbage('step',200) end
