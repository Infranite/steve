import assert from "node:assert/strict"
import { test } from "node:test"
import { LIVE_CLOCK_TICK_MS, subscribeLiveClock } from "../src/lib/use-now.ts"

test("LIVE_CLOCK_TICK_MS is explicit 1s cadence and subscribeLiveClock handles visibilitychange and cleanup", () => {
  assert.equal(LIVE_CLOCK_TICK_MS, 1_000)

  let nextTimerId = 1
  const timers = new Map()
  const listeners = new Map()
  const doc = {
    hidden: false,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type).add(fn)
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn)
    },
  }
  const env = {
    doc,
    setInterval(fn, ms) {
      assert.equal(ms, LIVE_CLOCK_TICK_MS)
      const id = nextTimerId++
      timers.set(id, fn)
      return id
    },
    clearInterval(id) {
      timers.delete(id)
    },
  }

  let ticksA = 0
  let ticksB = 0
  const unsubA = subscribeLiveClock(() => { ticksA += 1 }, env)
  const unsubB = subscribeLiveClock(() => { ticksB += 1 }, env)
  assert.equal(timers.size, 1, "multiple subscribers share one interval")
  assert.equal(listeners.get("visibilitychange")?.size, 1, "shared visibilitychange listener attached once")

  for (const fn of timers.values()) fn()
  assert.equal(ticksA, 1)
  assert.equal(ticksB, 1)

  // Hiding the page clears the active interval so background tabs do no work.
  doc.hidden = true
  for (const fn of listeners.get("visibilitychange") ?? []) fn()
  assert.equal(timers.size, 0, "hidden page stops interval")

  // Returning to foreground fires subscribers immediately and restarts the interval.
  doc.hidden = false
  for (const fn of listeners.get("visibilitychange") ?? []) fn()
  assert.equal(ticksA, 2)
  assert.equal(ticksB, 2)
  assert.equal(timers.size, 1, "visible page resumes interval")

  // Unsubscribing one keeps ticker alive; unsubscribing the last cleans up timer and listener.
  unsubA()
  assert.equal(timers.size, 1)
  assert.equal(listeners.get("visibilitychange")?.size, 1)

  unsubB()
  assert.equal(timers.size, 0, "last unsubscribe clears interval")
  assert.equal(listeners.get("visibilitychange")?.size ?? 0, 0, "last unsubscribe removes visibilitychange listener")
})
