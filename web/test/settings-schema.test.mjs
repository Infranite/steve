import assert from "node:assert/strict"
import { test } from "node:test"

import { WORKSPACE_SETTINGS_SCHEMA, WORKSPACE_SETTING_DEFAULTS, WORKSPACE_SETTING_VALUES } from "../src/gen/settings-schema.ts"

test("generated workspace settings schema omits retired lang and home keys", () => {
  assert.deepEqual(
    WORKSPACE_SETTINGS_SCHEMA.general.map((s) => s.key),
    ["awayH"],
  )
  assert.equal("lang" in WORKSPACE_SETTING_DEFAULTS, false)
  assert.equal("home" in WORKSPACE_SETTING_DEFAULTS, false)
  assert.equal("lang" in WORKSPACE_SETTING_VALUES, false)
  assert.equal("home" in WORKSPACE_SETTING_VALUES, false)
  assert.equal(WORKSPACE_SETTING_DEFAULTS.awayH, "4")
})
