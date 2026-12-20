-- Drag this file onto vibe.exe (or run `vibe.exe examples/hello.lua`)
-- to execute it directly on the embedded Lua 5.4 runtime: no API call, no
-- external Lua installation needed.

local function square(n)
    return n * n
end

print("hello from embedded Lua " .. _VERSION)
for i = 1, 5 do
    print(string.format("%d^2 = %d", i, square(i)))
end

-- Script arguments are available in the standard `arg` table:
--   vibe.exe examples/hello.lua alpha beta   ->   arg[1] == "alpha", arg[2] == "beta"
if arg ~= nil and #arg > 0 then
    print("args: " .. table.concat(arg, ", ", 1, #arg))
end
