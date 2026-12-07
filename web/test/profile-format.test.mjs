import assert from "node:assert/strict"
import { test } from "node:test"
import {
  classifyLineVisual,
  formatDayWindow,
  formatDeptChain,
  formatLanguageSharesInput,
  formatMinuteOfDay,
  formatWorkLocation,
  isValidDayWindow,
  parseDeptChainInput,
  parseLanguageSharesInput,
  parseMinuteOfDay,
  PROFILE_DEPT_CHAIN_MAX_DEPTH,
  truncateExcerpt,
} from "../src/profile/format.ts"

test("minute-of-day formatting and parsing respect 00:00..23:59 boundaries", () => {
  assert.equal(formatMinuteOfDay(0), "00:00")
  assert.equal(formatMinuteOfDay(9 * 60 + 30), "09:30")
  assert.equal(formatMinuteOfDay(23 * 60 + 59), "23:59")
  assert.equal(formatMinuteOfDay(-1), "--:--")
  assert.equal(formatMinuteOfDay(1440), "--:--")

  assert.equal(parseMinuteOfDay("00:00"), 0)
  assert.equal(parseMinuteOfDay("09:30"), 570)
  assert.equal(parseMinuteOfDay("23:59"), 1439)
  assert.equal(parseMinuteOfDay("24:00"), null)
  assert.equal(parseMinuteOfDay("12:60"), null)
  assert.equal(parseMinuteOfDay("bad"), null)
})

test("day-window validation and formatting require start <= end inside a single local day", () => {
  assert.equal(isValidDayWindow(570, 1170), true)
  assert.equal(isValidDayWindow(570, 570), true)
  assert.equal(isValidDayWindow(1170, 570), false)
  assert.equal(isValidDayWindow(0, 1440), false)
  assert.equal(isValidDayWindow(null, 1000), false)

  assert.equal(formatDayWindow({ start_minute: 570, end_minute: 1170 }), "09:30–19:30")
  assert.equal(formatDayWindow({ start_minute: 570, end_minute: 570 }), "09:30–09:30")
  assert.equal(formatDayWindow({ start_minute: 1170, end_minute: 570 }), null)
  assert.equal(formatDayWindow(null), null)
})

test("work location and department chain formatters normalize segments and cap depth", () => {
  assert.equal(
    formatWorkLocation({ city: "Hangzhou", region: "Zhejiang", country_code: "CN", site: "Bldg A" }),
    "Hangzhou, Zhejiang, CN, Bldg A",
  )
  assert.equal(formatWorkLocation({ city: "Hangzhou", region: null, country_code: null, site: " " }), "Hangzhou")
  assert.equal(formatWorkLocation(null), "")

  assert.equal(formatDeptChain(["Platform", " Runtime ", ""]), "Platform › Runtime")
  assert.deepEqual(parseDeptChainInput("Platform / Core › Runtime, Infra"), ["Platform", "Core", "Runtime", "Infra"])
  assert.equal(
    parseDeptChainInput("a / b / c / d / e / f / g / h / i / j").length,
    PROFILE_DEPT_CHAIN_MAX_DEPTH,
  )
})

test("language share parsing accepts explicit percentages or codes and rejects mixed or out-of-range input", () => {
  assert.deepEqual(parseLanguageSharesInput("zh 70%, en 30%"), [
    { code: "zh", share_pct: 70, message_count: 0 },
    { code: "en", share_pct: 30, message_count: 0 },
  ])
  assert.deepEqual(parseLanguageSharesInput("zh, en, ja"), [
    { code: "zh", share_pct: 34, message_count: 0 },
    { code: "en", share_pct: 33, message_count: 0 },
    { code: "ja", share_pct: 33, message_count: 0 },
  ])
  assert.equal(formatLanguageSharesInput([{ code: "zh", share_pct: 70, message_count: 5 }, { code: "en", share_pct: 30, message_count: 2 }]), "zh 70%, en 30%")
  assert.equal(parseLanguageSharesInput("zh 70%, en"), null)
  assert.equal(parseLanguageSharesInput("zh 101%"), null)
  assert.equal(parseLanguageSharesInput("zh, zh"), null)
  assert.equal(parseLanguageSharesInput("a, b, c, d, e, f"), null)
  assert.equal(parseLanguageSharesInput("   "), null)
})

test("synthesized line visual classification separates owner_edited, owner_written, provisional and pending proposals", () => {
  assert.deepEqual(
    classifyLineVisual({ origin_class: "implicit_pattern", status: "provisional", pinned: false, pending_proposals: [] }),
    { visualClass: "synthesized", isOwnerControlled: false, provisional: true, pinned: false, hasPendingProposals: false },
  )
  assert.deepEqual(
    classifyLineVisual({ origin_class: "owner_explicit", status: "confirmed", pinned: true, pending_proposals: [] }),
    { visualClass: "owner_written", isOwnerControlled: true, provisional: false, pinned: true, hasPendingProposals: false },
  )
  assert.deepEqual(
    classifyLineVisual({ origin_class: "owner_file", status: "confirmed", pinned: false, pending_proposals: [] }),
    { visualClass: "owner_written", isOwnerControlled: true, provisional: false, pinned: false, hasPendingProposals: false },
  )
  assert.deepEqual(
    classifyLineVisual({
      origin_class: "owner_edited",
      status: "confirmed",
      pinned: true,
      pending_proposals: [{ id: "rev1", entry_id: "e1", op: "propose", status: "proposed", actor: "synthesis", before_block: "a", after_block: "b", reason: "update", created_at: 1 }],
    }),
    { visualClass: "owner_edited", isOwnerControlled: true, provisional: false, pinned: true, hasPendingProposals: true },
  )
})

test("excerpt truncation collapses whitespace and preserves bound", () => {
  assert.equal(truncateExcerpt("  hello\n\tworld  ", 20), "hello world")
  assert.equal(truncateExcerpt("a".repeat(25), 10), "aaaaaaaaa…")
})
