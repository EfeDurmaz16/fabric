-- Loaded as a Rex Lua plugin, separate from the user's init.lua.
local bridge = require("fabric_rex.path")
local function short(s)
  return type(s) == "string" and s:sub(1, 4)..".."..s:sub(-5) or "?"
end

local function lines(op, d)
  if not d.ok then return {"Unavailable", d.error} end
  local list = {d.project .. "   " .. short(d.batch)}
  local function add(s) list[#list+1] = s end
  if op == "fleet" then
    list = {d.name or short(d.node), tostring(d.free).." of "..tostring(d.slots).." slots free (est.)",
            d.model, "Codex login: "..tostring(d.codex)}
    if d.cloud then
      add("Overflow: "..d.cloud.phase)
      if d.cloud.mac then add("Mac "..short(d.cloud.mac)) end
      if d.cloud.daytona then add("Daytona "..short(d.cloud.daytona)..(d.cloud.deleted and " deleted" or "")) end
    end
    for _,job in ipairs(d.active or {}) do add(short(job.job).."  "..job.state.."  "..(job.runner or "")) end
    for _,id in ipairs(d.peers or {}) do add("Paired: "..short(id)) end
  elseif op == "plan" or d.planned then
    add(d.submitted and "Already submitted. Press r for status." or "Plan only. Review before starting.")
    if d.overflow and not d.submitted then add("1 Mac slot + up to 1 paid Daytona (10 min). Confirm in CLI.") end
    for i,g in ipairs(d.goals) do add(i..". "..g) end
  elseif op == "jobs" then
    if not d.batch then return {d.project, "Plan goals with fabric-rex plan"} end
    if d.cloud then
      add("Daytona: "..d.cloud.phase)
      if d.cloud.failure then add(d.cloud.failure) end
      if d.cloud.deleted then add("Sandbox deleted") end
    end
    for i,j in ipairs(d.outcomes) do
      add("")
      add(i.."  "..j.state.."  "..(j.runner_name or short(j.runner)))
      if d.cloud and d.cloud.edits then add("Changed files: "..tostring(d.cloud.edits[j.job] or 0)) end
      add(d.goals[i] or short(j.job))
      if j.route_reason then add(j.route_reason) end
      if j.activity then add(rex.json.encode(j.activity)) end
      if j.diagnostic then add(j.diagnostic.reason or "Inspect job") end
    end
  elseif op == "start" then
    add(d.phase or (#d.jobs.." jobs submitted"))
  elseif op == "diff" then
    for _,j in ipairs(d.alternatives) do
      add(short(j.job).."  files: "..#(j.changes or {}))
      for _,change in ipairs(j.changes or {}) do add("  "..tostring(change.path)) end
    end
  elseif op == "preview" then
    add("Preview "..short(d.digest))
    for line in (d.patch.."\n"):gmatch("([^\n]*)\n") do add(line) end
  elseif op == "accept" then
    add("Applied to checkout")
    for _,f in ipairs(d.files) do add(f) end
  end
  return list
end

local function invoke(b, op, args)
  if b.cache.busy then return {ok=false,error="Block busy. Retry the same request."} end
  b.cache.busy=true
  local r,e = rex.exec({"/usr/bin/python3","-I",bridge,b.options.project or "",op},
                      {stdin=rex.json.encode(args or {}),timeout=20})
  b.cache.busy=nil
  local d = r and rex.json.decode(r.stdout)
  if not d then d = {ok=false,error=tostring(e or "Fabric bridge failed")} end
  b.cache.long = r and #r.stdout>24000 and (op=="preview" or op=="plan")
  if b.cache.long then
    b.cache.lines = {"Large result. Review and confirm in fabric-rex."}
  else
    b.cache.lines = lines(op,d)
  end
  b.cache.reply = d
  -- Keep an explicit selection even if a refresh or preview fails.
  b.cache.batch = d.batch or (args and args.batch)
  if op == "accept" and d.ok then b.cache.batch = nil end
  b.cache.op = op
  b.cache.confirm = nil
  if op ~= "jobs" then b.cache.top = 1 end
  if not b.cache.poll and d.ok and (op == "start" or op == "jobs") then
    local active = op == "start" or (d.cloud and d.cloud.phase~="failed" and d.cloud.phase~="finished")
    for _,row in ipairs(d.outcomes or {}) do
      if row.state ~= "succeeded" and row.state ~= "failed" and row.state ~= "cancelled" then active=true end
    end
    if active and not (d.cloud and d.cloud.phase=="failed") then
      b.cache.poll = true
      b:after(1, function(self)
        self.cache.poll=nil
        if self.cache.op == "start" or self.cache.op == "jobs" then
          invoke(self,"jobs",{batch=self.cache.batch})
        end
      end)
    end
  end
  return d
end

local function method(op, desc, args)
  return {description=desc, args=args or {}, run=function(b, a) return invoke(b,op,a) end}
end

local function register(name, title, help, methods, refresh)
  rex.block_type{
    name="dev.fabric."..name, title=title, description=help, methods=methods,
    create=function(b)
      if refresh then b:after(0,function(self) invoke(self,refresh) end) end
    end,
    draw=function(b,f)
      local top = b.cache.top or 1
      local w = math.max(1,f.width-2)
      local rows = {}
      for _,line in ipairs(b.cache.lines or {"Press p to preview the current batch"}) do
        local safe = tostring(line):gsub("\\","\\\\"):gsub("%c",function(c)
          return string.format("\\x%02X",string.byte(c))
        end)
        -- Break on code point boundaries. Never treat output as terminal markup.
        local part,n = "",0
        for ch in safe:gmatch("[%z\1-\127\194-\244][\128-\191]*") do
          local size = #ch>1 and 2 or 1
          if n+size>w then rows[#rows+1]=part; part,n="",0 end
          part,n=part..ch,n+size
        end
        rows[#rows+1]=part
      end
      local visible=math.max(1,f.height-4)
      b.cache.last=math.max(1,#rows-visible+1)
      top=math.min(top,b.cache.last)
      f:print(1,1,title)
      for i=1,visible do if rows[top+i-1] then f:print(1,i+2,rows[top+i-1]) end end
      local hint=b.cache.confirm and "y confirm   n cancel" or help
      if b.cache.last>1 and not b.cache.confirm then
        hint = "j/k "..top.."/"..b.cache.last.."   "..help:gsub("   j/k scroll","")
      end
      if f.height>4 then f:print(1,f.height,hint:sub(1,w)) end
    end,
    key=function(b,ev)
      local k,d=ev.key,b.cache.reply or {}
      local pending=b.cache.confirm
      b.cache.confirm=nil
      if k=="y" and pending then
        if pending=="start" then invoke(b,"start",{batch=d.batch})
        else invoke(b,"accept",{batch=d.batch,digest=d.digest}) end
      elseif k=="r" and refresh then invoke(b,refresh,{batch=b.cache.batch})
      elseif k=="p" and name=="review" then invoke(b,"preview",{batch=b.cache.batch})
      elseif k=="s" and name=="jobs" and not d.submitted and not d.overflow and not b.cache.long and d.ok and (b.cache.top or 1)>=(b.cache.last or 1) and (b.cache.op=="plan" or d.planned) then b.cache.confirm="start"
      elseif k=="a" and not b.cache.long and b.cache.op=="preview" and d.digest and (b.cache.top or 1)>=(b.cache.last or 1) then b.cache.confirm="accept"
      elseif k=="j" or k=="down" then b.cache.top=math.min(b.cache.last or 1,(b.cache.top or 1)+1)
      elseif k=="k" or k=="up" then b.cache.top=math.max(1,(b.cache.top or 1)-1) end
    end
  }
end

register("fleet","Fleet","r refresh",{
  fleet=method("fleet","Local capacity, Codex login and paired nodes")
},"fleet")
register("jobs","Jobs","r refresh   s start plan",{
  plan=method("plan","Preview a JSON array of goals. No agents start.",{goals="string",overflow="string?"}),
  start=method("start","Submit a plan. Paid overflow requires allow=daytona",{batch="string",allow="string?"}),
  jobs=method("jobs","Read attempts, placement and activity",{batch="string?"})
},"jobs")
register("review","Review","p preview   a apply at end",{
  diff=method("diff","Inspect individual changes and overlap",{batch="string"}),
  preview=method("preview","Preview combined patch and digest",{batch="string?"}),
  accept=method("accept","Apply a previously approved patch",{batch="string",digest="string"})
})
