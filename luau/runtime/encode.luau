--!strict
--- Pure-Luau JSON encoding for sentinel-framed protocol events, embedded into
--- bundles that run where no engine JSON service exists (gargantuan has no
--- HttpService). This is the twin of the spawned-runtime harness template's
--- inline encoder — same rules, same degradations, kept in step by hand: the
--- harness must stay a single self-contained file, so it cannot require this
--- module.

--- Replaces every byte that is not part of a valid UTF-8 sequence with U+FFFD
--- (the replacement character). Luau strings are byte arrays, but this stream
--- ends in a real JSON decoder: a raw invalid byte makes the sentinel line
--- undecodable, and one bad message becomes a tool error for the whole run.
--- The invariant, shared with the cloud sanitizer: degrade one string, never
--- the run. Valid multi-byte UTF-8 passes through untouched.
local REPLACEMENT = utf8.char(0xFFFD)

local function toValidUtf8 (s: string): string
	-- Fast path: `utf8.len` validates the whole string in one pass.
	if utf8.len(s) ~= nil then
		return s
	end
	local parts = {}
	local index = 1
	while index <= #s do
		local remaining, invalidAt = utf8.len(s, index)
		if remaining ~= nil then
			-- Everything from `index` to the end is valid.
			table.insert(parts, string.sub(s, index))
			break
		end
		-- Bytes before the reported position are valid; the byte there is not,
		-- so it degrades alone and scanning resumes right after it.
		local bad = invalidAt :: number
		if bad > index then
			table.insert(parts, string.sub(s, index, bad - 1))
		end
		table.insert(parts, REPLACEMENT)
		index = bad + 1
	end
	return table.concat(parts)
end

local ESCAPE_MAP: { [string]: string } = {
	['"'] = '\\"',
	['\\'] = '\\\\',
	['\n'] = '\\n',
	['\r'] = '\\r',
	['\t'] = '\\t',
}
for code = 0, 0x1F do
	local ch = string.char(code)
	if ESCAPE_MAP[ch] == nil then
		ESCAPE_MAP[ch] = string.format('\\u%04x', code)
	end
end
ESCAPE_MAP['\x7F'] = '\\u007f'

local function safeKeyString (value: any): string
	local ok, text = pcall(tostring, value)
	if ok and type(text) == 'string' then
		return text
	end
	return `<{type(value)}>`
end

local MAX_JSON_DEPTH = 32

local function escapeJson (s: string): string
	s = toValidUtf8(s)
	return (string.gsub(s, '[%c"\\]', ESCAPE_MAP))
end

local function encodeJson (value: any, seen: { [any]: boolean }?, depth: number?): string
	local curDepth = depth or 0
	local t = type(value)
	if t == 'nil' then
		return 'null'
	elseif t == 'boolean' then
		return tostring(value)
	elseif t == 'number' then
		if value ~= value or value == math.huge or value == -math.huge then
			return '0'
		end
		return tostring(value)
	elseif t == 'string' then
		return '"' .. escapeJson(value) .. '"'
	elseif t == 'table' then
		local activeSeen = seen or {}
		if activeSeen[value] then
			return '"<cycle>"'
		end
		if curDepth >= MAX_JSON_DEPTH then
			return '"<max depth>"'
		end
		activeSeen[value] = true
		local arrayLength = rawlen(value)
		local keyCount = 0
		local contiguous = true
		for key in pairs(value) do
			keyCount += 1
			if contiguous and (type(key) ~= 'number' or key ~= math.floor(key) or key < 1 or key > arrayLength) then
				contiguous = false
			end
		end
		if keyCount == 0 or (contiguous and keyCount == arrayLength) then
			local parts = table.create(arrayLength)
			for i = 1, arrayLength do
				parts[i] = encodeJson(rawget(value, i), activeSeen, curDepth + 1)
			end
			activeSeen[value] = nil
			return '[' .. table.concat(parts, ',') .. ']'
		end
		local parts = table.create(keyCount)
		local taken: { [string]: boolean } = {}
		for key, item in pairs(value) do
			local keyString = safeKeyString(key)
			if taken[keyString] then
				local suffix = 2
				while taken[`{keyString} #{suffix}`] do
					suffix += 1
				end
				keyString = `{keyString} #{suffix}`
			end
			taken[keyString] = true
			table.insert(parts, '"' .. escapeJson(keyString) .. '":' .. encodeJson(item, activeSeen, curDepth + 1))
		end
		activeSeen[value] = nil
		return '{' .. table.concat(parts, ',') .. '}'
	end
	return '"<' .. t .. '>"'
end

return { value = encodeJson }
