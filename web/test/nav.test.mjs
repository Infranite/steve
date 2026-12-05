import assert from "node:assert/strict"
import { test } from "node:test"

import { isChatRoute, MOBILE_TAB_KEYS, NAV_GROUPS, SIDEBAR_NAV, SIDEBAR_SCROLL_GROUPS, navItemOf, navMetaOf } from "../src/nav.ts"
import { flushNavOpens, recordNavOpen, resetNavTracker } from "../src/perf.ts"

test("sidebar IA has 4 groups totaling 15 items matching the Phase 1 A1 layout", () => {
  assert.deepEqual([...NAV_GROUPS], ["today", "work", "messages", "automate"])
  assert.deepEqual([...SIDEBAR_SCROLL_GROUPS], ["today", "work", "messages", "automate"])
  assert.equal(SIDEBAR_NAV.length, 15)
  const byGroup = Object.fromEntries(NAV_GROUPS.map((g) => [g, SIDEBAR_NAV.filter((x) => x.group === g).map((x) => x.l)]))
  assert.deepEqual(byGroup, {
    today: ["chat", "inbox", "items", "calendar", "todos"],
    work: ["projects", "knowledge"],
    messages: ["feed", "channels", "mail", "contacts"],
    automate: ["bots", "sessions", "auto", "stats"],
  })
  assert.deepEqual([...MOBILE_TAB_KEYS], ["chat", "inbox", "items", "calendar", "todos"])
})

test("navItemOf and isChatRoute map routes, DMs, channel threads, and legacy keys", () => {
  for (const [hash, expected] of [
    ["", "chat"],
    ["#/", "chat"],
    ["#/c/chan:123", "chat"],
    ["#/im", "chat"],
    ["#/im/con_1", "chat"],
    ["#/inbox", "inbox"],
    ["#/items/ST-42", "items"],
    ["#/todos?view=goals", "todos"],
    ["#/calendar/e/ev_1", "calendar"],
    ["#/contacts", "contacts"],
    ["#/contacts/p_1", "contacts"],
    ["#/orgs/o_1", "contacts"],
    ["#/teams/t_1", "contacts"],
    ["#/contacts/me", "me"],
    ["#/auto/signals", "auto"],
    ["#/signals", "signals"],
    ["#/integrations", "integrations"],
    ["#/capabilities", "capabilities"],
    ["#/stats/items/ST-1", "stats"],
    ["#/settings/general", "settings"],
    ["#/more", null],
    ["#/design", null],
  ]) {
    assert.equal(navItemOf(hash), expected, hash)
  }
  assert.equal(isChatRoute(""), true)
  assert.equal(isChatRoute("c"), true)
  assert.equal(isChatRoute("im"), true)
  assert.equal(isChatRoute("im?focus=1"), true)
  assert.equal(isChatRoute("channels"), false)
  assert.equal(isChatRoute("inbox"), false)

  assert.deepEqual(navMetaOf("inbox"), { href: "#/inbox", group: "today" })
  assert.deepEqual(navMetaOf("projects"), { href: "#/projects", group: "work" })
  assert.deepEqual(navMetaOf("stats"), { href: "#/stats", group: "automate" })
  assert.deepEqual(navMetaOf("signals"), { href: "#/auto/signals", group: "automate" })
  assert.deepEqual(navMetaOf("integrations"), { href: "#/settings/connections", group: "account" })
  assert.deepEqual(navMetaOf("capabilities"), { href: "#/settings/caps", group: "account" })
  assert.deepEqual(navMetaOf("settings"), { href: "#/settings", group: "account" })
  assert.equal(navMetaOf("unknown"), null)
})

test("recordNavOpen deduplicates consecutive hits within one section and reports via web-perf sender", async () => {
  const sent = []
  resetNavTracker(async (report) => { sent.push(report) })
  try {
    assert.equal(recordNavOpen("#/inbox"), true)
    assert.equal(recordNavOpen("#/inbox"), false)
    assert.equal(recordNavOpen("#/items"), true)
    assert.equal(recordNavOpen("#/items/ST-42"), false)
    assert.equal(recordNavOpen("#/items"), false)
    assert.equal(recordNavOpen("#/todos?view=goals"), true)
    assert.equal(recordNavOpen("#/inbox"), true)
    assert.equal(recordNavOpen("#/more"), false)
    await flushNavOpens()

    const totals = {}
    for (const report of sent) {
      for (const [item, count] of Object.entries(report.nav_opens ?? {})) {
        totals[item] = (totals[item] ?? 0) + count
      }
    }
    assert.deepEqual(totals, { inbox: 2, items: 1, todos: 1 })
  } finally {
    resetNavTracker(null)
  }
})
