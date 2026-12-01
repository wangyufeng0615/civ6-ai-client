-- Additional city command targets from the same APIs used by PlotInfo.lua.
-- CIVAI_CITY_DETAILS is merged into an existing actor-only observation.
local CIVAI_CITY_DETAILS={cities=CivAIArray(),warnings=CivAIArray()}
local p=Players[CIVAI_PLAYER]
local function targets(city,command,parameter)
 local params={};params[CityCommandTypes[parameter]]=1
 local ok,result=pcall(CityManager.GetCommandTargets,city,CityCommandTypes[command],params)
 if not ok then CIVAI_CITY_DETAILS.warnings[#CIVAI_CITY_DETAILS.warnings+1]=command..': '..tostring(result);return nil end
 return result
end
for _,city in p:GetCities():Members() do
 local item={id=city:GetID(),citizen_targets=CivAIArray(),plot_purchase_options=CivAIArray(),tile_swap_options=CivAIArray()}
 local result=targets(city,'MANAGE','PARAM_MANAGE_CITIZEN')
 if result and result[CityCommandResults.PLOTS] then
  for position,index in pairs(result[CityCommandResults.PLOTS]) do
   local plot=Map.GetPlotByIndex(index)
   local entry={index=index,x=plot:GetX(),y=plot:GetY(),citizens=result[CityCommandResults.CITIZENS][position],capacity=result[CityCommandResults.MAX_CITIZENS][position],locked=result[CityCommandResults.LOCKED_CITIZENS][position],yields={}}
   for yield in GameInfo.Yields() do entry.yields[yield.YieldType]=plot:GetYield(yield.Index) end
   item.citizen_targets[#item.citizen_targets+1]=entry
  end
 end
 result=targets(city,'PURCHASE','PARAM_PLOT_PURCHASE')
 if result and result[CityCommandResults.PLOTS] then
  for _,index in pairs(result[CityCommandResults.PLOTS]) do
   local plot=Map.GetPlotByIndex(index)
   if PlayersVisibility[CIVAI_PLAYER]:IsRevealed(plot:GetX(),plot:GetY()) then
    local cost=city:GetGold():GetPlotPurchaseCost(index)
    item.plot_purchase_options[#item.plot_purchase_options+1]={index=index,x=plot:GetX(),y=plot:GetY(),cost=cost,affordable=p:GetTreasury():GetGoldBalance()>=cost}
   end
  end
 end
 result=targets(city,'SWAP_TILE_OWNER','PARAM_SWAP_TILE_OWNER')
 if result and result[CityCommandResults.PLOTS] then
  for _,index in pairs(result[CityCommandResults.PLOTS]) do
   local plot=Map.GetPlotByIndex(index)
   local ownerCity=plot and Cities.GetPlotPurchaseCity(plot) or nil
   if ownerCity then
    item.tile_swap_options[#item.tile_swap_options+1]={index=index,x=plot:GetX(),y=plot:GetY(),owner=plot:GetOwner(),city_id=ownerCity:GetID()}
   end
  end
 end
 CIVAI_CITY_DETAILS.cities[#CIVAI_CITY_DETAILS.cities+1]=item
end
return CIVAI_CITY_DETAILS
