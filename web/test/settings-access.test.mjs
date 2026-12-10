import assert from "node:assert/strict"
import { readdirSync, readFileSync, statSync } from "node:fs"
import { dirname, join, relative, sep } from "node:path"
import { test } from "node:test"
import { fileURLToPath } from "node:url"

import {
  createSettingsAccess,
  settingEditAccess,
  settingRequiresWorkspaceOwner,
  settingScope,
  settingSpec,
  shouldShowUpdateIndicator,
} from "../src/settings-access.ts"
import { QUIET_HOURS_OFF, WORKSPACE_SETTINGS_SCHEMA } from "../src/gen/settings-schema.ts"
import { feishuQuietAccountInsertIndex, feishuQuietInsertIndex } from "../src/integrations/connections-model.ts"

test("settingScope, editor, and settingEditAccess derive directly from Hub schema", () => {
  assert.equal(settingScope("awayH"), "member")
  assert.equal(settingSpec("awayH").editor, "member")
  assert.equal(settingRequiresWorkspaceOwner("awayH"), false)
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
  assert.equal(settingSpec("quiet").editor, "workspace_owner")
  assert.equal(QUIET_HOURS_OFF, "off")
  assert.equal(settingRequiresWorkspaceOwner("quiet"), true)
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
  assert.equal(settingSpec("noExecutor").editor, "workspace_owner")
  assert.equal(settingRequiresWorkspaceOwner("noExecutor"), true)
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

  assert.equal(settingRequiresWorkspaceOwner("depsAfter"), false)
  assert.deepEqual(settingEditAccess("depsAfter", { wsOwner: false }), {
    scope: "workspace",
    ownerOnly: false,
    editable: true,
  })
  assert.equal(settingRequiresWorkspaceOwner("nonexistentKey"), false)

  for (const spec of Object.values(WORKSPACE_SETTINGS_SCHEMA).flat()) {
    assert.equal(
      spec.editor === "member" || spec.editor === "workspace_owner",
      true,
      `${spec.key} must declare an explicit editor role`,
    )
    assert.equal(
      spec.scope === "member" && spec.editor === "workspace_owner",
      false,
      `${spec.key} must not combine member scope with workspace_owner editor`,
    )
  }

  assert.deepEqual(
    WORKSPACE_SETTINGS_SCHEMA.myconn.map((s) => s.key),
    ["quiet"],
  )
  const quietSpec = settingSpec("quiet")
  assert.deepEqual([...quietSpec.values], ["23:00 – 08:00", "22:00 – 09:00", QUIET_HOURS_OFF])
  assert.equal(quietSpec.def, "23:00 – 08:00")
  assert.equal(
    WORKSPACE_SETTINGS_SCHEMA.look.some((s) => s.key === "reduceMotion"),
    false,
  )
})

test("adding editor: workspace_owner to schema alone enforces non-owner read-only with zero allowlists", () => {
  const withOwnerCustom = {
    ...WORKSPACE_SETTINGS_SCHEMA,
    items: [
      ...WORKSPACE_SETTINGS_SCHEMA.items,
      {
        key: "customGuard",
        values: ["off", "on"],
        def: "off",
        live: true,
        scope: "workspace",
        editor: "workspace_owner",
      },
    ],
  }
  const ownerAccess = createSettingsAccess(withOwnerCustom)
  assert.equal(ownerAccess.requiresWorkspaceOwner("customGuard"), true)
  assert.deepEqual(ownerAccess.settingEditAccess("customGuard", { wsOwner: false }), {
    scope: "workspace",
    ownerOnly: true,
    editable: false,
  })
  assert.deepEqual(ownerAccess.settingEditAccess("customGuard", { wsOwner: true }), {
    scope: "workspace",
    ownerOnly: true,
    editable: true,
  })

  const withMemberCustom = {
    ...WORKSPACE_SETTINGS_SCHEMA,
    items: [
      ...WORKSPACE_SETTINGS_SCHEMA.items,
      {
        key: "customGuard",
        values: ["off", "on"],
        def: "off",
        live: true,
        scope: "workspace",
        editor: "member",
      },
    ],
  }
  const memberAccess = createSettingsAccess(withMemberCustom)
  assert.equal(memberAccess.requiresWorkspaceOwner("customGuard"), false)
  assert.deepEqual(memberAccess.settingEditAccess("customGuard", { wsOwner: false }), {
    scope: "workspace",
    ownerOnly: false,
    editable: true,
  })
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

test("feishuQuietAccountInsertIndex places quiet hours right after the last Feishu account by structured providerId", () => {
  const account = (providerId, name) => ({
    providerId,
    connection: { id: `${providerId}_1`, name },
  })

  assert.equal(feishuQuietAccountInsertIndex([]), -1)
  assert.equal(feishuQuietAccountInsertIndex([account("slack", "飞书")]), -1)
  assert.equal(feishuQuietAccountInsertIndex([account("slack", "Slack"), account("feishu", "王磊")]), 1)
  assert.equal(
    feishuQuietAccountInsertIndex([
      account("feishu", "王磊-1"),
      account("feishu", "王磊-2"),
      account("mail", "Mail"),
    ]),
    1,
  )
})

test("all settings UI controls route writes through settings-controls.tsx wrapper", () => {
  const srcRoot = join(dirname(fileURLToPath(import.meta.url)), "..", "src")
  const walk = (dir) => {
    const files = []
    for (const name of readdirSync(dir)) {
      const p = join(dir, name)
      if (statSync(p).isDirectory()) {
        files.push(...walk(p))
      } else if (/\.(ts|tsx)$/.test(name)) {
        files.push(p)
      }
    }
    return files
  }
  const directCallers = []
  for (const file of walk(srcRoot)) {
    const rel = relative(srcRoot, file).split(sep).join("/")
    if (rel === "store.ts" || rel === "settings-controls.tsx") continue
    const text = readFileSync(file, "utf8")
    if (/\bsetSetting\s*\(/.test(text)) {
      directCallers.push(rel)
    }
  }
  assert.deepEqual(
    directCallers,
    [],
    `setting controls must use schema-gated wrappers in settings-controls.tsx instead of calling setSetting directly: ${directCallers.join(", ")}`,
  )
})
