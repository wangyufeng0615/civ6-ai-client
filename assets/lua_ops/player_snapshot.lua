-- Read-only normal player operation catalogue. No choices or recommendations.
local pid=CIVAI_PLAYER
local snapMode=CIVAI_SNAP_MODE or 'full_w1'
local p=assert(Players[pid])
local arr=CivAIArray
local function lookup(text) if type(text)=='string' and text~='' then return Locale.Lookup(text) end return '' end
local out={player_operations=arr(),player_operation_parameters=arr(),player_operation_constants={},religion={belief_options=arr()},governors={types=arr()},city_states=arr(),warnings=arr()}
local gidKey=tostring(Game:GetProperty('CIVAI_TEST_ID') or '')..':'..tostring(GameConfiguration.GetValue('GAME_SYNC_RANDOM_SEED') or '')
CIVAI_PS_META=CIVAI_PS_META or {}
if CIVAI_PS_META._gid~=gidKey then CIVAI_PS_META={_gid=gidKey,traits={},names={},csMeta={}} end
local psMeta=CIVAI_PS_META
local PSC=CIVAI_PS_STATIC_CACHE
if not PSC or not PSC.v1 then
  PSC={v1=true,ops=arr(),opParams=arr(),opConsts={},gpDist={}}
  for key,value in pairs(PlayerOperations) do
   if type(value)=='number' then
    if key:find('PARAM_')==1 then PSC.opParams[#PSC.opParams+1]=key
    elseif key:find('VALUE_')==1 then PSC.opConsts[key]=value
    elseif key~='EXECUTE_SCRIPT' and key~='START_OBSERVER_MODE' then
     PSC.ops[#PSC.ops+1]={type=key,hash=value}
    end
   end
  end
  for row in GameInfo.GreatPersonClasses() do
   if row.UnitType and row.DistrictType then PSC.gpDist[row.UnitType]=row.DistrictType end
  end
  CIVAI_PS_STATIC_CACHE=PSC
end
out.great_people={available=arr(),recruited=arr()}
if CIVAI_ESPIONAGE then
 for _,message in ipairs(CIVAI_ESPIONAGE.warnings) do out.warnings[#out.warnings+1]=message end
 CIVAI_ESPIONAGE.warnings=nil
 if (CIVAI_ESPIONAGE.capacity or 0)>0 or #CIVAI_ESPIONAGE.units>0
    or #CIVAI_ESPIONAGE.off_map>0 or #CIVAI_ESPIONAGE.recent_missions>0 then
  out.espionage=CIVAI_ESPIONAGE
 end
end
local function read(label,fn)
 local ok,result=pcall(fn)
 if ok then return result end
 out.warnings[#out.warnings+1]=label..': '..tostring(result)
end
out.player_operation_parameters=PSC.opParams
out.player_operation_constants=PSC.opConsts
out.player_operations=PSC.ops
read('religion',function()
 local r=p:GetReligion()
 out.religion.faith=r:GetFaithBalance();out.religion.faith_per_turn=r:GetFaithYield()
 out.religion.can_create_pantheon=r:CanCreatePantheon()
 local pantheon=GameInfo.Beliefs[r:GetPantheon()]
 out.religion.pantheon=pantheon and pantheon.BeliefType
 local religion=GameInfo.Religions[r:GetReligionTypeCreated()]
 out.religion.founded_religion=religion and religion.ReligionType
 out.religion.has_prophet=r:HasReligiousFoundingUnit()
 local holyCity=r:GetHolyCityID()
 if type(holyCity)=='table' then
  if holyCity.player==pid then out.religion.holy_city_id=holyCity.id end
 elseif type(holyCity)=='number' and holyCity>=0 then
  out.religion.holy_city_id=holyCity
 end
 out.religion.beliefs_earned=r:GetNumBeliefsEarned()
 out.religion.creation_options=arr()
 out.religion.owned_beliefs=arr()
 out.religion.add_belief_options=arr()
 local world=Game.GetReligion()
 if out.religion.can_create_pantheon then
  for row in GameInfo.Beliefs() do
   if row.BeliefClassType=='BELIEF_CLASS_PANTHEON' and not world:IsInSomePantheon(row.Index) and not world:IsInSomeReligion(row.Index) then
    out.religion.belief_options[#out.religion.belief_options+1]={type=row.BeliefType,name=lookup(row.Name),description=lookup(row.Description)}
   end
  end
 end
 if not religion and pantheon and p:IsTurnActive() and out.religion.beliefs_earned>0 then
  for row in GameInfo.Religions() do
   if not row.Pantheon and not row.RequiresCustomName and not world:HasBeenFounded(row.Index) then
    local params={[PlayerOperations.PARAM_RELIGION_TYPE]=row.Hash,
                  [PlayerOperations.PARAM_INSERT_MODE]=PlayerOperations.VALUE_EXCLUSIVE}
    local okFr,canFr=pcall(UI.CanStartPlayerOperation,pid,PlayerOperations.FOUND_RELIGION,params,true)
    if okFr and canFr==true then
     out.religion.creation_options[#out.religion.creation_options+1]={type=row.ReligionType,name=lookup(row.Name)}
    end
   end
  end
 end
 if religion then
  local classes={}
  for _,entry in ipairs(world:GetReligions()) do
   if entry.Religion==religion.Index then
    out.religion.founder=entry.Founder
    for _,index in ipairs(entry.Beliefs) do
     local belief=GameInfo.Beliefs[index]
     if belief and belief.BeliefClassType~='BELIEF_CLASS_PANTHEON' then
      classes[belief.BeliefClassType]=true
      out.religion.owned_beliefs[#out.religion.owned_beliefs+1]={type=belief.BeliefType,class=belief.BeliefClassType}
     end
    end
    break
   end
  end
  local count=#out.religion.owned_beliefs
  if p:IsTurnActive() and out.religion.founder==pid and out.religion.beliefs_earned>count then
   for row in GameInfo.Beliefs() do
    local kind=row.BeliefClassType
    if (kind=='BELIEF_CLASS_FOLLOWER' or (count>0 and kind~='BELIEF_CLASS_PANTHEON')) and not classes[kind]
       and not world:IsInSomePantheon(row.Index) and not world:IsInSomeReligion(row.Index)
       and not world:IsTooManyForReligion(row.Index,religion.Index) then
     local params={[PlayerOperations.PARAM_BELIEF_TYPE]=row.Hash,
                   [PlayerOperations.PARAM_INSERT_MODE]=PlayerOperations.VALUE_EXCLUSIVE}
     local okAb,canAb=pcall(UI.CanStartPlayerOperation,pid,PlayerOperations.ADD_BELIEF,params,true)
     if okAb and canAb==true then
      out.religion.add_belief_options[#out.religion.add_belief_options+1]={type=row.BeliefType,class=kind,
       name=lookup(row.Name),description=lookup(row.Description)}
     end
    end
   end
  end
 end
end)
read('governors',function()
 local g=p:GetGovernors()
 out.governors.points=g:GetGovernorPoints();out.governors.spent=g:GetGovernorPointsSpent()
 for row in GameInfo.Governors() do
  if g:CanEverAppointGovernor(row.Hash) then
   local governor=g:GetGovernor(row.Hash)
   local item={type=row.GovernorType,index=row.Index,name=lookup(row.Name),appointed=governor~=nil,can_appoint=g:CanAppointGovernor(row.Hash),promotions=arr(),promotion_options=arr(),assignment_options=arr()}
   if governor then
    local assigned=governor:GetAssignedCity()
    if assigned then item.city={owner=assigned:GetOwner(),id=assigned:GetID()} end
    item.turns_on_site=governor:GetTurnsOnSite()
    item.turns_to_establish=governor:GetTurnsToEstablish()
    for promotion in GameInfo.GovernorPromotions() do
     if governor:HasPromotion(promotion.Hash) then item.promotions[#item.promotions+1]=promotion.GovernorPromotionType end
     if g:CanEarnPromotion(row.Hash,promotion.Hash) then
      item.promotion_options[#item.promotion_options+1]={type=promotion.GovernorPromotionType,index=promotion.Index,name=lookup(promotion.Name),description=lookup(promotion.Description)}
     end
    end
    local function add_assignment(city,scope)
     if city and g:CanAssignGovernor(row.Hash,city,true) then
      item.assignment_options[#item.assignment_options+1]={owner=city:GetOwner(),id=city:GetID(),name=lookup(city:GetName()),scope=scope}
     end
    end
    for _,city in p:GetCities():Members() do add_assignment(city,'own') end
    if governor.IsGovernCityState and governor:IsGovernCityState() then
     for _,minor in ipairs(PlayerManager.GetAliveMinors()) do
      if p:GetDiplomacy():HasMet(minor:GetID()) and minor:GetInfluence():CanReceiveInfluence() then
       for _,city in minor:GetCities():Members() do add_assignment(city,'city_state') end
      end
     end
    end
    if governor.CanAssignToMajorCiv and governor:CanAssignToMajorCiv() then
     for _,major in ipairs(PlayerManager.GetAliveMajors()) do
      if major:GetID()~=pid and p:GetDiplomacy():HasMet(major:GetID()) then
       add_assignment(major:GetCities():GetCapitalCity(),'foreign_capital')
      end
     end
    end
   end
   out.governors.types[#out.governors.types+1]=item
  end
 end
end)
out.envoys_available=read('envoys',function()return p:GetInfluence():GetTokensToGive()end)
read('great_people',function()
 local great=Game.GetGreatPeople()
 local dip=p:GetDiplomacy()
 for _,entry in ipairs(great:GetTimeline()) do
  local row=GameInfo.GreatPersonIndividuals[entry.Individual]
  if row and (entry.Claimant==nil or entry.Claimant==pid) then
   local clsRow=GameInfo.GreatPersonClasses and GameInfo.GreatPersonClasses[entry.Class] or nil
   local myGpp=p:GetGreatPeoplePoints()
   local rivalsGp=arr()
   for oid=0,61 do
    local other=Players[oid]
    if oid~=pid and other and other:IsAlive() and other:IsMajor() and dip:HasMet(oid) then
     local ogpp=other:GetGreatPeoplePoints()
     local otot=ogpp:GetPointsTotal(entry.Class) or 0
     local oppt=ogpp:GetPointsPerTurn(entry.Class) or 0
     if otot>0 or oppt>0 then
      rivalsGp[#rivalsGp+1]={id=oid,points=otot,per_turn=oppt}
     end
    end
   end
   local item={id=entry.Individual,name=lookup(row.Name),class=entry.Class,
      class_type=clsRow and clsRow.GreatPersonClassType or nil,
      class_name=clsRow and clsRow.Name and lookup(clsRow.Name) or nil,
      action=entry.ActionEffectText,passive=entry.PassiveEffectText,cost=entry.Cost,
      reserved_for_player=entry.Claimant==pid,
      points=myGpp:GetPointsTotal(entry.Class),
      points_per_turn=myGpp:GetPointsPerTurn(entry.Class),
      rivals=#rivalsGp>0 and rivalsGp or nil,
      can_recruit=great:CanRecruitPerson(pid,entry.Individual),can_reject=great:CanRejectPerson(pid,entry.Individual),
      patronage=arr()}
   if item.can_reject then item.reject_cost=great:GetRejectCost(pid,entry.Individual) end
   for _,yield in ipairs({'YIELD_GOLD','YIELD_FAITH'}) do
    local index=GameInfo.Yields[yield].Index
    if great:CanPatronizePerson(pid,entry.Individual,index) then
     item.patronage[#item.patronage+1]={yield_type=yield,cost=great:GetPatronizeCost(pid,entry.Individual,index)}
    end
   end
   out.great_people.available[#out.great_people.available+1]=item
  end
 end
 for _,entry in ipairs(great:GetPastTimeline()) do
  if entry.Claimant==pid then out.great_people.recruited[#out.great_people.recruited+1]=entry.Individual end
 end
end)
for id=0,61 do
 local other=Players[id]
 if other and other:IsAlive() and other:IsMinor() and p:GetDiplomacy():HasMet(id) then
  local influence=other:GetInfluence()
  local diplomacy=p:GetDiplomacy()
  local suzerain=influence:GetSuzerain()
  local levyCounter=influence:GetLevyTurnCounter()
  local quest=read('city_state.quest',function()
   local qm=Game.GetQuestsManager()
   for q in GameInfo.Quests() do
    if qm:HasActiveQuestFromPlayer(pid,id,q.Index) then
     local qname=qm.GetActiveQuestName and qm:GetActiveQuestName(pid,id,q.Index) or nil
     if not qname or qname=='' then qname=q.Name and lookup(q.Name) or q.QuestType end
     return {type=q.QuestType,name=tostring(qname)}
    end
   end
   return nil
  end)
  local cm=psMeta.csMeta[id]
  if not cm then
   local csCat=read('city_state.category',function()
    local leader=PlayerConfigurations[id]:GetLeaderTypeName()
    local li=leader and GameInfo.Leaders[leader]
    local inh=li and li.InheritFrom or leader
    if type(inh)=='string' and inh:find('LEADER_MINOR_CIV_')==1 then
     return inh:sub(18)
    end
    return nil
   end)
   local suzBonus=read('city_state.suzerain_bonus',function()
    local leader=PlayerConfigurations[id]:GetLeaderTypeName()
    if not leader then return nil end
    local parts={}
    for lt in GameInfo.LeaderTraits() do
     if lt.LeaderType==leader then
      local tr=GameInfo.Traits[lt.TraitType]
      if tr and tr.Description and tr.Description~='' then parts[#parts+1]=lookup(tr.Description) end
     end
    end
    return #parts>0 and table.concat(parts,' ') or nil
   end)
   cm={
    cat=csCat,bonus=suzBonus,
    name=read('city_state.name',function()return lookup(PlayerConfigurations[id]:GetCivilizationShortDescription())end),
    civ=read('city_state.civ',function()return PlayerConfigurations[id]:GetCivilizationTypeName()end),
   }
   psMeta.csMeta[id]=cm
  end
  out.city_states[#out.city_states+1]={id=id,
   name=cm.name,
   civilization=cm.civ,
   category=cm.cat,suzerain_bonus=cm.bonus,
   envoys=influence:GetTokensReceived(pid),
   most_envoys=read('city_state.most_envoys',function()return influence:GetMostTokensReceived()end),
   second_most_envoys=read('city_state.second_most_envoys',function()
    local top1,top2=0,0
    for _,mid in ipairs(PlayerManager.GetAliveMajorIDs()) do
     local tok=influence:GetTokensReceived(mid) or 0
     if tok>=top1 then top2=top1;top1=tok
     elseif tok>top2 then top2=tok end
    end
    return top2
   end),
   can_give_envoy=p:GetInfluence():CanGiveTokensToPlayer(id),
   can_levy=p:GetInfluence():CanLevyMilitary(id),levy_cost=p:GetInfluence():GetLevyMilitaryCost(id),
   suzerain=suzerain,levy_counter=levyCounter,
   can_return_levied=suzerain==pid and levyCounter>=0,
   at_war=diplomacy:IsAtWarWith(id),can_make_peace=diplomacy:CanMakePeaceWith(id),
   can_declare_war=read('city_state.can_declare_war',function()return diplomacy:CanDeclareWarOn(id)end),
   active_quest=quest}
 end
end
-- Escaping spy route choice (EspionageEscape.lua).
-- Guarded by NotificationManager.FindType: GetNextEscapingSpyID() dereferences null in C++ when no spy is escaping.
read('escaping_spy',function()
 if not p:IsTurnActive() then return end
 if not (NotificationManager and NotificationTypes and NotificationTypes.SPY_CHOOSE_ESCAPE_ROUTE) then return end
 if NotificationManager.FindType(NotificationTypes.SPY_CHOOSE_ESCAPE_ROUTE,pid)==nil then return end
 local d=p:GetDiplomacy()
 local spyId=d and type(d.GetNextEscapingSpyID)=='function' and d:GetNextEscapingSpyID()
 if type(spyId)=='number' and spyId>=0 then
  local spyUnit=p:GetUnits():FindID(spyId)
  if spyUnit then
   local city=Cities.GetPlotPurchaseCity(spyUnit:GetX(),spyUnit:GetY())
   local routes=arr()
   for _,dType in ipairs({'DISTRICT_AERODROME','DISTRICT_HARBOR','DISTRICT_COMMERCIAL_HUB','DISTRICT_CITY_CENTER'}) do
    local row=GameInfo.Districts[dType]
    if row and (dType=='DISTRICT_CITY_CENTER' or (city and city:GetDistricts():HasDistrict(row.Index,true,true))) then
     local ep={[PlayerOperations.PARAM_DISTRICT_TYPE]=row.Index}
     local okE,canE=pcall(UI.CanStartPlayerOperation,pid,PlayerOperations.SET_ESCAPE_ROUTE,ep,true)
     if okE and canE==true then routes[#routes+1]={district=dType,turns=row.TravelTime} end
    end
   end
   if #routes>0 then
    out.escaping_spy={unit_id=spyId,name=lookup(spyUnit:GetName()),
     city=city and lookup(city:GetName()) or nil,routes=routes}
   end
  end
 end
end)
-- Archaeologist artifact owner choice (ChooseArtifact.lua).
read('artifact_choice',function()
 if not p:IsTurnActive() then return end
 if not (NotificationManager and NotificationTypes and NotificationTypes.CHOOSE_ARTIFACT_PLAYER) then return end
 if NotificationManager.FindType(NotificationTypes.CHOOSE_ARTIFACT_PLAYER,pid)==nil then return end
 local unitsObj=p:GetUnits()
 local arch=unitsObj and type(unitsObj.GetNextExtractingArchaeologist)=='function' and unitsObj:GetNextExtractingArchaeologist()
 if arch then
  local idx=arch:GetArchaeology():GetArtifactIndex()
  local obj=Game.GetArtifactByIndex(idx)
  if obj then
   local choices=arr()
   local seen={}
   for _,candId in ipairs({obj.ActingPlayerID,obj.TargetPlayerID}) do
    if type(candId)=='number' and candId>=0 and not seen[candId] then
     seen[candId]=true
     local ap={[PlayerOperations.PARAM_PLAYER_ONE]=candId}
     local okA,canA=pcall(UI.CanStartPlayerOperation,pid,PlayerOperations.CHOOSE_ARTIFACT_PLAYER,ap,true)
     if okA and canA==true then
      choices[#choices+1]={player_id=candId,
       name=read('artifact.player',function()return lookup(PlayerConfigurations[candId]:GetPlayerName())end)}
     end
    end
   end
   if #choices>0 then
    out.artifact_choice={unit_id=arch:GetID(),artifact_type=obj.Type,era=obj.ActingPlayerEra,choices=choices}
   end
  end
 end
end)
-- WMD inventory (only emitted when nonzero).
read('wmds',function()
 local wmdMgr=p:GetWMDs()
 if wmdMgr then
  local list=arr()
  for row in GameInfo.WMDs() do
   local cnt=wmdMgr:GetWeaponCount(row.Index)
   if cnt and cnt>0 then list[#list+1]={type=row.WeaponType,count=cnt} end
  end
  if #list>0 then out.wmds=list end
 end
end)
out.great_person_districts=PSC.gpDist
read('eras',function()
 -- Era dedications, as the normal DedicationPopup reads them. No ranking.
 local e=Game.GetEras()
 local okHeroic,heroic=pcall(function()return e:HasHeroicGoldenAge(pid)end)
 local age=(okHeroic and heroic) and 'heroic' or (e:HasGoldenAge(pid) and 'golden' or (e:HasDarkAge(pid) and 'dark' or 'normal'))
 local row=GameInfo.Eras[e:GetCurrentEra()]
 out.eras={era=row and row.EraType,age=age,allowed=e:GetPlayerNumAllowedCommemorations(pid),active=arr(),choices=arr()}
 for _,c in ipairs(e:GetPlayerActiveCommemorations(pid) or {}) do
  local info=GameInfo.CommemorationTypes[c]
  if info then out.eras.active[#out.eras.active+1]=info.CommemorationType end
 end
 for _,c in ipairs(e:GetPlayerCommemorateChoices(pid) or {}) do
  local info=GameInfo.CommemorationTypes[c]
  if info then
   local bonus=(age=='dark' and info.DarkAgeBonusDescription) or ((age=='golden' or age=='heroic') and info.GoldenAgeBonusDescription) or info.NormalAgeBonusDescription
   out.eras.choices[#out.eras.choices+1]={type=info.CommemorationType,name=info.Name and lookup(info.Name) or nil,
     category=info.CategoryDescription and lookup(info.CategoryDescription),bonus=bonus and lookup(bonus)}
  end
 end
end)
-- Standing, rivals and era score (InGame context; facts only).
local function standing(id)
 local o=Players[id]
 local s={id=id}
 s.score=read('standing.score',function()return o:GetScore()end)
 s.military_strength=read('standing.military',function()return o:GetStats():GetMilitaryStrengthWithoutTreasury()end)
 s.science=read('standing.science',function()return o:GetTechs():GetScienceYield()end)
 s.culture=read('standing.culture',function()return o:GetCulture():GetCultureYield()end)
 s.gold=read('standing.gold',function()return math.floor(o:GetTreasury():GetGoldBalance())end)
 s.faith=read('standing.faith',function()return o:GetReligion():GetFaithBalance()end)
 s.techs_researched=read('standing.techs',function()return o:GetStats():GetNumTechsResearched()end)
 s.diplomatic_favor=read('standing.favor',function()return o:GetFavor()end)
 s.diplomatic_victory_points=read('standing.diplomatic_vp',function()return o:GetStats():GetDiplomaticVictoryPoints()end)
 s.science_victory_points=read('standing.science_vp',function()return o:GetStats():GetScienceVictoryPoints()end)
 s.science_victory_points_needed=read('standing.science_vp_needed',function()return o:GetStats():GetScienceVictoryPointsTotalNeeded()end)
 s.foreign_tourists=read('standing.tourists',function()return o:GetCulture():GetTouristsTo()end)
 s.domestic_tourists=read('standing.staycationers',function()return o:GetCulture():GetStaycationers()end)
 s.tourism=read('standing.tourism',function()return o:GetStats():GetTourism()end)
 s.religion_founded=read('standing.religion',function()
  local r=o:GetReligion():GetReligionTypeCreated()
  local row=r and r>=0 and GameInfo.Religions[r]
  return row and row.ReligionType or false
 end)
 s.religion_cities=read('standing.religion_cities',function()return o:GetStats():GetNumCitiesFollowingReligion()end)
 s.majority_religion=read('standing.majority_religion',function()
  local r=o:GetReligion():GetReligionInMajorityOfCities()
  local row=r and r>=0 and GameInfo.Religions[r]
  return row and row.ReligionType or false
 end)
 s.age=read('standing.age',function()
  local e=Game.GetEras()
  local okHeroic,heroic=pcall(function()return e:HasHeroicGoldenAge(id)end)
  return (okHeroic and heroic) and 'heroic' or (e:HasGoldenAge(id) and 'golden' or (e:HasDarkAge(id) and 'dark' or 'normal'))
 end)
 return s
end
local function playerTraits(id)
 if psMeta.traits[id] then return psMeta.traits[id] end
 local list=arr()
 local cfg=PlayerConfigurations[id]
 if not cfg then return list end
 local civ,ldr=cfg:GetCivilizationTypeName(),cfg:GetLeaderTypeName()
 local traitSet={}
 local traitOrder={}
 local function addTrait(tt)
  if type(tt)=='string' and tt~='' and not traitSet[tt] then
   traitSet[tt]=true
   traitOrder[#traitOrder+1]=tt
  end
 end
 for ct in GameInfo.CivilizationTraits() do
  if ct.CivilizationType==civ then addTrait(ct.TraitType) end
 end
 for lt in GameInfo.LeaderTraits() do
  if lt.LeaderType==ldr then addTrait(lt.TraitType) end
 end
 for _,tt in ipairs(traitOrder) do
  local tr=GameInfo.Traits[tt]
  if tr and tr.Name and tr.Description and tr.Description~='' then
   list[#list+1]={name=lookup(tr.Name),description=lookup(tr.Description)}
  end
 end
 -- Also capture unique Units/Districts/Buildings/Improvements whose descriptions live in their own tables
 -- (their GameInfo.Traits rows normally have empty Description, e.g. BUILDING_MARAE, UNIT_MAORI_TOA).
 local seenUniq={}
 local function collectUnique(tbl,kind,typeCol)
  if not tbl then return end
  for row in tbl() do
   local tt=row.TraitType
   if tt and traitSet[tt] then
    local code=row[typeCol]
    if code and not seenUniq[kind..':'..code] then
     seenUniq[kind..':'..code]=true
     local nm=row.Name and lookup(row.Name) or ''
     local ds=row.Description and lookup(row.Description) or ''
     if nm~='' or ds~='' then
      list[#list+1]={kind=kind,type=code,name=nm,description=ds}
     end
    end
   end
  end
 end
 pcall(collectUnique,GameInfo.Units,'UNIT','UnitType')
 pcall(collectUnique,GameInfo.Districts,'DISTRICT','DistrictType')
 pcall(collectUnique,GameInfo.Buildings,'BUILDING','BuildingType')
 pcall(collectUnique,GameInfo.Improvements,'IMPROVEMENT','ImprovementType')
 psMeta.traits[id]=list
 return list
end
local function localizedCivLeader(id)
 if psMeta.names[id] then return psMeta.names[id][1],psMeta.names[id][2] end
 local cfg=PlayerConfigurations[id]
 if not cfg then return nil,nil end
 local cn=cfg.GetCivilizationShortDescription and lookup(cfg:GetCivilizationShortDescription()) or ''
 if cn=='' then
  local ct=cfg:GetCivilizationTypeName()
  local crow=ct and GameInfo.Civilizations and GameInfo.Civilizations[ct]
  cn=crow and crow.Name and lookup(crow.Name) or ''
 end
 local ln=cfg.GetLeaderName and lookup(cfg:GetLeaderName()) or ''
 if ln=='' then
  local lt=cfg:GetLeaderTypeName()
  local lrow=lt and GameInfo.Leaders and GameInfo.Leaders[lt]
  ln=lrow and lrow.Name and lookup(lrow.Name) or ''
 end
 local cVal,lVal=(cn~='' and cn or nil),(ln~='' and ln or nil)
 psMeta.names[id]={cVal,lVal}
 return cVal,lVal
end
out.traits=read('traits',function()return playerTraits(pid)end)
read('self_names',function()
 local cn,ln=localizedCivLeader(pid)
 if cn then out.civ_name=cn end
 if ln then out.leader_name=ln end
end)
read('standing',function()
 out.standing=standing(pid)
 out.standing.category_scores=arr()
 for row in GameInfo.ScoringCategories() do
  if row.Multiplier and row.Multiplier>0 then
   out.standing.category_scores[#out.standing.category_scores+1]={category=row.CategoryType,name=lookup(row.Name),score=p:GetCategoryScore(row.Index)}
  end
 end
end)
read('rivals',function()
 out.rivals=arr()
 local diplomacy=p:GetDiplomacy()
 local turn=Game.GetCurrentGameTurn()
 for id=0,62 do
  local o=Players[id]
  if id~=pid and o and o:IsAlive() and o:IsMajor() and diplomacy:HasMet(id) then
   local rcfg=PlayerConfigurations[id]
   local rcn,rln=localizedCivLeader(id)
   local r={id=id,civilization=rcfg:GetCivilizationTypeName(),leader=rcfg:GetLeaderTypeName(),
     civ_name=rcn,leader_name=rln,
     standing=standing(id),traits=read('rival.traits',function()return playerTraits(id)end)}
   r.their_state_toward_us=read('rival.state',function()
    local row=GameInfo.DiplomaticStates[o:GetDiplomaticAI():GetDiplomaticStateIndex(pid)]
    return row and row.StateType
   end)
   r.their_reasons=read('rival.reasons',function()
    local reasons=arr()
    for _,tip in ipairs(o:GetDiplomaticAI():GetDiplomaticModifiers(pid) or {}) do
     if tip.Score~=0 then reasons[#reasons+1]={score=tip.Score,text=lookup(tip.Text)} end
    end
    table.sort(reasons,function(a,b)return a.score>b.score end)
    return reasons
   end)
   r.our_access_level=read('rival.access',function()return diplomacy:GetVisibilityOn(id)end)
   read('rival.agendas',function()
    r.visible_agendas=arr();r.hidden_agendas=0
    for _,entry in ipairs(o:GetAgendasAndVisibilities() or {}) do
     local row=GameInfo.Agendas[entry.Agenda]
     if entry.Visibility<=(r.our_access_level or 0) and row then
      r.visible_agendas[#r.visible_agendas+1]={type=row.AgendaType,name=lookup(row.Name),description=lookup(row.Description)}
     else r.hidden_agendas=r.hidden_agendas+1 end
    end
   end)
   -- Positive: grievances this civilization holds against them; negative: theirs against this civilization.
   r.grievances=read('rival.grievances',function()return diplomacy:GetGrievancesAgainst(id)end)
   r.grievances_per_turn=read('rival.grievances_per_turn',function()return Game.GetGameDiplomacy():GetGrievanceChangePerTurn(id,pid)end)
   r.alliance=read('rival.alliance',function()
    local kind=diplomacy:GetAllianceType(id)
    local row=kind and kind>=0 and GameInfo.Alliances[kind]
    return row and {type=row.AllianceType,level=diplomacy:GetAllianceLevel(id)} or false
   end)
   r.denounced_turn=read('rival.denounced_turn',function()local t=diplomacy:GetDenounceTurn(id);return (type(t)=='number' and t>=0) and t or false end)
   r.denounced_by_turn=read('rival.denounced_by_turn',function()local t=o:GetDiplomacy():GetDenounceTurn(pid);return (type(t)=='number' and t>=0) and t or false end)
   r.has_open_borders_from_us=read('rival.ob_from_us',function()return o:GetDiplomacy():HasOpenBordersFrom(pid)end)
   r.has_open_borders_to_us=read('rival.ob_to_us',function()return diplomacy:HasOpenBordersFrom(id)end)
   r.our_tourists_from_them=read('rival.tourists_from',function()return p:GetCulture():GetTouristsFrom(id)end)
   r.their_tourists_from_us=read('rival.tourists_to',function()return o:GetCulture():GetTouristsFrom(pid)end)
   r.recent_gossip=read('rival.gossip',function()
    local list=arr()
    for _,entry in ipairs(Game.GetGossipManager():GetRecentVisibleGossipStrings(turn-10,pid,id) or {}) do
     if #list<10 and type(entry[1])=='string' then list[#list+1]=entry[1] end
    end
    return list
   end)
   r.relations=read('rival.relations',function()
    local rels,od,oai=arr(),o:GetDiplomacy(),o:GetDiplomaticAI()
    if not od then return rels end
    for j=0,62 do
     local q=Players[j]
     if j~=pid and j~=id and q and q:IsAlive() and q:IsMajor() and diplomacy:HasMet(j) and od:HasMet(j) then
      local si=oai and oai:GetDiplomaticStateIndex(j)
      local st=si and GameInfo.DiplomaticStates[si] and GameInfo.DiplomaticStates[si].StateType or nil
      local ak=od.GetAllianceType and od:GetAllianceType(j) or -1
      local ar=ak and ak>=0 and GameInfo.Alliances[ak]
      local d1=od.GetDenounceTurn and od:GetDenounceTurn(j) or -1
      local qd=q:GetDiplomacy()
      local d2=(qd and qd.GetDenounceTurn) and qd:GetDenounceTurn(id) or -1
      rels[#rels+1]={id=j,
       at_war=(od:IsAtWarWith(j)==true) or (st=='DIPLO_STATE_WAR'),
       declared_friend=(st=='DIPLO_STATE_DECLARED_FRIEND') or (st=='DIPLO_STATE_ALLIED') or (od.HasDeclaredFriendship and od:HasDeclaredFriendship(j)==true) or false,
       alliance=(ar and ar.AllianceType) or (st=='DIPLO_STATE_ALLIED' and 'ALLIED') or false,
       denounced=(st=='DIPLO_STATE_DENOUNCED') or (type(d1)=='number' and d1>=0) or (type(d2)=='number' and d2>=0)}
     end
    end
    return rels
   end)
   out.rivals[#out.rivals+1]=r
  end
 end
end)
read('world_rankings',function()
 local dip,metRows,unmetRows,majRel,majRows,sciP=p:GetDiplomacy(),{},{},{},{},{}
 local spRow=GameInfo.Districts['DISTRICT_SPACEPORT']
 local spIdx=spRow and spRow.Index or -1
 for _,pt in ipairs({'PROJECT_LAUNCH_EARTH_SATELLITE','PROJECT_LAUNCH_MOON_LANDING','PROJECT_LAUNCH_MARS_BASE','PROJECT_LAUNCH_EXOPLANET_EXPEDITION'}) do
  local pr=GameInfo.Projects[pt]
  if pr then sciP[#sciP+1]=pr.Index end
 end
 for id=0,62 do
  local o=Players[id]
  if o and o:IsAlive() and o:IsMajor() then
   local rel=o.GetReligion and o:GetReligion() or nil
   local mr=rel and rel.GetReligionInMajorityOfCities and rel:GetReligionInMajorityOfCities() or -1
   if type(mr)=='number' and mr>=0 then majRel[mr]=(majRel[mr] or 0)+1 end
   majRows[#majRows+1]={id,o,rel}
  end
 end
 for _,e in ipairs(majRows) do
  local id,o,rel=e[1],e[2],e[3]
  local st,cu,co,ds,caps,sp,scSt=o:GetStats(),o:GetCulture(),o:GetCities(),o.GetDistricts and o:GetDistricts() or nil,0,0,0
  if co then for _,c in co:Members() do
   if c and c.IsOriginalCapital and c:IsOriginalCapital() then
    local op=Players[c.GetOriginalOwner and c:GetOriginalOwner() or -1]
    if op and op:IsMajor() then caps=caps+1 end
   end
  end end
  if spIdx>=0 and ds then for _,d in ds:Members() do if d and d.IsComplete and d:IsComplete() and d:GetType()==spIdx then sp=sp+1 end end end
  if st and st.GetNumProjectsAdvanced then for _,pi in ipairs(sciP) do if (st:GetNumProjectsAdvanced(pi) or 0)>0 then scSt=scSt+1 end end end
  local fr=rel and rel.GetReligionTypeCreated and rel:GetReligionTypeCreated() or -1
  local row={score=o.GetScore and o:GetScore() or 0,
   techs=st and st.GetNumTechsResearched and st:GetNumTechsResearched() or 0,
   science_vp=st and st.GetScienceVictoryPoints and st:GetScienceVictoryPoints() or 0,
   science_stage=scSt,spaceports=sp,
   tourism=st and st.GetTourism and st:GetTourism() or 0,
   culture=cu and cu.GetCultureYield and (math.floor((cu:GetCultureYield() or 0)*10+0.5)/10) or 0,
   domestic_tourists=cu and cu.GetStaycationers and cu:GetStaycationers() or 0,
   foreign_tourists=cu and cu.GetTouristsTo and cu:GetTouristsTo() or 0,
   capitals_controlled=caps,
   religion_cities=st and st.GetNumCitiesFollowingReligion and st:GetNumCitiesFollowingReligion() or 0,
   religion_converted=(type(fr)=='number' and fr>=0) and (majRel[fr] or 0) or 0,
   diplomatic_vp=st and st.GetDiplomaticVictoryPoints and st:GetDiplomaticVictoryPoints() or 0}
  if id==pid or (dip and dip:HasMet(id)) then
   local cfg=PlayerConfigurations[id]
   row.id=id;row.civilization=cfg and cfg:GetCivilizationTypeName() or nil
   metRows[#metRows+1]=row
  else unmetRows[#unmetRows+1]=row end
 end
 table.sort(unmetRows,function(a,b)return a.score~=b.score and a.score>b.score or (a.techs~=b.techs and a.techs>b.techs or a.culture>b.culture)end)
 local list=arr()
 for _,r in ipairs(metRows) do list[#list+1]=r end
 for idx,r in ipairs(unmetRows) do r.label='unmet_'..tostring(idx);list[#list+1]=r end
 out.world_rankings=list
end)
if out.eras then
 read('eras.score',function()
  local e=Game.GetEras()
  out.eras.score=e:GetPlayerCurrentScore(pid)
  out.eras.dark_age_threshold=e:GetPlayerDarkAgeThreshold(pid)
  out.eras.golden_age_threshold=e:GetPlayerGoldenAgeThreshold(pid)
  out.eras.next_era_countdown=e:GetNextEraCountdown()
  out.eras.score_sources=arr()
  for _,entry in ipairs(e:GetPlayerCurrentEraScoreBreakdown(pid) or {}) do
   local source,value=next(entry)
   if source~=nil then out.eras.score_sources[#out.eras.score_sources+1]={source=lookup(source),score=value} end
  end
  local moments=Game.GetHistoryManager():GetAllMomentsData(pid,1) or {}
  out.eras.recent_moments=arr()
  for i=math.max(1,#moments-7),#moments do
   local m=moments[i]
   out.eras.recent_moments[#out.eras.recent_moments+1]={turn=m.Turn,era_score=m.EraScore,description=lookup(m.InstanceDescription)}
  end
 end)
end
-- Global climate change & sea level status (Gathering Storm ClimateScreen.lua).
read('climate',function()
 if GameClimate then
  local co2Total=GameClimate.GetTotalCO2Footprint()
  local temp=GameClimate.GetTemperatureChange()
  local lvl=GameClimate.GetClimateChangeLevel and GameClimate.GetClimateChangeLevel() or 0
  local flooded=GameClimate.GetTilesFlooded()
  local submerged=GameClimate.GetTilesSubmerged()
  if (co2Total or 0)>0 or (temp or 0)>0 or (lvl or 0)>0 or (flooded or 0)>0 or (submerged or 0)>0 then
   out.climate={
    co2_total=co2Total,
    co2_player=GameClimate.GetPlayerCO2Footprint(pid,false),
    temp_change=temp,
    level=lvl,
    tiles_flooded=flooded,
    tiles_submerged=submerged,
   }
  end
 end
end)
-- Active World Congress Emergencies & Scored Competitions (Gathering Storm).
read('emergencies',function()
 local em=Game.GetEmergencyManager and Game.GetEmergencyManager() or nil
 if not em or not em.GetEmergencyInfoTable then return end
 local tbl=em:GetEmergencyInfoTable(pid) or {}
 local list=arr()
 for _,c in ipairs(tbl) do
  if type(c)=='table' and (c.TurnsLeft==nil or c.TurnsLeft>=0) then
   local def=c.EmergencyType and GameInfo.EmergencyAlliances and GameInfo.EmergencyAlliances[c.EmergencyType] or nil
   local etype=def and def.EmergencyType or tostring(c.EmergencyType or '')
   local meta=etype~='' and GameInfo.Emergencies_XP2 and GameInfo.Emergencies_XP2[etype] or nil
   local row={
    type=etype,
    name=c.NameText and lookup(c.NameText) or etype,
    target=c.TargetID,
    has_begun=c.HasBegun==true,
    turns_left=c.TurnsLeft,
    hostile=meta and meta.Hostile==true or false,
    no_target=meta and meta.NoTarget==true or false,
    goal=c.ShortGoalDescription and lookup(c.ShortGoalDescription) or nil,
   }
   list[#list+1]=row
  end
 end
 if #list>0 then out.active_emergencies=list end
end)
-- Barbarian Clans Mode (when enabled): legal HIRE / BRIBE / RANSOM / INCITE operations on revealed camps.
-- Skip 5,000-plot scan on fast_wave / offturn_spec (handled on full_w1).
read('barbarian_clans',function()
 if snapMode~='full_w1' then return end
 if not (p:IsTurnActive() and Game.GetBarbarianManager and PlayerOperations and PlayerOperations.HIRE_CLAN) then return end
 local bm=Game.GetBarbarianManager()
 if not bm or not bm.GetTribeIndexAtLocation then return end
 local campRow=GameInfo.Improvements and GameInfo.Improvements['IMPROVEMENT_BARBARIAN_CAMP'] or nil
 if not campRow then return end
 local vis=PlayersVisibility[pid]
 local clans=arr()
 local nPlots=Map.GetPlotCount()
 local function fmtRes(res)
  if type(res)~='table' or not PlayerOperationResults then return nil end
  local arrTxt=res[PlayerOperationResults.ADDITIONAL_DESCRIPTION]
  if type(arrTxt)~='table' then return nil end
  local parts={}
  for _,v in ipairs(arrTxt) do parts[#parts+1]=lookup(v) end
  return #parts>0 and table.concat(parts,' ') or nil
 end
 for idx=0,nPlots-1 do
  if not vis or vis:IsRevealed(idx) then
   local pl=Map.GetPlotByIndex(idx)
   if pl and pl:GetImprovementType()==campRow.Index then
    local x,y=pl:GetX(),pl:GetY()
    local ti=bm:GetTribeIndexAtLocation(x,y)
    if type(ti)=='number' and ti>=0 then
     local nt=bm.GetTribeNameType and bm:GetTribeNameType(ti) or nil
     local nRow=nt and GameInfo.BarbarianTribeNames and GameInfo.BarbarianTribeNames[nt] or nil
     local tname=nRow and lookup(nRow.TribeDisplayName) or ('Clan#'..tostring(ti))
     local convCur=bm.GetTribeConversionPoints and bm:GetTribeConversionPoints(ti) or nil
     local convReq=bm.GetTribeConversionPointsRequired and bm:GetTribeConversionPointsRequired(ti) or nil
     local baseP={[PlayerOperations.PARAM_PLOT_ONE]=idx}
     local ops=arr()
     for _,opName in ipairs({'HIRE_CLAN','RANSOM_CLAN','BRIBE_CLAN'}) do
      local opHash=PlayerOperations[opName]
      if opHash then
       local okC,canC,resC=pcall(UI.CanStartPlayerOperation,pid,opHash,baseP,false)
       if okC and canC==true then
        ops[#ops+1]={operation=opName,plot_index=idx,x=x,y=y,desc=fmtRes(resC)}
       end
      end
     end
     if PlayerOperations.INCITE_CLAN and bm.GetTribeInciteTargets then
      local okI,canI=pcall(UI.CanStartPlayerOperation,pid,PlayerOperations.INCITE_CLAN,baseP,false)
      if okI and canI==true then
       local tgts=bm:GetTribeInciteTargets(ti,pid) or {}
       local gold=p:GetTreasury():GetGoldBalance()
       for _,tp in ipairs(tgts) do
        local okCost,icost=pcall(bm.GetTribeInciteCost,bm,ti,pid,tp)
        if okCost and type(icost)=='number' and icost<=gold then
         local ip={[PlayerOperations.PARAM_PLOT_ONE]=idx,[PlayerOperations.PARAM_OTHER_PLAYER]=tp}
         local okIT,canIT=pcall(UI.CanStartPlayerOperation,pid,PlayerOperations.INCITE_CLAN,ip,false)
         if okIT and canIT==true then
          ops[#ops+1]={operation='INCITE_CLAN',plot_index=idx,x=x,y=y,target_player=tp,cost=icost}
         end
        end
       end
      end
     end
     if #ops>0 then
      clans[#clans+1]={index=ti,name=tname,x=x,y=y,plot_index=idx,conv=convCur,conv_req=convReq,actions=ops}
     end
    end
   end
  end
 end
 if #clans>0 then out.barbarian_clans=clans end
end)
print('CIVAI_JSON|'..CivAIEncode(out))
out=nil
