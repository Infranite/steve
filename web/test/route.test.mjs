import assert from "node:assert/strict"
import { test } from "node:test"

function createBrowserEnv(initialHash = "#/") {
  const target = new EventTarget()
  const registeredHashchange = []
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
    addEventListener(type, fn, opts) {
      const capture = typeof opts === "boolean" ? opts : Boolean(opts?.capture)
      if (type === "hashchange") registeredHashchange.push({ fn, capture })
      target.addEventListener(type, fn, opts)
    },
    removeEventListener(type, fn, opts) {
      target.removeEventListener(type, fn, opts)
    },
    dispatchEvent(ev) {
      return target.dispatchEvent(ev)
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
    target.dispatchEvent(new Event("hashchange"))
  }

  return {
    locationObj,
    historyObj,
    windowObj,
    sessionStorageObj,
    registeredHashchange,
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

  assert.equal(env.registeredHashchange.length, 1, "only route.ts registers a window hashchange listener")
  assert.equal(env.registeredHashchange[0].fn, routeMod.handleHashChange)
  assert.equal(env.registeredHashchange[0].capture, true)

  let unsubRoute = () => {}
  let unsubArrival = () => {}
  try {
    routeMod.syncRouteHashForTest()
    let notifications = 0
    unsubRoute = routeMod.subscribeRoute(() => {
      notifications += 1
    })
    let arrivals = 0
    unsubArrival = hubMod.onArrival(() => {
      arrivals += 1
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
    assert.equal(arrivals, 1)
    hubMod.dropPairRequest()

    // 2. Allowed hashchange to #/?hubs=... strips carried list before updating routeHash.
    env.dispatchHashChange("#/?hubs=%5B%5B%22http%3A%2F%2Fa%3A1%22%5D%5D")
    assert.equal(env.locationObj.hash, "#/")
    assert.equal(routeMod.getRouteHash(), "#/")
    assert.deepEqual(hubMod.hubsOffer(), [{ url: "http://a:1" }])
    assert.equal(notifications, 2)
    assert.equal(arrivals, 3)
    hubMod.answerOffer(false)

    // 3. Declined hashchange stops propagation, restores location.hash without intermediate arrival stripping,
    //    leaves pairing/hubs payloads unconsumed, and does NOT notify route or arrival subscribers.
    env.dispatchHashChange("#/settings/devices")
    assert.equal(routeMod.getRouteHash(), "#/settings/devices")
    assert.equal(notifications, 3)

    let downstreamCalls = 0
    const downstreamListener = () => {
      downstreamCalls += 1
    }
    env.windowObj.addEventListener("hashchange", downstreamListener)
    try {
      const arrivalsBeforeDecline = arrivals
      env.replaceCalls.length = 0
      hubMod.setHubNavigationGuard(() => false)

      env.dispatchHashChange(`#/pair?v=1&code=${code}&lan=http%3A%2F%2F192.168.1.25%3A8440`)
      assert.equal(env.locationObj.hash, "#/settings/devices")
      assert.equal(routeMod.getRouteHash(), "#/settings/devices")
      assert.equal(hubMod.pairRequest(), null, "declined navigation must not consume pairing arrival payload")
      assert.equal(arrivals, arrivalsBeforeDecline, "declined pairing navigation must not notify arrival listeners")
      assert.deepEqual(env.replaceCalls, ["/#/settings/devices"])
      assert.equal(notifications, 3)
      assert.equal(downstreamCalls, 0, "stopImmediatePropagation blocks downstream window listeners")

      env.replaceCalls.length = 0
      env.dispatchHashChange("#/?hubs=%5B%5B%22http%3A%2F%2Fb%3A2%22%5D%5D")
      assert.equal(env.locationObj.hash, "#/settings/devices")
      assert.equal(routeMod.getRouteHash(), "#/settings/devices")
      assert.deepEqual(hubMod.hubsOffer(), [], "declined navigation must not consume hubs offer payload")
      assert.equal(arrivals, arrivalsBeforeDecline, "declined hubs navigation must not notify arrival listeners")
      assert.deepEqual(env.replaceCalls, ["/#/settings/devices"])
      assert.equal(notifications, 3)
      assert.equal(downstreamCalls, 0)
    } finally {
      env.windowObj.removeEventListener("hashchange", downstreamListener)
    }

    // 4. Silent replaceRoute("#/settings/mydevices") updates both location.hash and routeHash and notifies
    //    subscribers without invoking the navigation guard.
    let guardCallsBeforeReplace = 0
    hubMod.setHubNavigationGuard(() => {
      guardCallsBeforeReplace += 1
      return true
    })
    env.dispatchHashChange("#/settings/health")
    assert.equal(guardCallsBeforeReplace, 1)
    assert.equal(notifications, 4)

    routeMod.replaceRoute("#/settings/mydevices")
    assert.equal(guardCallsBeforeReplace, 1, "replaceRoute does not re-trigger navigation guard")
    assert.equal(env.locationObj.hash, "#/settings/mydevices")
    assert.equal(routeMod.getRouteHash(), "#/settings/mydevices")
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
    unsubRoute()
    unsubArrival()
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
