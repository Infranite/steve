import assert from "node:assert/strict"
import { test } from "node:test"

function createBrowserEnv(initialHash = "#/") {
  const captureListeners = new Set()
  const bubbleListeners = new Set()
  const storage = new Map()
  const replaceCalls = []
  let curHash = initialHash

  const locationObj = {
    origin: "https://steve.example.com",
    pathname: "/",
    search: "",
    get hash() {
      return curHash
    },
    set hash(next) {
      curHash = next.startsWith("#") ? next : `#${next}`
    },
    get href() {
      return `${this.origin}${this.pathname}${this.search}${curHash}`
    },
  }

  const historyObj = {
    replaceState(_data, _unused, url) {
      const idx = String(url).indexOf("#")
      curHash = idx >= 0 ? String(url).slice(idx) : ""
      replaceCalls.push(String(url))
    },
  }

  const windowObj = {
    addEventListener(type, fn, capture = false) {
      if (type !== "hashchange") return
      ;(capture ? captureListeners : bubbleListeners).add(fn)
    },
    removeEventListener(type, fn, capture = false) {
      if (type !== "hashchange") return
      ;(capture ? captureListeners : bubbleListeners).delete(fn)
    },
  }

  const sessionStorageObj = {
    getItem(k) {
      return storage.get(k) ?? null
    },
    setItem(k, v) {
      storage.set(k, String(v))
    },
    removeItem(k) {
      storage.delete(k)
    },
  }

  function dispatchHashChange(nextHash) {
    locationObj.hash = nextHash
    let stopped = false
    const ev = {
      stopImmediatePropagation() {
        stopped = true
      },
    }
    for (const fn of captureListeners) {
      fn(ev)
      if (stopped) return
    }
    for (const fn of bubbleListeners) {
      fn(ev)
      if (stopped) return
    }
  }

  return {
    locationObj,
    historyObj,
    windowObj,
    sessionStorageObj,
    replaceCalls,
    dispatchHashChange,
  }
}

test("routeHash stays synchronized across arrival stripping, declined guards, and silent replaceRoute", async () => {
  const env = createBrowserEnv("#/")
  const prevWindow = globalThis.window
  const prevLocation = globalThis.location
  const prevHistory = globalThis.history
  const prevSessionStorage = globalThis.sessionStorage

  globalThis.window = env.windowObj
  globalThis.location = env.locationObj
  globalThis.history = env.historyObj
  globalThis.sessionStorage = env.sessionStorageObj

  const routeMod = await import("../src/route.ts")
  const hubMod = await import("../src/hub.ts")

  let unsub = () => {}
  try {
    routeMod.syncRouteHashForTest()
    let notifications = 0
    unsub = routeMod.subscribeRoute(() => {
      notifications += 1
    })

    // 1. Allowed hashchange to #/pair?code=... strips arrival BEFORE updating routeHash,
    //    never leaving pairing params in routeHash and calling guard exactly once.
    let guardCalls = 0
    hubMod.setHubNavigationGuard(() => {
      guardCalls += 1
      return true
    })
    const code = "stp_00112233445566778899aabbccddeeff"
    env.dispatchHashChange(`#/pair?v=1&code=${code}&lan=http%3A%2F%2F192.168.1.25%3A8440`)
    assert.equal(guardCalls, 1, "navigation guard runs once per hashchange")
    assert.equal(env.locationObj.hash, "#/")
    assert.equal(routeMod.getRouteHash(), "#/")
    assert.equal(hubMod.pairRequest()?.link?.code, code)
    assert.equal(notifications, 1)
    hubMod.dropPairRequest()

    // 2. Allowed hashchange to #/?hubs=... strips carried list before updating routeHash.
    env.dispatchHashChange("#/?hubs=%5B%5B%22http%3A%2F%2Fa%3A1%22%5D%5D")
    assert.equal(env.locationObj.hash, "#/")
    assert.equal(routeMod.getRouteHash(), "#/")
    assert.deepEqual(hubMod.hubsOffer(), [{ url: "http://a:1" }])
    assert.equal(notifications, 2)
    hubMod.answerOffer(false)

    // 3. Declined hashchange stops propagation, restores location.hash, does NOT strip arrival,
    //    and does NOT notify subscribers.
    env.dispatchHashChange("#/devices/hub")
    assert.equal(routeMod.getRouteHash(), "#/devices/hub")
    assert.equal(notifications, 3)

    hubMod.setHubNavigationGuard(() => false)
    env.dispatchHashChange(`#/pair?v=1&code=${code}&lan=http%3A%2F%2F192.168.1.25%3A8440`)
    assert.equal(env.locationObj.hash, "#/devices/hub")
    assert.equal(routeMod.getRouteHash(), "#/devices/hub")
    assert.equal(hubMod.pairRequest(), null, "declined navigation must not consume arrival payload")
    assert.equal(notifications, 3)

    // 4. Silent replaceRoute("#/devices") updates both location.hash and routeHash and notifies
    //    subscribers without invoking the navigation guard.
    let guardCallsBeforeReplace = 0
    hubMod.setHubNavigationGuard(() => {
      guardCallsBeforeReplace += 1
      return true
    })
    env.dispatchHashChange("#/devices/monitor")
    assert.equal(guardCallsBeforeReplace, 1)
    assert.equal(notifications, 4)

    routeMod.replaceRoute("#/devices")
    assert.equal(guardCallsBeforeReplace, 1, "replaceRoute does not re-trigger navigation guard")
    assert.equal(env.locationObj.hash, "#/devices")
    assert.equal(routeMod.getRouteHash(), "#/devices")
    assert.equal(notifications, 5)

    // 5. replaceRoute(..., { notify: false }) updates routeHash silently without notifying,
    //    and a subsequent declined navigation restores the updated routeHash.
    routeMod.replaceRoute("#/mail?view=sent", { notify: false })
    assert.equal(env.locationObj.hash, "#/mail?view=sent")
    assert.equal(routeMod.getRouteHash(), "#/mail?view=sent")
    assert.equal(notifications, 5)

    hubMod.setHubNavigationGuard(() => false)
    env.dispatchHashChange("#/settings")
    assert.equal(env.locationObj.hash, "#/mail?view=sent")
    assert.equal(routeMod.getRouteHash(), "#/mail?view=sent")
    assert.equal(notifications, 5)
  } finally {
    unsub()
    hubMod.setHubNavigationGuard(null)
    hubMod.dropPairRequest()
    hubMod.answerOffer(false)
    if (prevWindow === undefined) delete globalThis.window
    else globalThis.window = prevWindow
    if (prevLocation === undefined) delete globalThis.location
    else globalThis.location = prevLocation
    if (prevHistory === undefined) delete globalThis.history
    else globalThis.history = prevHistory
    if (prevSessionStorage === undefined) delete globalThis.sessionStorage
    else globalThis.sessionStorage = prevSessionStorage
  }
})
