import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import ts from "typescript"

const calls = [], exports = {}
let hub = "https://first.example"
const code = ts.transpileModule(readFileSync(new URL("../src/api/notifications.ts", import.meta.url), "utf8"), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } }).outputText
runInNewContext(code, { exports, Intl, require: (id) => {
  if (id === "@/hub") return { currentHub: () => hub }
  assert.equal(id, "@/api")
  return { modReq: async (...args) => { calls.push(args); return { ok: true } } }
} })
const { minuteTime, timeMinute, validQuiet, notificationsApi } = exports

test("quiet hours round-trip local minutes, including midnight and overnight intervals", () => {
  for (let minute = 0; minute < 1440; minute++) assert.equal(timeMinute(minuteTime(minute)), minute)
  assert.equal(minuteTime(null), null)
  assert.equal(timeMinute(null), null)
  for (const invalid of ["24:00", "12:60", "-1:00", "12", "oops"]) assert.equal(timeMinute(invalid), null)
  for (const [start, end, expected] of [[1320, 420, true], [0, 1, true], [null, null, true], [null, 20, false], [20, null, false], [0, 0, false], [-1, 1, false], [0, 1440, false], [0.5, 1, false]]) assert.equal(validQuiet(start, end), expected)
})
test("personal notification API uses caller-scoped routes and the complete PUT body", async () => {
  calls.length = 0
  const api = notificationsApi.forWorkspace("workspace-a")
  hub = "https://second.example"
  const policy = { enabled: true, mode: "now", party_id: "self-party", space_id: "bot-dm", quiet_start: 1320, quiet_end: 420, starred_in_quiet: false }
  await api.me(); await api.policy(); await api.targets(); await api.inbox(); await api.save(policy); await api.seen("id/with space")
  assert.deepEqual(JSON.parse(JSON.stringify(calls.map(([method, path, body]) => body === undefined ? [method, path] : [method, path, body]))), [["GET", "/me/contact"], ["GET", "/me/notification-policy"], ["GET", "/me/notification-targets"], ["GET", "/me/notifications"], ["PUT", "/me/notification-policy", policy], ["POST", "/me/notifications/id%2Fwith%20space/seen", {}]])
  for (const call of calls) assert.deepEqual(JSON.parse(JSON.stringify(call[4])), { workspace: "workspace-a", hub: "https://first.example" })
})


test("module requests bind explicit workspace and Hub without changing the default caller", async () => {
  const exports = {}, requests = []
  let destination = "https://current.example"
  const code = ts.transpileModule(readFileSync(new URL("../src/api.ts", import.meta.url), "utf8"), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } }).outputText
  runInNewContext(code, { exports, AbortSignal, URLSearchParams, require: (id) => {
    if (id === "@/i18n") return { lang: () => "en", t: (key) => key }
    if (id === "./i18n/reason.ts") return { reasonText: body => body.error }
    if (id === "./stream-cursor") return {}
    if (id === "./perf") return { recordSseReconnect: () => {} }
    if (id === "./hub") return { hubUrl: (path) => destination + path }
    throw new Error(id)
  }, fetch: async (url, options) => { requests.push({ url, options }); return { ok: true, status: 200, headers: { get: () => "application/json" }, json: async () => ({ ok: true }) } } })
  exports.setPageWorkspace("workspace-b")
  const scope = { workspace: "workspace-a", hub: "https://original.example" }
  await exports.modReq("PUT", "/me/notification-policy", { enabled: false }, undefined, scope)
  await exports.modReq("POST", "/me/notifications/id/seen", {}, undefined, scope)
  await exports.modReq("GET", "/me/notification-targets", undefined, undefined, scope)
  destination = "https://changed.example"
  await exports.modReq("GET", "/me/notification-policy")
  for (const request of requests.slice(0, 3)) {
    assert.ok(request.url.startsWith("https://original.example/api/"))
    assert.equal(request.options.headers["x-steve-ws"], "workspace-a")
    assert.equal(request.options.credentials, "include")
    assert.equal(request.options.headers["accept-language"], "en")
  }
  assert.equal(requests[0].options.headers["content-type"], "application/json")
  assert.equal(requests[3].url, "https://changed.example/api/me/notification-policy")
  assert.equal(requests[3].options.headers["x-steve-ws"], "workspace-b")
})

