import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { runInNewContext } from "node:vm"
import { test } from "node:test"
import ts from "typescript"
import { matchesSpaceViewEvent } from "../src/channels/space-events.ts"

function loadPersonasModule(initialScope = 1) {
  const source = ts.transpileModule(
    readFileSync(new URL("../src/data/personas.ts", import.meta.url), "utf8"),
    { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 } },
  ).outputText

  let scope = initialScope
  const cache = new Map()
  const entry = (k) => {
    const key = JSON.stringify(k)
    let row = cache.get(key)
    if (!row) {
      row = { data: undefined, status: "pending", fetchStatus: "idle", inFlight: null, invalidated: false }
      cache.set(key, row)
    }
    return row
  }

  const qc = {
    getQueryState: (k) => {
      const row = cache.get(JSON.stringify(k))
      return row ? { fetchStatus: row.fetchStatus, status: row.status, isInvalidated: row.invalidated } : undefined
    },
    getQueryData: (k) => cache.get(JSON.stringify(k))?.data,
    invalidateQueries: async ({ queryKey }) => {
      const row = cache.get(JSON.stringify(queryKey))
      if (row) row.invalidated = true
    },
    removeQueries: ({ queryKey }) => {
      cache.delete(JSON.stringify(queryKey))
    },
    fetchQuery: ({ queryKey, queryFn }) => {
      const row = entry(queryKey)
      if (row.inFlight) return row.inFlight
      row.fetchStatus = "fetching"
      row.invalidated = false
      let p
      try {
        p = Promise.resolve(queryFn())
      } catch (err) {
        p = Promise.reject(err)
      }
      row.inFlight = p.then(
        (data) => {
          row.data = data
          row.status = "success"
          row.fetchStatus = "idle"
          row.inFlight = null
          return data
        },
        (err) => {
          row.status = "error"
          row.fetchStatus = "idle"
          row.inFlight = null
          throw err
        },
      )
      return row.inFlight
    },
  }

  const hubSubs = new Set()
  const exports = {}
  runInNewContext(source, {
    exports,
    require: (id) => {
      if (id === "@/api") return { modReq: async () => [] }
      if (id === "@/data/sync") return { qc, scopeKey: () => scope }
      if (id === "@/data/use-hub-query") {
        return {
          hubQueryKey: (k, s = scope) => ["hub", s, ...k],
          useHubQuery: (k, fn, opts) => ({ k, fn, opts }),
        }
      }
      if (id === "@/store") return { hubSubs }
      throw new Error(`Unexpected require: ${id}`)
    },
  })
  return { ...exports, qc, hubSubs, setScope: (s) => { scope = s } }
}

function readWeb(rel) {
  return readFileSync(new URL(`../src/${rel}`, import.meta.url), "utf8")
}

test("SpaceView matches only its own space id for space and chan_message events", () => {
  assert.equal(matchesSpaceViewEvent({ type: "space", id: "sp_1", ws: "default", rev: 1 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "space", id: "sp_2", ws: "default", rev: 2 }, "sp_1"), false)
  assert.equal(matchesSpaceViewEvent({ type: "chan_message", id: "m1", space_id: "sp_1", ws: "default", rev: 3 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "chan_message", id: "m2", space_id: "sp_2", ws: "default", rev: 4 }, "sp_1"), false)
  assert.equal(matchesSpaceViewEvent({ type: "persona", id: "per_1", ws: "default", rev: 5 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "channel", id: "conn_1", ws: "default", rev: 6 }, "sp_1"), true)
  assert.equal(matchesSpaceViewEvent({ type: "resync", id: "" }, "sp_1"), true)
})

test("shared personas helper caches [" + '"channels", "personas"' + "] and re-fetches on mid-flight invalidation or error", async () => {
  const { PERSONAS_QUERY_KEY, PERSONAS_EVENTS, fetchSharedPersonas, invalidatePersonas, resetSharedPersonasForTest, qc, hubSubs } =
    loadPersonasModule()

  assert.deepEqual([...PERSONAS_QUERY_KEY], ["channels", "personas"])
  assert.ok(PERSONAS_EVENTS.includes("space_cleanup"), "PERSONAS_EVENTS must include space_cleanup")
  resetSharedPersonasForTest()

  let calls = 0
  let releaseFirst
  const firstLoader = () => {
    calls++
    if (calls === 1) {
      return new Promise((resolve) => {
        releaseFirst = () => resolve([{ id: "per_1", name: "First" }])
      })
    }
    if (calls === 3) {
      return Promise.reject(new Error("transient hub error"))
    }
    return Promise.resolve([{ id: `per_${calls}`, name: `Fresh_${calls}` }])
  }

  // Concurrent callers deduplicate onto the single in-flight fetch.
  const p1 = fetchSharedPersonas(firstLoader)
  const p2 = fetchSharedPersonas(firstLoader)
  assert.equal(calls, 1)

  // Event invalidation arriving while #1 is in-flight must NOT be swallowed once #1 lands.
  invalidatePersonas()
  releaseFirst()
  const [r1, r2] = await Promise.all([p1, p2])
  assert.equal(r1[0].name, "First")
  assert.equal(r2[0].name, "First")

  const r3 = await fetchSharedPersonas(firstLoader)
  assert.equal(calls, 2, "mid-flight invalidation must force next read to refetch")
  assert.equal(r3[0].name, "Fresh_2")

  // Subsequent steady-state reads hit shared cache until next invalidation.
  const r4 = await fetchSharedPersonas(firstLoader)
  assert.equal(calls, 2)
  assert.equal(r4[0].name, "Fresh_2")

  // space_cleanup invalidates shared personas cache as well.
  for (const sub of hubSubs) sub({ type: "space_cleanup", id: "acc_1", ws: "default", rev: 1 })
  await assert.rejects(fetchSharedPersonas(firstLoader), /transient hub error/)
  assert.equal(calls, 3)
  assert.equal(qc.getQueryState(["hub", 1, ...PERSONAS_QUERY_KEY])?.status, "error")

  const r5 = await fetchSharedPersonas(firstLoader)
  assert.equal(calls, 4, "error status must bypass cached short-circuit so next caller retries")
  assert.equal(r5[0].name, "Fresh_4")
})

