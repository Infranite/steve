// Every web/test/*.browser.mjs file must be owned by either SMOKE or EXTENDED in browser-smoke.mjs.
// No unmaintained manual-only third tier is allowed, and EXTENDED shards must stay balanced by measured duration.
import assert from "node:assert/strict"
import { readdirSync, readFileSync } from "node:fs"
import test from "node:test"
import { fileURLToPath } from "node:url"
import {
  CI_SMOKE_THRESHOLD_S,
  DEFAULT_SHARD_WEIGHT_S,
  EXTENDED,
  EXTENDED_SHARDS,
  EXTENDED_WEIGHT_S,
  MAX_SHARD_IMBALANCE_S,
  parseShard,
  selectShard,
  SMOKE,
  weightOf,
} from "./browser-smoke.mjs"

const byCodeUnit = (a, b) => (a < b ? -1 : a > b ? 1 : 0)

test("every browser test is listed exactly once in SMOKE or EXTENDED and both tiers stay sorted", () => {
  const dir = fileURLToPath(new URL(".", import.meta.url))
  const files = readdirSync(dir)
    .filter((name) => name.endsWith(".browser.mjs"))
    .map((name) => name.slice(0, -".browser.mjs".length))
    .sort(byCodeUnit)

  const smokeSet = new Set(SMOKE)
  const extendedSet = new Set(EXTENDED)
  assert.equal(smokeSet.size, SMOKE.length, "SMOKE must not contain duplicates")
  assert.equal(extendedSet.size, EXTENDED.length, "EXTENDED must not contain duplicates")
  assert.deepEqual([...SMOKE], [...SMOKE].sort(byCodeUnit), "SMOKE must stay alphabetically sorted")
  assert.deepEqual([...EXTENDED], [...EXTENDED].sort(byCodeUnit), "EXTENDED must stay alphabetically sorted")

  const overlap = SMOKE.filter((name) => extendedSet.has(name))
  assert.deepEqual(overlap, [], "a browser test cannot belong to both SMOKE and EXTENDED")

  const listed = [...SMOKE, ...EXTENDED].sort(byCodeUnit)
  const unlisted = files.filter((name) => !smokeSet.has(name) && !extendedSet.has(name))
  const missing = listed.filter((name) => !files.includes(name))
  assert.deepEqual(unlisted, [], "unlisted browser tests are forbidden (add to SMOKE or EXTENDED, or delete)")
  assert.deepEqual(missing, [], "browser-smoke.mjs references missing *.browser.mjs files")
})

test("EXTENDED_WEIGHT_S defines valid positive weights for every EXTENDED test and weightOf validates inputs", () => {
  const weightKeys = Object.keys(EXTENDED_WEIGHT_S)
  assert.deepEqual(weightKeys, [...EXTENDED], "EXTENDED_WEIGHT_S keys must match EXTENDED exactly")
  for (const name of EXTENDED) {
    const w = EXTENDED_WEIGHT_S[name]
    assert.ok(typeof w === "number" && Number.isFinite(w) && w > 0, `invalid weight for "${name}": ${w}`)
    assert.equal(weightOf(name), w)
  }
  assert.ok(Number.isFinite(DEFAULT_SHARD_WEIGHT_S) && DEFAULT_SHARD_WEIGHT_S > 0)
  assert.equal(weightOf("unlisted-synthetic-test"), DEFAULT_SHARD_WEIGHT_S)
  for (const bad of [0, -5, Number.NaN, Number.POSITIVE_INFINITY, "42"]) {
    assert.throws(() => weightOf("bad", { bad }), `invalid weight ${String(bad)} must throw`)
  }
})

test("EXTENDED sharding balances measured duration weights, covers every test once, and matches CI workflow", () => {
  assert.ok(Number.isInteger(CI_SMOKE_THRESHOLD_S) && CI_SMOKE_THRESHOLD_S > 0)
  assert.ok(Number.isInteger(EXTENDED_SHARDS) && EXTENDED_SHARDS >= 1)
  assert.ok(Number.isFinite(MAX_SHARD_IMBALANCE_S) && MAX_SHARD_IMBALANCE_S > 0)

  const shards = Array.from({ length: EXTENDED_SHARDS }, (_, i) => selectShard(EXTENDED, i + 1, EXTENDED_SHARDS))
  assert.deepEqual(shards.flat().sort(byCodeUnit), [...EXTENDED].sort(byCodeUnit), "shards must cover EXTENDED exactly once")

  const loads = shards.map((shard) => shard.reduce((sum, name) => sum + weightOf(name), 0))
  const skew = Math.max(...loads) - Math.min(...loads)
  assert.ok(
    skew < MAX_SHARD_IMBALANCE_S,
    `EXTENDED shard duration skew must stay < ${MAX_SHARD_IMBALANCE_S}s (got ${skew.toFixed(1)}s across ${loads.map((x) => x.toFixed(1)).join("s vs ")}s)`,
  )

  // Each shard must run heaviest tests first so the parallel worker pool avoids end-of-run stragglers.
  for (const [idx, shard] of shards.entries()) {
    for (let i = 1; i < shard.length; i++) {
      assert.ok(
        weightOf(shard[i - 1]) >= weightOf(shard[i]),
        `shard ${idx + 1}/${EXTENDED_SHARDS} must stay ordered heaviest-first (${shard[i - 1]} before ${shard[i]})`,
      )
    }
  }

  // Sharding is deterministic and independent of input array order.
  const reversed = [...EXTENDED].reverse()
  for (let i = 1; i <= EXTENDED_SHARDS; i++) {
    assert.deepEqual(selectShard(reversed, i, EXTENDED_SHARDS), shards[i - 1])
  }

  // Synthetic LPT packing proof: skewed durations pack tightly rather than bunching heavy tests on odd/even indices.
  const synthetic = ["a", "b", "c", "d", "e", "f"]
  const syntheticWeights = { a: 140, b: 100, c: 90, d: 70, e: 60, f: 50 }
  const s1 = selectShard(synthetic, 1, 2, syntheticWeights)
  const s2 = selectShard(synthetic, 2, 2, syntheticWeights)
  assert.deepEqual(s1, ["a", "d", "f"])
  assert.deepEqual(s2, ["b", "c", "e"])
  assert.equal(selectShard(synthetic, 1, 1, syntheticWeights).length, synthetic.length)

  assert.deepEqual(parseShard("1/2"), { index: 1, total: 2 })
  for (const bad of ["0/2", "3/2", "1/0", "abc", "1/2/3"]) {
    assert.throws(() => parseShard(bad), `invalid shard spec "${bad}" must throw`)
  }
  for (const [idx, tot] of [[0, 2], [3, 2], [1, 0], [1.5, 2]]) {
    assert.throws(() => selectShard(synthetic, idx, tot, syntheticWeights), `invalid shard range ${idx}/${tot} must throw`)
  }

  const ci = readFileSync(fileURLToPath(new URL("../../.github/workflows/ci.yml", import.meta.url)), "utf8")
  const expectedShards = Array.from({ length: EXTENDED_SHARDS }, (_, i) => i + 1).join(", ")
  assert.match(ci, new RegExp(`shard:\\s*\\[${expectedShards}\\]`), "ci.yml browser-extended matrix must list 1..EXTENDED_SHARDS")
  assert.match(ci, new RegExp(`shards:\\s*\\[${EXTENDED_SHARDS}\\]`), "ci.yml browser-extended matrix shards count must match EXTENDED_SHARDS")
})
