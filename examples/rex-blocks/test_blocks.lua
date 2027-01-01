-- Keep the selection through a failed preview without a live Rex host.
local review, reply, request
package.loaded["fabric_rex.path"] = "bridge.py"
rex = {
  block_type = function(spec)
    if spec.name == "dev.fabric.review" then review = spec end
  end,
  exec = function(_, options)
    request = options.stdin
    return {stdout = "response"}
  end,
  json = {encode = function(args) return args end, decode = function() return reply end}
}
dofile("blocks.lua")
local block = {cache = {}, options = {project = "test"}}
local function key(k) review.key(block, {key = k}) end
reply = {ok = true, project = "test", batch = "first", alternatives = {}}
review.methods.diff.run(block, {batch = "first"})
reply = {ok = false, error = "unavailable"}
key("p")
assert(request.batch == "first")
reply = {ok = true, project = "test", batch = "first", digest = "approved", patch = "+\tfoo\\x09"}
key("p")
assert(request.batch == "first")
local rows = {}
review.draw(block, {width = 80, height = 20, print = function(_, _, y, text) rows[y] = text end})
assert(rows[5] == "+\\x09foo\\\\x09")
key("a")
reply = {ok = true, project = "test", files = {}}
key("y")
assert(request.batch == "first" and request.digest == "approved")