test("notification read cursor stays monotonic per (user, workspace) and resets on user or workspace switch", () => {
  const cursorExports = {}
  const cursorCode = ts.transpileModule(readFileSync(new URL("../src/notify-cursor.ts", import.meta.url), "utf8"), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } }).outputText
  runInNewContext(cursorCode, { exports: cursorExports })
  const {
    scopeOfShell,
    sameNoticeScope,
    nextNoticeSeen,
    reconcileReadNotificationsAck,
    reconcileReadNotificationsError,
  } = cursorExports

  const schemaExports = {}
  const schemaCode = ts.transpileModule(readFileSync(new URL("../src/gen/settings-schema.ts", import.meta.url), "utf8"), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } }).outputText
  runInNewContext(schemaCode, { exports: schemaExports })
  const awaySpec = schemaExports.WORKSPACE_SETTINGS_SCHEMA.general.find((entry) => entry.key === "awayH")
  assert.equal(awaySpec?.scope, "member")

  const aliceWs1 = scopeOfShell({ user_id: "usr_alice" }, { id: "ws_1" })
  const bobWs1 = scopeOfShell({ user_id: "usr_bob" }, { id: "ws_1" })
  const aliceWs2 = scopeOfShell({ user_id: "usr_alice" }, { id: "ws_2" })
  const nullUserWs1 = scopeOfShell(null, { id: "ws_1" })
  const aliceNullWs = scopeOfShell({ user_id: "usr_alice" }, null)

  // Missing userId or workspaceId never matches a scope (not even null === null).
  assert.equal(sameNoticeScope(nullUserWs1, nullUserWs1), false)
  assert.equal(sameNoticeScope(aliceNullWs, aliceNullWs), false)
  assert.equal(nextNoticeSeen(2000, nullUserWs1, 500, nullUserWs1), 500)

  // Same user + workspace stays monotonic across refreshes.
  assert.equal(nextNoticeSeen(2000, aliceWs1, 1500, aliceWs1), 2000)
  assert.equal(nextNoticeSeen(2000, aliceWs1, 2500, aliceWs1), 2500)
  // Switching user in the same workspace resets to the new user's cursor.
  assert.equal(nextNoticeSeen(2500, aliceWs1, 900, bobWs1), 900)
  // Switching workspace resets to that workspace's cursor.
  assert.equal(nextNoticeSeen(2500, aliceWs1, 0, aliceWs2), 0)

  // Server ack advances higher monotonic value in matching scope, ignores stale ack after switch.
  assert.equal(reconcileReadNotificationsAck(1200, aliceWs1, aliceWs1, 1800), 1800)
  assert.equal(reconcileReadNotificationsAck(1800, aliceWs1, aliceWs1, 1500), 1800)
  assert.equal(reconcileReadNotificationsAck(900, bobWs1, aliceWs1, 2500), 900)

  // Optimistic readNotifications rolls back to confirmed server cursor on failure, unless a newer ack or pending read supersedes it, or scope changed.
  assert.equal(reconcileReadNotificationsError(200, 100, aliceWs1, aliceWs1, 0), 100)
  assert.equal(reconcileReadNotificationsError(200, 300, aliceWs1, aliceWs1, 0), 300)
  assert.equal(reconcileReadNotificationsError(300, 100, aliceWs1, aliceWs1, 250), 250)
  assert.equal(reconcileReadNotificationsError(900, 100, bobWs1, aliceWs1, 0), 900)
})
