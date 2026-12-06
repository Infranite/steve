import assert from "node:assert/strict"
import { test } from "node:test"

import {
  WORKSPACE_OWNER_SETTING_KEYS,
  settingEditAccess,
  settingScope,
  settingSpec,
  shouldShowUpdateIndicator,
} from "../src/settings-access.ts"
import { WORKSPACE_SETTINGS_SCHEMA } from "../src/gen/settings-schema.ts"
import { feishuQuietInsertIndex } from "../src/integrations/connections-model.ts"

test("settingScope and settingEditAccess derive permissions from Hub schema + WORKSPACE_OWNER_SETTING_KEYS", () => {
  assert.equal(settingScope("awayH"), "member")
  assert.deepEqual(settingEditAccess("awayH", { wsOwner: false }), {
    scope: "member",
    ownerOnly: false,
    editable: true,
  })
  assert.deepEqual(settingEditAccess("awayH", { wsOwner: true }), {
    scope: "member",
    ownerOnly: false,
    editable: true,
  })

  assert.equal(settingScope("quiet"), "workspace")
  assert.equal(WORKSPACE_OWNER_SETTING_KEYS.has("quiet"), true)
  assert.deepEqual(settingEditAccess("quiet", { wsOwner: true }), {
    scope: "workspace",
    ownerOnly: true,
    editable: true,
  })
  assert.deepEqual(settingEditAccess("quiet", { wsOwner: false }), {
    scope: "workspace",
    ownerOnly: true,
    editable: false,
  })

  assert.equal(settingScope("noExecutor"), "workspace")
  assert.equal(WORKSPACE_OWNER_SETTING_KEYS.has("noExecutor"), true)
  assert.deepEqual(settingEditAccess("noExecutor", { wsOwner: true }), {
    scope: "workspace",
    ownerOnly: true,
    editable: true,
  })
  assert.deepEqual(settingEditAccess("noExecutor", { wsOwner: false }), {
    scope: "workspace",
    ownerOnly: true,
    editable: false,
  })

  assert.deepEqual(settingEditAccess("depsAfter", { wsOwner: false }), {
    scope: "workspace",
    ownerOnly: false,
    editable: true,
  })

  assert.deepEqual(
    WORKSPACE_SETTINGS_SCHEMA.myconn.map((s) => s.key),
    ["quiet"],
  )
  const quietSpec = settingSpec("quiet")
  assert.deepEqual([...quietSpec.values], ["23:00 – 08:00", "22:00 – 09:00", "关闭"])
  assert.equal(quietSpec.def, "23:00 – 08:00")
  assert.equal(
    WORKSPACE_SETTINGS_SCHEMA.look.some((s) => s.key === "reduceMotion"),
    false,
  )
})

test("shouldShowUpdateIndicator strictly requires update.owner === true", () => {
  assert.equal(shouldShowUpdateIndicator({ version: "0.4.13", owner: true }), true)
  assert.equal(shouldShowUpdateIndicator(null), false)
  assert.equal(shouldShowUpdateIndicator(undefined), false)
  assert.equal(shouldShowUpdateIndicator({ version: "0.4.13" }), false)
  assert.equal(shouldShowUpdateIndicator({ version: "0.4.13", owner: false }), false)
})

test("feishuQuietInsertIndex places quiet hours right after the last Feishu connection by structured providerId", () => {
  const entry = (providerId, name) => ({
    resolved: { providerId, connection: { id: `${providerId}_1`, name } },
    linked: null,
    attention: null,
  })

  assert.equal(feishuQuietInsertIndex([]), -1)
  assert.equal(feishuQuietInsertIndex([entry("slack", "飞书")]), -1)
  assert.equal(feishuQuietInsertIndex([entry("feishu", "王磊")]), 0)
  assert.equal(
    feishuQuietInsertIndex([entry("slack", "Slack"), entry("feishu", "王磊")]),
    1,
  )
  assert.equal(
    feishuQuietInsertIndex([
      entry("feishu", "王磊-1"),
      entry("feishu", "王磊-2"),
      entry("slack", "Slack"),
    ]),
    1,
  )
})
