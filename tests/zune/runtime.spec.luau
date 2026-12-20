--!strict
-- This suite runs under `backend = "zune"`: a real spawned zune process with
-- the real `zune` runtime std, through the same harness seam as lune and lute.
local Lest = require('@lest')
local zuneApi = zune :: any

local describe, it, expect = Lest.describe, Lest.it, Lest.expect

describe(
	'zune runtime',
	function ()
		it(
			'has the real zune.fs module',
			function ()
				expect(zuneApi).toBeA('table')
				expect(zuneApi.fs.readFile).toBeA('function')
				expect(zuneApi.fs.stat).toBeA('function')
			end
		)

		it(
			'sees the project it was launched from',
			function ()
				-- The CLI runs the harness with the project root as cwd.
				expect(zuneApi.fs.stat('lest.toml').kind).toBe('file')
			end
		)

		it(
			'runs plain Luau alongside runtime APIs',
			function ()
				expect(('lest'):rep(2)).toBe('lestlest')
			end
		)
	end
)

return nil