test("MeFacts targets query subscribes to persona and space rather than PEOPLE_EVENTS/patch", () => {
  const src = readWeb("people/contact.tsx")
  const targetsMatch = src.match(/useHubQuery\(\["people",\s*"me-targets"\][\s\S]{0,400}\)/)
  assert.ok(targetsMatch, "expected [\"people\", \"me-targets\"] useHubQuery call in web/src/people/contact.tsx")
  assert.equal(targetsMatch[0].includes("PEOPLE_EVENTS"), false, "MeFacts targets must not subscribe to PEOPLE_EVENTS (which includes patch)")
  assert.ok(targetsMatch[0].includes("ME_TARGET_EVENTS") || /events:\s*\[\s*"persona"\s*,\s*"space"\s*\]/.test(targetsMatch[0]))
})

test("All settings/config pages scope subscriptions to config-plane events", () => {
  const storeSrc = readWeb("store.ts")
  for (const ev of ["account_config", "steward", "space_cleanup", "vault_config", "gh_config", "mail_config", "delegated_approval_policy"]) {
    assert.ok(storeSrc.includes(`"${ev}"`), `MODULE_EVENTS must include "${ev}"`)
  }

  // ProfileSettingsPane subscribes only to its own party id (no PEOPLE_EVENTS / mm / patch).
  const profileSrc = readWeb("profile-settings.tsx")
  assert.equal(profileSrc.includes("PEOPLE_EVENTS"), false, "ProfileSettingsPane must not subscribe to PEOPLE_EVENTS")
  assert.ok(profileSrc.includes('events: ["party"]'), "ProfileSettingsPane must scope events to [\"party\"]")

  // DelegatedApprovalPanel subscribes only to delegated_approval_policy (drops data-plane decision).
  const approvalSrc = readWeb("approval.tsx")
  assert.ok(
    approvalSrc.includes('useHubEvents(["delegated_approval_policy"]'),
    "DelegatedApprovalPanel must subscribe only to [\"delegated_approval_policy\"]",
  )

  // Accounts list + AccountDetail use account_config / vault_config rather than data-plane account / vault.
  const accountsSrc = readWeb("accounts/index.tsx")
  assert.equal(/events:\s*\[[^\]]*"account"[^\w-]/.test(accountsSrc), false, "accounts/index.tsx must not subscribe to data-plane \"account\"")
  assert.equal(/events:\s*\[[^\]]*"vault"[^\w-]/.test(accountsSrc), false, "AccountDetail must not subscribe to data-plane \"vault\"")
  assert.ok(accountsSrc.includes('"account_config"'))
  assert.ok(accountsSrc.includes('"vault_config"'))

  // Mail settings use mail_config instead of data-plane mail.
  const mailSettingsSrc = readWeb("mail/settings.tsx")
  assert.ok(mailSettingsSrc.includes('"mail_config"'), "useMailSettings must subscribe to \"mail_config\"")
  assert.equal(/events:\s*\[[^\]]*"mail"[^\w-]/.test(mailSettingsSrc), false, "useMailSettings must not subscribe to data-plane \"mail\"")

  // GitHub overview uses gh_config instead of data-plane gh.
  const githubSrc = readWeb("github/index.tsx")
  assert.ok(githubSrc.includes('"gh_config"'), "GitHub useOverview must subscribe to \"gh_config\"")
  assert.equal(/GH_CONFIG_EVENTS[\s\S]*?"gh"[^\w-]/.test(githubSrc), false)
  assert.equal(githubSrc.includes('events: readonly string[] = ["gh"'), false, "GitHub useOverview default must use GH_CONFIG_EVENTS, not \"gh\"")

  // Vault home/item/passkeys/settings use vault_config instead of data-plane vault.
  for (const file of ["vault/index.tsx", "vault/settings.tsx"]) {
    const src = readWeb(file)
    assert.ok(src.includes('"vault_config"'), `${file} must subscribe to "vault_config"`)
    assert.equal(/events:\s*\[[^\]]*"vault"[^\w-]/.test(src), false, `${file} must not subscribe to data-plane "vault"`)
  }

  // Channels list/account drop data-plane "account" and include "account_config" / "space_cleanup".
  for (const file of ["channels/channels.tsx", "channels/account.tsx"]) {
    const src = readWeb(file)
    assert.ok(src.includes('"account_config"'), `${file} must subscribe to "account_config"`)
    assert.ok(src.includes('"space_cleanup"'), `${file} must subscribe to "space_cleanup"`)
    assert.equal(/events:\s*\[[^\]]*"account"[^\w-]/.test(src), false, `${file} must not subscribe to data-plane "account"`)
  }

  // Holdings / Responsible / Unowned drop "patch" (and Unowned drops "party").
  const holdingsSrc = readWeb("people/holdings.tsx")
  assert.equal(/events:\s*\[[^\]]*"patch"/.test(holdingsSrc), false, "people/holdings.tsx must not subscribe to \"patch\"")
  assert.ok(holdingsSrc.includes('"steward"') && holdingsSrc.includes('"account_config"'))
})
