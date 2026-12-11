-- Additional normal player decisions, literal game facts only. Read-only.
local pid=CIVAI_PLAYER
local snapMode=CIVAI_SNAP_MODE or 'full_w1'
local p=assert(Players[pid])
local arr=CivAIArray
local function L(s) return type(s)=='string' and s~='' and Locale.Lookup(s) or '' end
local out={politics={slots=arr(),policies=arr(),governments=arr()},cities=arr(),units=arr(),city_commands=arr(),city_command_parameters=arr(),warnings=arr()}
local gidKey=tostring(Game:GetProperty('CIVAI_TEST_ID') or '')..':'..tostring(GameConfiguration.GetValue('GAME_SYNC_RANDOM_SEED') or '')
local EC=CIVAI_EXT_STATIC_CACHE
if not EC or not EC.v1 then
  EC={v1=true,techIdx={},civicIdx={},yieldIdx={},cityCmds=arr(),cityCmdParams=arr(),allBld={},buyUnits={},buyBlds={},buyDists={},promos={},adjYields={}}
  for r in GameInfo.Technologies() do EC.techIdx[r.TechnologyType]=r.Index end
  for r in GameInfo.Civics() do EC.civicIdx[r.CivicType]=r.Index end
  for y in GameInfo.Yields() do EC.yieldIdx[y.YieldType]=y.Index end
  for _,ay in ipairs({{'YIELD_FOOD','F'},{'YIELD_PRODUCTION','P'},{'YIELD_GOLD','G'},{'YIELD_SCIENCE','SCI'},{'YIELD_CULTURE','CUL'},{'YIELD_FAITH','FAI'}}) do
    if EC.yieldIdx[ay[1]]~=nil then EC.adjYields[#EC.adjYields+1]={ay[2],EC.yieldIdx[ay[1]]} end
  end
  for key,value in pairs(CityCommandTypes) do
    if type(value)=='number' then
      if key:find('PARAM_')==1 then EC.cityCmdParams[#EC.cityCmdParams+1]=key
      elseif key:find('VALUE_')~=1 then EC.cityCmds[#EC.cityCmds+1]={type=key,hash=value} end
    end
  end
  for row in GameInfo.Buildings() do
    EC.allBld[#EC.allBld+1]={Index=row.Index,BuildingType=row.BuildingType}
    -- GameCore CityCommand::PURCHASE dereferences pBuilding->PrereqDistrict without a null check
    -- (+0x71c4bc reading 0x14); World Wonders (IsWonder=1, PrereqDistrict=NULL) and InternalOnly
    -- buildings crash the game engine if purchased. Official ProductionPanel.lua never probes them.
    local skip_row=false
    if row.IsWonder or row.InternalOnly or not row.PrereqDistrict then skip_row=true end
    if not skip_row then
      EC.buyBlds[#EC.buyBlds+1]={Hash=row.Hash,Index=row.Index,Item=row.BuildingType,PrereqTechIdx=row.PrereqTech and EC.techIdx[row.PrereqTech] or nil,PrereqCivicIdx=row.PrereqCivic and EC.civicIdx[row.PrereqCivic] or nil}
    end
  end
  for row in GameInfo.Units() do
    local skip_row=false
    if not row.CanTrain and not row.MustPurchase and not row.PurchaseYield then skip_row=true end
    if not skip_row then
      EC.buyUnits[#EC.buyUnits+1]={Hash=row.Hash,Index=row.Index,Item=row.UnitType,PrereqTechIdx=row.PrereqTech and EC.techIdx[row.PrereqTech] or nil,PrereqCivicIdx=row.PrereqCivic and EC.civicIdx[row.PrereqCivic] or nil}
    end
  end
  for row in GameInfo.Districts() do
    if not row.InternalOnly then
      EC.buyDists[#EC.buyDists+1]={Hash=row.Hash,Index=row.Index,Item=row.DistrictType,PrereqTechIdx=row.PrereqTech and EC.techIdx[row.PrereqTech] or nil,PrereqCivicIdx=row.PrereqCivic and EC.civicIdx[row.PrereqCivic] or nil}
    end
  end
  for row in GameInfo.UnitPromotions() do
    EC.promos[#EC.promos+1]={Index=row.Index,Type=row.UnitPromotionType}
  end
  CIVAI_EXT_STATIC_CACHE=EC
end
local function read(name,fn)
 local ok,result=pcall(fn)
 if ok then return result end
 out.warnings[#out.warnings+1]=name..': '..tostring(result)
end
if CivAIGreatWorkSlots then out.great_work_slots=read('great_works.slots',function()return CivAIGreatWorkSlots(p)end) or arr() end
local culture=p:GetCulture()
local government=GameInfo.Governments[culture:GetCurrentGovernment()]
out.politics.current_government=government and government.GovernmentType
-- Anarchy, as the launch bar and the government screen's confirmation show it (2026-11-28: a change turned the
-- current government into none and the readback failed).
out.politics.in_anarchy=read('politics.anarchy',function()return culture:IsInAnarchy()end)
if out.politics.in_anarchy then out.politics.anarchy_end_turn=read('politics.anarchy_end',function()return culture:GetAnarchyEndTurn()end) end
out.politics.government_change_made=read('politics.change_made',function()return culture:GovernmentChangeMade()end)
out.politics.policy_change_cost=read('policy.cost',function()return culture:GetCostToUnlockPolicies()end)
local policiesAvailable=p:IsTurnActive() and Game.IsAllowStrategicCommands(pid) and not culture:PolicyChangeMade()
local unlockByFaith=tonumber(GameInfo.GlobalParameters['GOVERNMENT_UNLOCK_WITH_FAITH'].Value)~=0
local balance=unlockByFaith and p:GetReligion():GetFaithBalance() or p:GetTreasury():GetGoldBalance()
local cost=out.politics.policy_change_cost
out.politics.policy_unlock_yield=unlockByFaith and 'YIELD_FAITH' or 'YIELD_GOLD'
out.politics.can_change_policies=policiesAvailable and cost==0 and
  (culture:CivicCompletedThisTurn() or culture:GetNumPolicySlotsOpen()>0)
out.politics.can_unlock_policies=policiesAvailable and type(cost)=='number' and cost>0 and balance>=cost
for row in GameInfo.Governments() do
 if culture:IsGovernmentUnlocked(row.Index) then
  out.politics.governments[#out.politics.governments+1]={type=row.GovernmentType,name=L(row.Name),description=L(row.InherentBonusDesc),can_change=culture:CanChangeGovernment(row.Hash),anarchy_turns=read('politics.anarchy_turns',function()return culture:GetAnarchyTurns(row.Index)end)}
 end
end
for row in GameInfo.Policies() do
 if culture:IsPolicyUnlocked(row.Index) and not culture:IsPolicyObsolete(row.Index) then
  out.politics.policies[#out.politics.policies+1]={type=row.PolicyType,name=L(row.Name),description=L(row.Description),slot_type=row.GovernmentSlotType,active=culture:IsPolicyActive(row.Index)}
 end
end
for slot=0,culture:GetNumPolicySlots()-1 do
 local slotType=GameInfo.GovernmentSlots[culture:GetSlotType(slot)]
 local policy=GameInfo.Policies[culture:GetSlotPolicy(slot)]
 local item={index=slot,type=slotType and slotType.GovernmentSlotType,policy=policy and policy.PolicyType,eligible=arr()}
 for _,option in ipairs(out.politics.policies) do
  if culture:CanSlotPolicy(GameInfo.Policies[option.type].Hash,slot) then item.eligible[#item.eligible+1]=option.type end
 end
 out.politics.slots[#out.politics.slots+1]=item
end
out.city_command_parameters=EC.cityCmdParams
out.city_commands=EC.cityCmds
local pTechs=p:GetTechs()
local hasT,hasC={},{}
local function eHasTech(idx) local v=hasT[idx]; if v==nil then v=pTechs:HasTech(idx); hasT[idx]=v end; return v end
local function eHasCivic(idx) local v=hasC[idx]; if v==nil then v=culture:HasCivic(idx); hasC[idx]=v end; return v end
local goldBal=read('ext.gold',function()return p:GetTreasury():GetGoldBalance()end) or 0
local faithBal=read('ext.faith',function()return p:GetReligion():GetFaithBalance()end) or 0
local checkYields={}
if goldBal>=40 then checkYields[#checkYields+1]={'YIELD_GOLD',EC.yieldIdx['YIELD_GOLD']} end
if faithBal>=40 then checkYields[#checkYields+1]={'YIELD_FAITH',EC.yieldIdx['YIELD_FAITH']} end
local eligBuyUnits,eligBuyBlds,eligBuyDists={},{},{}
if #checkYields>0 then
  for _,r in ipairs(EC.buyUnits) do if ((not r.PrereqTechIdx) or eHasTech(r.PrereqTechIdx)) and ((not r.PrereqCivicIdx) or eHasCivic(r.PrereqCivicIdx)) then eligBuyUnits[#eligBuyUnits+1]=r end end
  for _,r in ipairs(EC.buyBlds) do if ((not r.PrereqTechIdx) or eHasTech(r.PrereqTechIdx)) and ((not r.PrereqCivicIdx) or eHasCivic(r.PrereqCivicIdx)) then eligBuyBlds[#eligBuyBlds+1]=r end end
  for _,r in ipairs(EC.buyDists) do if ((not r.PrereqTechIdx) or eHasTech(r.PrereqTechIdx)) and ((not r.PrereqCivicIdx) or eHasCivic(r.PrereqCivicIdx)) then eligBuyDists[#eligBuyDists+1]=r end end
end
local checkBuyForms=(type(MilitaryFormationTypes)=='table') and (
  (EC.civicIdx['CIVIC_NATIONALISM']~=nil and eHasCivic(EC.civicIdx['CIVIC_NATIONALISM']))
  or (EC.civicIdx['CIVIC_MOBILIZATION']~=nil and eHasCivic(EC.civicIdx['CIVIC_MOBILIZATION']))
  or (EC.civicIdx['CIVIC_MERCENARIES']~=nil and eHasCivic(EC.civicIdx['CIVIC_MERCENARIES']))
  or (EC.civicIdx['CIVIC_MERCANTILISM']~=nil and eHasCivic(EC.civicIdx['CIVIC_MERCANTILISM']))
)
local distBuyCities={}
if #checkYields>0 and p:IsTurnActive() then
  pcall(function()
    local govs=p:GetGovernors()
    if govs then
      for _,gType in ipairs({'GOVERNOR_THE_MERCHANT','GOVERNOR_THE_CARDINAL'}) do
        local gRow=GameInfo.Governors and GameInfo.Governors[gType]
        local gov=gRow and govs:GetGovernor(gRow.Hash) or nil
        if gov then
          local ac=gov:GetAssignedCity()
          if ac and ac:GetOwner()==pid then distBuyCities[ac:GetID()]=true end
        end
      end
    end
  end)
end
local pTurnAct=p:IsTurnActive()
for _,c in p:GetCities():Members() do
 local item={id=c:GetID(),yield_preferences=arr(),plots=arr(),purchases=arr(),buildings=arr()}
 local cBlds=c:GetBuildings()
 for _,row in ipairs(EC.allBld) do if cBlds:HasBuilding(row.Index) then item.buildings[#item.buildings+1]=row.BuildingType end end
 local citizens=c:GetCitizens()
 for yield in GameInfo.Yields() do
  item.yield_preferences[#item.yield_preferences+1]={type=yield.YieldType,favored=citizens:IsFavoredYield(yield.Index),disfavored=citizens:IsDisfavoredYield(yield.Index)}
 end
 local purchased=read('city.plots',function()return Map.GetCityPlots():GetPurchasedPlots(c)end) or {}
 for _,index in pairs(purchased) do
  local plot=Map.GetPlotByIndex(index)
  if plot then
   local district=GameInfo.Districts[plot:GetDistrictType()]
   local wonder=GameInfo.Buildings[plot:GetWonderType()]
   item.plots[#item.plots+1]={index=index,x=plot:GetX(),y=plot:GetY(),worked=citizens:IsPlotWorked(index),
      district=district and district.DistrictType or false,wonder=wonder and wonder.BuildingType or false}
  end
 end
 if #checkYields>0 then
  local cGold=c:GetGold()
  for _,cat in ipairs({{rows=eligBuyUnits,param='PARAM_UNIT_TYPE',kind='UNIT'},{rows=eligBuyBlds,param='PARAM_BUILDING_TYPE',kind='BUILDING'}}) do
   local pKey=CityCommandTypes[cat.param]
   for _,row in ipairs(cat.rows) do
    for _,yp in ipairs(checkYields) do
     local yield,currency=yp[1],yp[2]
     local params={[pKey]=row.Hash,[CityCommandTypes.PARAM_YIELD_TYPE]=currency}
     local ok,can=pcall(CityManager.CanStartCommand,c,CityCommandTypes.PURCHASE,params,true)
     if ok and can then
      local cost=read('purchase.cost',function()
       if cat.kind=='UNIT' then
        return cGold:GetPurchaseCost(currency,row.Hash,MilitaryFormationTypes.STANDARD_MILITARY_FORMATION)
       end
       return cGold:GetPurchaseCost(currency,row.Hash)
      end)
      item.purchases[#item.purchases+1]={item_type=cat.kind,item=row.Item,yield_type=yield,cost=cost}
      if cat.kind=='UNIT' and checkBuyForms then
       for _,fname in ipairs({'CORPS_MILITARY_FORMATION','ARMY_MILITARY_FORMATION'}) do
        local fval=MilitaryFormationTypes[fname]
        if fval~=nil then
         local fp={[CityCommandTypes.PARAM_UNIT_TYPE]=row.Hash,[CityCommandTypes.PARAM_YIELD_TYPE]=currency,[CityCommandTypes.PARAM_MILITARY_FORMATION_TYPE]=fval}
         local okF,canF=pcall(CityManager.CanStartCommand,c,CityCommandTypes.PURCHASE,fp,true)
         if okF and canF then
          local fcost=read('purchase.formation_cost',function()return cGold:GetPurchaseCost(currency,row.Hash,fval)end)
          item.purchases[#item.purchases+1]={item_type='UNIT',item=row.Item,yield_type=yield,cost=fcost,formation=fname}
         end
        end
       end
      end
     end
    end
   end
  end
 end
 -- District purchases with gold or faith (only probe in cities with Reyna/Moksha assigned; ProductionPanel.lua).
 if pTurnAct and #checkYields>0 and distBuyCities[c:GetID()] then
  local cGold=c:GetGold()
  for _,row in ipairs(eligBuyDists) do
   for _,yp in ipairs(checkYields) do
    local yield,currency=yp[1],yp[2]
    local params={[CityCommandTypes.PARAM_DISTRICT_TYPE]=row.Hash,[CityCommandTypes.PARAM_YIELD_TYPE]=currency}
    local okD,canD=pcall(CityManager.CanStartCommand,c,CityCommandTypes.PURCHASE,params,true)
    if okD and canD then
     local okT,tRes=pcall(CityManager.GetCommandTargets,c,CityCommandTypes.PURCHASE,params)
     local sites=arr()
     if okT and type(tRes)=='table' then
      for _,idx in ipairs(tRes[CityCommandResults.PLOTS] or {}) do
       local pl=Map.GetPlotByIndex(idx)
       if pl and pl:GetOwner()==pid then
        params[CityCommandTypes.PARAM_X]=pl:GetX();params[CityCommandTypes.PARAM_Y]=pl:GetY()
        local okP,canP=pcall(CityManager.CanStartCommand,c,CityCommandTypes.PURCHASE,params,true)
        if okP and canP then
         local site={x=pl:GetX(),y=pl:GetY()}
         if pl.GetAdjacencyYield then
          local adj={}
          for _,ay in ipairs(EC.adjYields) do
           local okA,av=pcall(pl.GetAdjacencyYield,pl,pid,c:GetID(),row.Index,ay[2])
           if okA and type(av)=='number' and av~=0 then adj[ay[1]]=av end
          end
          if next(adj)~=nil then site.adj=adj end
         end
         sites[#sites+1]=site
        end
       end
      end
     end
     if #sites>0 then
      local cost=read('purchase.district_cost',function()return cGold:GetPurchaseCost(currency,row.Hash)end)
      item.purchases[#item.purchases+1]={item_type='DISTRICT',item=row.Item,yield_type=yield,cost=cost,placement_targets=sites}
     end
    end
   end
  end
 end
 -- Loyalty and occupation, as the city banner and city panel show them (11-27: Beijing flipped to the Free Cities unseen).
 local identity=read('city.cultural_identity',function()return c:GetCulturalIdentity()end)
 if identity then
  item.loyalty=read('city.loyalty',function()return {current=identity:GetLoyalty(),maximum=identity:GetMaxLoyalty(),
   per_turn=identity:GetLoyaltyPerTurn(),turns_to_conversion=identity:GetTurnsToConversion(),
   potential_new_owner=identity:GetPotentialTransferPlayer()}end)
 end
 if item.loyalty and identity then
  item.loyalty.sources=read('city.loyalty_sources',function()
   local sources=arr()
   for _,entry in ipairs(identity:GetIdentitySourcesDetailedBreakdown() or {}) do
    local label,value=next(entry)
    if type(value)=='number' and value~=0 then sources[#sources+1]={source=L(tostring(label)),per_turn=value} end
   end
   return sources
  end)
 end
 -- Growth, amenities and housing, as the city panel shows them (2026-11-28).
 item.growth=read('city.growth',function()
  local g=c:GetGrowth()
  local rows=GameInfo.Happinesses
  local happiness=rows and rows[g:GetHappiness()]
  return {food_surplus=g:GetFoodSurplus(),food=g:GetFood(),growth_threshold=g:GetGrowthThreshold(),
   turns_until_growth=g:GetTurnsUntilGrowth(),turns_until_starvation=g:GetTurnsUntilStarvation(),
   housing=g:GetHousing(),amenities=g:GetAmenities(),amenities_needed=g:GetAmenitiesNeeded(),
   amenities_lost_to_war_weariness=g:GetAmenitiesLostFromWarWeariness(),
   amenities_lost_to_bankruptcy=g:GetAmenitiesLostFromBankruptcy(),
   happiness=happiness and happiness.HappinessType or g:GetHappiness()}
 end)
 item.occupied=read('city.occupied',function()return c:IsOccupied()end)
 item.owner_before_occupation=read('city.owner_before_occupation',function()return c:GetOwnerBeforeOccupation()end)
 item.founder=read('city.founder',function()return c:GetOriginalOwner()end)
 -- City power status (Gathering Storm CityPanelPower.lua / PowerLensManager.lua).
 read('city.power',function()
  local pw=c.GetPower and c:GetPower() or nil
  if not pw then return end
  local req=pw.GetRequiredPower and pw:GetRequiredPower() or 0
  local free=pw.GetFreePower and pw:GetFreePower() or 0
  local temp=pw.GetTemporaryPower and pw:GetTemporaryPower() or 0
  local gen=free+temp
  if pw.IsFullyPoweredByActiveProject and pw:IsFullyPoweredByActiveProject()==true and gen<req then gen=req end
  local powered=(req<=0) or (pw.IsFullyPowered and pw:IsFullyPowered()==true) or false
  item.power_required=req
  item.power_generated=gen
  item.is_powered=powered
 end)
 item.religion=read('city.religion',function()
  local r=c:GetReligion();if not r then return nil end
  local maj=r:GetMajorityReligion()
  local majRow=maj and maj>=0 and GameInfo.Religions[maj]
  local followers=arr()
  for _,entry in ipairs(r:GetReligionsInCity() or {}) do
   if type(entry.Religion)=='number' and entry.Religion>=0 and entry.Followers and entry.Followers>0 then
    local row=GameInfo.Religions[entry.Religion]
    followers[#followers+1]={religion=row and row.ReligionType or entry.Religion,followers=entry.Followers}
   end
  end
  return {majority=majRow and majRow.ReligionType or (maj and maj>=0 and maj or false),followers=followers}
 end)
 out.cities[#out.cities+1]=item
end
out.visible_city_religions=arr()
read('visible_city_religions',function()
 local vis=PlayersVisibility[pid]
 if not vis then return end
 for _,other in ipairs(PlayerManager.GetAlive()) do
  local oid=other:GetID()
  if oid~=pid then
   for _,c in other:GetCities():Members() do
    local x,y=c:GetX(),c:GetY()
    if vis:IsRevealed(x,y) then
     local r=c:GetReligion()
     if r then
      local maj=r:GetMajorityReligion()
      local majRow=maj and maj>=0 and GameInfo.Religions[maj]
      local followers=arr()
      for _,entry in ipairs(r:GetReligionsInCity() or {}) do
       if type(entry.Religion)=='number' and entry.Religion>=0 and entry.Followers and entry.Followers>0 then
        local row=GameInfo.Religions[entry.Religion]
        followers[#followers+1]={religion=row and row.ReligionType or entry.Religion,followers=entry.Followers}
       end
      end
      if majRow or #followers>0 then
       out.visible_city_religions[#out.visible_city_religions+1]={x=x,y=y,majority=majRow and majRow.ReligionType or (maj and maj>=0 and maj or false),followers=followers}
      end
     end
    end
   end
  end
 end
end)
CIVAI_EXT_PROMO_CACHE=CIVAI_EXT_PROMO_CACHE or {}
if CIVAI_EXT_PROMO_CACHE._gid~=gidKey then CIVAI_EXT_PROMO_CACHE={_gid=gidKey} end
local pPromoCache=CIVAI_EXT_PROMO_CACHE
for _,u in p:GetUnits():Members() do
 if not u:IsDelayedDeath() and not u:IsDead() then
  local exp=u:GetExperience()
  local uid=u:GetID()
  local xpPts=exp:GetExperiencePoints()
  local xpNext=exp.GetExperienceForNextLevel and exp:GetExperienceForNextLevel() or 0
  local pk=pid..':'..uid
  local pKey=tostring(xpPts)..':'..tostring(xpNext)
  local item={id=uid,name=u:GetName(),experience=xpPts,promotions=arr(),promotion_options=arr()}
  local cPro=pPromoCache[pk]
  if cPro and cPro.k==pKey then
   item.promotions=cPro.list
  else
   local plist=arr()
   for _,row in ipairs(EC.promos) do
    if exp:HasPromotion(row.Index) then plist[#plist+1]=row.Type end
   end
   pPromoCache[pk]={k=pKey,list=plist}
   item.promotions=plist
  end
  if pTurnAct then
   local ok,can,res=pcall(UnitManager.CanStartCommand,u,UnitCommandTypes.PROMOTE,false,true)
   if ok and can and res and res[UnitCommandResults.PROMOTIONS] then
    for _,ePromo in ipairs(res[UnitCommandResults.PROMOTIONS]) do
     local row=GameInfo.UnitPromotions[ePromo]
     if row then item.promotion_options[#item.promotion_options+1]={type=row.UnitPromotionType,name=L(row.Name),description=L(row.Description)} end
    end
   end
  end
  out.units[#out.units+1]=item
 end
end
if CIVAI_CITY_DETAILS then
 for _,details in ipairs(CIVAI_CITY_DETAILS.cities) do
  for _,city in ipairs(out.cities) do if city.id==details.id then
   for key,value in pairs(details) do if key~='id' then city[key]=value end end
  end end
 end
 for _,warning in ipairs(CIVAI_CITY_DETAILS.warnings) do out.warnings[#out.warnings+1]=warning end
end
-- Pending captured/rebellious city choices (RazeCity.lua and DisloyalCityChooser.lua).
read('city_destroy_directives',function()
 if type(CityDestroyDirectives)=='table' then
  out.city_destroy_directives={}
  for k,v in pairs(CityDestroyDirectives) do if type(v)=='number' then out.city_destroy_directives[k]=v end end
 end
end)
read('captured_city_choice',function()
 local cap=p:GetCities():GetNextCapturedCity()
 if cap then
  local dirs=arr()
  for _,name in ipairs({'KEEP','RAZE','LIBERATE_FOUNDER','LIBERATE_PREVIOUS_OWNER'}) do
   local flag=CityDestroyDirectives and CityDestroyDirectives[name]
   if flag~=nil then
    local cp={[CityCommandTypes.PARAM_FLAGS]=flag}
    local okC,canC=pcall(CityManager.CanStartCommand,cap,CityCommandTypes.DESTROY,cp,true)
    if okC and canC==true then dirs[#dirs+1]=name end
   end
  end
  if #dirs>0 then
   out.captured_city_choice={city_id=cap:GetID(),name=L(cap:GetName()),population=cap:GetPopulation(),
    original_owner=cap:GetOriginalOwner(),owner_before_occupation=cap:GetOwnerBeforeOccupation(),
    can_raze=cap:CanRaze(),directives=dirs}
  end
 end
end)
read('rebellious_city_choice',function()
 local citiesObj=p:GetCities()
 if type(citiesObj.GetNextRebelledCity)=='function' then
  local reb=citiesObj:GetNextRebelledCity()
  if reb then
   local dirs=arr()
   for _,name in ipairs({'KEEP','REJECT'}) do
    local flag=CityDestroyDirectives and CityDestroyDirectives[name]
    if flag~=nil then
     local cp={[CityCommandTypes.PARAM_FLAGS]=flag}
     local okC,canC=pcall(CityManager.CanStartCommand,reb,CityCommandTypes.DESTROY,cp,true)
     if okC and canC==true then dirs[#dirs+1]=name end
    end
   end
   if #dirs>0 then
    out.rebellious_city_choice={city_id=reb:GetID(),name=L(reb:GetName()),population=reb:GetPopulation(),directives=dirs}
   end
  end
 end
end)
print('CIVAI_JSON|'..CivAIEncode(out))
out=nil
