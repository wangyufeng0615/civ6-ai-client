CivAIArray=function()return setmetatable({},{__jsonarray=true})end
local function quote(s)
  return '"'..tostring(s):gsub('\\','\\\\'):gsub('"','\\"'):gsub('[%z\1-\31]',function(c)return string.format('\\u%04x',string.byte(c))end)..'"'
end
CivAIEncode=function(v)
  if v==nil then return 'null' end
  if type(v)=='string'then return quote(v)end
  if type(v)=='number'or type(v)=='boolean'then return tostring(v)end
  assert(type(v)=='table','Unsupported JSON type')
  local parts={}
  if getmetatable(v)and getmetatable(v).__jsonarray then
    for _,x in ipairs(v)do parts[#parts+1]=CivAIEncode(x)end
    return '['..table.concat(parts,',')..']'
  end
  for k,x in pairs(v)do parts[#parts+1]=quote(k)..':'..CivAIEncode(x)end
  table.sort(parts)
  return '{'..table.concat(parts,',')..'}'
end
