import assert from "node:assert/strict"
import { test } from "node:test"
import {
  COMMON_TIMEZONES,
  isValidIanaTimezone,
  sameClockNow,
  shouldShowCalendarZoneBadge,
  shouldSuggestBrowserTimezone,
  timezoneSelectOptions,
} from "../src/timezone-model.ts"

const NOON_UTC = Date.parse("2026-06-15T12:00:00Z")

test("IANA timezone validation rejects empty, system, offsets, and unknown zones", () => {
  for (const ok of ["UTC", "Asia/Shanghai", "America/New_York", "Europe/London", "Asia/Ho_Chi_Minh"]) {
    assert.equal(isValidIanaTimezone(ok), true, `expected valid: ${ok}`)
  }
  for (const bad of ["", "   ", "system", "SYSTEM", "+08:00", "-05:00", "Mars/Base", "UTC+8"]) {
    assert.equal(isValidIanaTimezone(bad), false, `expected invalid: ${bad}`)
  }
})

test("new user following Hub in Shanghai sees no browser suggestion or calendar badge when browser is Shanghai", () => {
  const tz = { explicit: null, effective: "Asia/Shanghai", hub: "Asia/Shanghai", source: "hub" }
  assert.equal(shouldSuggestBrowserTimezone(tz, "Asia/Shanghai", NOON_UTC), null)
  assert.equal(shouldSuggestBrowserTimezone(tz, "Asia/Taipei", NOON_UTC), null) // same UTC+8 wall clock
  assert.equal(shouldShowCalendarZoneBadge(tz.effective, "Asia/Shanghai", NOON_UTC), false)
})

test("explicit UTC is preserved and triggers both browser suggestion and calendar badge when browser differs", () => {
  const tz = { explicit: "UTC", effective: "UTC", hub: "Asia/Shanghai", source: "user" }
  assert.equal(shouldSuggestBrowserTimezone(tz, "Asia/Shanghai", NOON_UTC), "Asia/Shanghai")
  assert.equal(shouldShowCalendarZoneBadge(tz.effective, "Asia/Shanghai", NOON_UTC), true)
  // When browser itself is UTC, neither banner nor suggestion appears.
  assert.equal(shouldSuggestBrowserTimezone(tz, "UTC", NOON_UTC), null)
  assert.equal(shouldShowCalendarZoneBadge(tz.effective, "UTC", NOON_UTC), false)
})

test("browser timezone differing from Hub timezone offers one-click switch and shows calendar badge", () => {
  const tz = { explicit: null, effective: "Asia/Shanghai", hub: "Asia/Shanghai", source: "hub" }
  assert.equal(shouldSuggestBrowserTimezone(tz, "America/Los_Angeles", NOON_UTC), "America/Los_Angeles")
  assert.equal(shouldShowCalendarZoneBadge(tz.effective, "America/Los_Angeles", NOON_UTC), true)
  assert.equal(sameClockNow("Asia/Shanghai", "America/Los_Angeles", NOON_UTC), false)
})

test("timezoneSelectOptions deduplicates and prioritizes explicit, Hub, and browser zones", () => {
  const tz = { explicit: "Asia/Ho_Chi_Minh", effective: "Asia/Ho_Chi_Minh", hub: "Asia/Shanghai", source: "user" }
  const opts = timezoneSelectOptions(tz, "America/New_York")
  assert.equal(opts[0], "Asia/Ho_Chi_Minh")
  assert.equal(opts[1], "Asia/Shanghai")
  assert.equal(opts[2], "America/New_York")
  assert.equal(new Set(opts).size, opts.length)
  for (const common of COMMON_TIMEZONES) {
    assert.ok(opts.includes(common), `missing common timezone ${common}`)
  }
})
