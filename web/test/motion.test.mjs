import assert from "node:assert/strict"
import { test } from "node:test"
import {
  applyStoredLook,
  REDUCE_MOTION_STORAGE_KEY,
  readStoredReducedMotion,
  reducedMotion,
  setReducedMotion,
  subscribeReducedMotion,
  systemReducedMotion,
} from "../src/lib/motion.ts"

function withMockEnv({ matches = false, throwsOnStorage = false, initialRaw = null } = {}) {
  const prev = {
    window: globalThis.window,
    document: globalThis.document,
    localStorage: globalThis.localStorage,
  }
  const classes = new Set()
  const store = new Map()
  if (initialRaw !== null) store.set(REDUCE_MOTION_STORAGE_KEY, initialRaw)

  let mediaMatches = matches
  const mqListeners = new Set()
  const winListeners = new Map()

  const mq = {
    get matches() { return mediaMatches },
    media: "(prefers-reduced-motion: reduce)",
    addEventListener(type, fn) { if (type === "change") mqListeners.add(fn) },
    removeEventListener(type, fn) { if (type === "change") mqListeners.delete(fn) },
  }

  globalThis.document = {
    documentElement: {
      classList: {
        contains: (c) => classes.has(c),
        toggle: (c, force) => {
          const next = force === undefined ? !classes.has(c) : Boolean(force)
          if (next) classes.add(c)
          else classes.delete(c)
          return next
        },
        add: (c) => classes.add(c),
        remove: (c) => classes.delete(c),
      },
    },
  }
  globalThis.localStorage = {
    getItem(k) {
      if (throwsOnStorage) throw new Error("SecurityError")
      return store.has(k) ? store.get(k) : null
    },
    setItem(k, v) {
      if (throwsOnStorage) throw new Error("SecurityError")
      store.set(k, String(v))
    },
    removeItem(k) {
      if (throwsOnStorage) throw new Error("SecurityError")
      store.delete(k)
    },
  }
  globalThis.window = {
    matchMedia: () => mq,
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, new Set())
      winListeners.get(type).add(fn)
    },
    removeEventListener(type, fn) {
      winListeners.get(type)?.delete(fn)
    },
  }

  return {
    classes,
    store,
    setSystemMatches(next) {
      mediaMatches = next
      for (const fn of mqListeners) fn({ matches: next })
    },
    dispatchStorage(key, raw) {
      if (raw === null) store.delete(key)
      else store.set(key, raw)
      for (const fn of winListeners.get("storage") ?? []) fn({ key })
    },
    restore() {
      globalThis.window = prev.window
      globalThis.document = prev.document
      globalThis.localStorage = prev.localStorage
    },
  }
}

test("unset local preference follows OS prefers-reduced-motion and never writes localStorage", () => {
  const env = withMockEnv({ matches: false })
  try {
    applyStoredLook()
    assert.equal(readStoredReducedMotion(), null)
    assert.equal(systemReducedMotion(), false)
    assert.equal(reducedMotion(), false)
    assert.equal(env.classes.has("reduce-motion"), false)
    assert.equal(env.store.has(REDUCE_MOTION_STORAGE_KEY), false)

    let notifications = 0
    const unsub = subscribeReducedMotion(() => { notifications++ })
    env.setSystemMatches(true)
    assert.equal(reducedMotion(), true)
    assert.equal(notifications, 1)
    assert.equal(env.store.has(REDUCE_MOTION_STORAGE_KEY), false)

    env.setSystemMatches(false)
    assert.equal(reducedMotion(), false)
    assert.equal(notifications, 2)
    unsub()
  } finally {
    env.restore()
  }
})

test("explicit per-device true/false overrides OS and survives simulated reload", () => {
  const env = withMockEnv({ matches: false })
  try {
    setReducedMotion(true)
    assert.equal(readStoredReducedMotion(), true)
    assert.equal(reducedMotion(), true)
    assert.equal(env.classes.has("reduce-motion"), true)
    assert.equal(env.store.get(REDUCE_MOTION_STORAGE_KEY), JSON.stringify({ reduceMotion: true }))

    // Simulate reload: clear DOM class and re-apply stored local preference.
    env.classes.clear()
    applyStoredLook()
    assert.equal(env.classes.has("reduce-motion"), true)
    assert.equal(reducedMotion(), true)

    // Explicit false stays false even when OS prefers reduced motion.
    env.setSystemMatches(true)
    setReducedMotion(false)
    assert.equal(readStoredReducedMotion(), false)
    assert.equal(env.classes.has("reduce-motion"), false)
    assert.equal(reducedMotion(), false)
  } finally {
    env.restore()
  }
})

test("legacy string values and corrupt storage are treated as unset without compatibility bridge", () => {
  for (const raw of ['{"reduceMotion":"开"}', '{"reduceMotion":"关"}', "not-json"]) {
    const env = withMockEnv({ matches: true, initialRaw: raw })
    try {
      applyStoredLook()
      assert.equal(readStoredReducedMotion(), null, `legacy/corrupt ${raw} must be unset`)
      assert.equal(env.classes.has("reduce-motion"), false)
      assert.equal(reducedMotion(), true, "falls back to OS when unset")
    } finally {
      env.restore()
    }
  }
})

test("direct reduce-motion class on html and storage events update state safely", () => {
  const env = withMockEnv({ matches: false, throwsOnStorage: true })
  try {
    // Private-mode storage failure falls back to in-memory device state without throwing.
    setReducedMotion(true)
    assert.equal(readStoredReducedMotion(), true)
    assert.equal(reducedMotion(), true)
    setReducedMotion(false)
    assert.equal(readStoredReducedMotion(), false)
    assert.equal(reducedMotion(), false)
  } finally {
    env.restore()
  }

  const sync = withMockEnv({ matches: false })
  try {
    let seen = 0
    const unsub = subscribeReducedMotion(() => { seen++ })
    sync.dispatchStorage(REDUCE_MOTION_STORAGE_KEY, JSON.stringify({ reduceMotion: true }))
    assert.equal(seen, 1)
    assert.equal(sync.classes.has("reduce-motion"), true)
    assert.equal(reducedMotion(), true)
    sync.dispatchStorage(REDUCE_MOTION_STORAGE_KEY, JSON.stringify({ reduceMotion: false }))
    assert.equal(sync.classes.has("reduce-motion"), false)
    sync.classes.add("reduce-motion")
    assert.equal(reducedMotion(), true, "direct html.reduce-motion class remains respected")
    unsub()
  } finally {
    sync.restore()
  }
})
