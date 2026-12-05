-- The nonhuman player's stock spy chooser, assignment state, and mission history.
local pid=CIVAI_PLAYER
local player=assert(Players[pid])
local visibility=PlayersVisibility[pid]
local diplomacy=player:GetDiplomacy()
local arr=CivAIArray
local function L(s) return type(s)=='string' and s~='' and Locale.Lookup(s) or '' end
local out={units=arr(),off_map=arr(),recent_missions=arr(),warnings=arr()}
local function observe(label,read)
  local ok,value=pcall(read)
  if ok then return value end
  out.warnings[#out.warnings+1]=label..': '..tostring(value)
end
local function cityAt(plot)
  return plot and (Cities.GetCityInPlot(plot:GetX(),plot:GetY()) or Cities.GetPlotPurchaseCity(plot))
end
local function cityIdentity(c)
  return c and {owner=c:GetOwner(),id=c:GetID(),x=c:GetX(),y=c:GetY(),name=L(c:GetName())} or nil
end
local function targets(spy, operation, plot, cityPlot)
  local params={[UnitOperationTypes.PARAM_X]=plot:GetX(),[UnitOperationTypes.PARAM_Y]=plot:GetY()}
  local ok,can=pcall(UnitManager.CanStartOperation,spy,operation,cityPlot,params,true)
  return ok and can==true
end
local function destinationChoices(spy, options)
  for _,opponent in ipairs(Game.GetPlayers()) do
    local owner=opponent:GetID()
    if opponent:IsAlive() and not opponent:IsFreeCities() and (owner==pid or diplomacy:HasMet(owner)) and
       (owner==pid or player:GetTeam()==-1 or opponent:GetTeam()==-1 or opponent:GetTeam()~=player:GetTeam()) then
      local index=opponent:GetDiplomaticAI():GetDiplomaticStateIndex(pid)
      local relation=GameInfo.DiplomaticStates[index]
      if owner==pid or (relation and relation.StateType~='DIPLO_STATE_ALLIED') then
        for _,city in opponent:GetCities():Members() do
          local x,y=city:GetX(),city:GetY()
          if visibility:IsRevealed(x,y) then
            local plot=Map.GetPlot(x,y)
            if targets(spy,UnitOperationTypes.SPY_TRAVEL_NEW_CITY,plot,plot) then
              options[#options+1]={operation='UNITOPERATION_SPY_TRAVEL_NEW_CITY',city=cityIdentity(city),
                scope=owner==pid and 'home' or (opponent:IsMajor() and 'foreign_major' or 'city_state'),
                x=x,y=y,plot=plot:GetIndex(),travel=UnitManager.GetTravelTime(spy,city),
                establish=UnitManager.GetEstablishInCityTime(spy,city)}
            end
          end
        end
      end
    end
  end
end
local function missionChoices(spy,city,options)
  local home=city:GetOwner()==pid
  local center=Map.GetPlot(city:GetX(),city:GetY())
  for row in GameInfo.UnitOperations() do
    local counter=row.Hash==UnitOperationTypes.SPY_COUNTERSPY
    if (home and counter) or (not home and row.CategoryInUI=='OFFENSIVESPY') then
      local can,details=UnitManager.CanStartOperation(spy,row.Hash,center,false,true)
      if can then
        local plots=details and details[UnitOperationResults.PLOTS]
        if not counter and (not plots or #plots==0) then plots={center:GetIndex()} end
        for _,index in ipairs(plots or {}) do
          local plot=Map.GetPlotByIndex(index)
          if plot and targets(spy,row.Hash,plot,center) then
            local district=GameInfo.Districts[plot:GetDistrictType()]
            options[#options+1]={operation=row.OperationType,plot=index,x=plot:GetX(),y=plot:GetY(),
              city=cityIdentity(city),district=district and district.DistrictType,
              turns=UnitManager.GetTimeToComplete(row.Index,spy),
              probabilities=not counter and UnitManager.GetResultProbability(row.Index,spy,plot) or nil}
          end
        end
      end
    end
  end
end
for _,unit in player:GetUnits():Members() do
  local row=GameInfo.Units[unit:GetType()]
  if row and row.Spy then
    local reported=observe('spy.'..unit:GetID(),function()
      local x,y=unit:GetX(),unit:GetY()
      local plot=Map.GetPlot(x,y)
      local city=cityAt(plot)
      local op=GameInfo.UnitOperations[unit:GetSpyOperation()]
      local data={id=unit:GetID(),name=L(unit:GetName()),x=x,y=y,city=cityIdentity(city),
        plot=plot and plot:GetIndex(),operation=op and op.OperationType,
        end_turn=unit:GetSpyOperationEndTurn(),sources=city and diplomacy:GetSourceTurnsRemaining(city),
        destinations=arr(),missions=arr()}
      if player:IsTurnActive() and op and city then
        local okC,canC=pcall(UnitManager.CanStartCommand,unit,UnitCommandTypes.CANCEL,{},true)
        data.can_cancel=okC and canC==true
      end
      if player:IsTurnActive() and not op then
        destinationChoices(unit,data.destinations)
        if city then missionChoices(unit,city,data.missions) end
      end
      return data
    end)
    if reported then out.units[#out.units+1]=reported end
  end
end
observe('off_map_spies',function()
  for i=0,diplomacy:GetNumSpiesOffMap()-1 do
    local record=diplomacy:GetNthOffMapSpy(pid,i)
    if type(record)=='table' and record.ReturnTurn>=0 then
      local plot=Map.GetPlot(record.XLocation,record.YLocation)
      out.off_map[#out.off_map+1]={name=L(record.Name),name_index=record.NameIndex,
        x=record.XLocation,y=record.YLocation,city=cityIdentity(cityAt(plot)),
        return_turn=record.ReturnTurn,rank=record.Level}
    end
  end
end)
observe('spy_mission_history',function()
  for _,mission in pairs(diplomacy:GetRecentMissions(pid,10,0) or {}) do
    if type(mission)=='table' then
      local row=GameInfo.UnitOperations[mission.Operation]
      local entry={operation=row and row.OperationType,
        operative_name=mission.Name and Locale.Lookup(mission.Name),
        city_name=mission.CityName and Locale.Lookup(mission.CityName)}
      for key,value in pairs(mission) do
        if type(value)=='string' or type(value)=='number' or type(value)=='boolean' then entry[key]=value end
      end
      out.recent_missions[#out.recent_missions+1]=entry
    end
  end
  out.results={}
  for key,value in pairs(EspionageResultTypes) do
    if type(value)=='number' then out.results[key]=value end
  end
end)
out.capacity=observe('spy_capacity',function()return diplomacy:GetSpyCapacity()end)
return out
