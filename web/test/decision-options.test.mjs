import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync } from "node:fs"

const { OPTION_IDS, WITH_WORDS, WORDS_OPTIONS, hasOptionIds, optionKey } = await import("../src/decision-options.ts")
const { default: i18n } = await import("../src/i18n/index.ts")
const { decisionText, formatProjectNodeName, projectNodeAccessReasonText } = await import("../src/i18n/decision.ts")
const zh = (await import("../src/i18n/locales/zh-CN/index.ts")).default
const en = (await import("../src/i18n/locales/en/index.ts")).default

async function inLang(lang, fn) {
  const prev = i18n.language
  await i18n.changeLanguage(lang)
  try {
    return await fn()
  } finally {
    await i18n.changeLanguage(prev)
  }
}

/* the Hub's channel decisions: every option list it opens a `chan_message` decision with */
const CHANNEL_SOURCES = ["respond.rs", "outbound.rs"].map((f) => readFileSync(new URL(`../../hub-rs/crates/steve-channels/src/${f}`, import.meta.url), "utf8"))
function hubChannelOptions() {
  const src = CHANNEL_SOURCES.join("\n")
  const consts = Object.fromEntries([...src.matchAll(/pub const (\w+): &str = "([^"]*)";/g)].map((m) => [m[1], m[2]]))
  const lists = [...src.matchAll(/pub const (\w+_OPTIONS): \[&str; \d+\] = \[([^\]]*)\];/g)]
  assert.ok(lists.length >= 6, `found the Hub's option lists: ${lists.map((m) => m[1])}`)
  return new Map(lists.map((m) => [m[1], m[2].split(",").map((x) => x.trim()).filter(Boolean).map((x) => {
    const q = /^"([^"]*)"$/.exec(x)
    if (q) return q[1]
    assert.ok(x in consts, `${m[1]}: ${x} is a string constant`)
    return consts[x]
  })]))
}
const label = (lang, key) => {
  const [ns, path] = key.split(":")
  return path.split(".").reduce((o, k) => o?.[k], lang[ns])
}

test("every option of a channel decision has a label in zh-CN and en", () => {
  const lists = hubChannelOptions()
  for (const name of ["HANDOFF_OPTIONS", "HANDOFF_NO_DRAFT_OPTIONS", "DRAFT_OPTIONS", "REWRITE_OPTIONS", "FAIL_OPTIONS", "UNKNOWN_OPTIONS", "BLOCKED_OPTIONS"]) assert.ok(lists.has(name), name)
  for (const [name, ids] of lists) for (const id of ids) {
    const key = optionKey("chan_message", id)
    assert.ok(key, `${name}: "${id}" is listed in decision-options.ts`)
    for (const [lang, l] of [["zh-CN", zh], ["en", en]]) {
      const s = label(l, key)
      assert.equal(typeof s, "string", `${lang} ${key}`)
      assert.ok(s.trim() && s !== id, `${lang} ${key} is words, not the id: ${s}`)
    }
  }
})

test("every listed option id has its label in both languages", () => {
  for (const [subject, ids] of Object.entries(OPTION_IDS)) for (const id of ids)
    for (const l of [zh, en]) assert.ok(label(l, optionKey(subject, id))?.trim(), `${subject}.${id}`)
})

test("a message handed over to you: send the draft, tell it how to reply, send your words, an item, leave it", () => {
  const lists = hubChannelOptions()
  assert.deepEqual(lists.get("HANDOFF_OPTIONS"), ["send_draft", "instruct", "verbatim", "to_item", "done"])
  assert.deepEqual(lists.get("HANDOFF_NO_DRAFT_OPTIONS"), ["instruct", "verbatim", "to_item", "done"])
  /* how to reply is the field; your words as they are go with their own button */
  assert.ok(lists.get("HANDOFF_OPTIONS").includes(WORDS_OPTIONS.chan_message[0]))
  assert.deepEqual(WITH_WORDS.chan_message, ["verbatim"])
  const zhOf = (id) => label(zh, optionKey("chan_message", id))
  assert.deepEqual(["send_draft", "instruct", "verbatim", "to_item", "done"].map(zhOf), ["发这条草稿", "告诉它怎么回", "按原文发", "转事项", "不用管"])
  assert.equal(label(en, optionKey("chan_message", "to_item")), "Make it an item")
})

test("options of other subjects stay words of their own", () => {
  assert.equal(hasOptionIds("chan_message"), true)
  assert.equal(hasOptionIds("wf_run"), true)
  for (const s of ["design_implementation", "flow_step", "toString", "__proto__", ""]) assert.equal(hasOptionIds(s), false, s)
  assert.equal(optionKey("flow_step", "done"), undefined)
  assert.equal(optionKey("chan_message", "answer"), undefined)
})

test("every WfDecisionChoice in workflow_run.rs has a label in zh-CN and en", () => {
  const src = readFileSync(new URL("../../hub-rs/crates/steve-core/src/workflow_run.rs", import.meta.url), "utf8")
  const block = /impl WfDecisionChoice \{[\s\S]*?pub const fn as_str\(self\) -> &'static str \{([\s\S]*?)\n    \}/.exec(src)
  assert.ok(block, "found WfDecisionChoice::as_str")
  const ids = [...block[1].matchAll(/Self::\w+\s*=>\s*"([^"]+)"/g)].map((m) => m[1])
  assert.ok(ids.length >= 5, `found WfDecisionChoice variants: ${ids}`)
  for (const id of ids) {
    const key = optionKey("wf_run", id)
    assert.ok(key, `wf_run option "${id}" is listed in decision-options.ts`)
    for (const [lang, l] of [["zh-CN", zh], ["en", en]]) {
      const s = label(l, key)
      assert.equal(typeof s, "string", `${lang} ${key}`)
      assert.ok(s.trim() && s !== id, `${lang} ${key} is words, not the id: ${s}`)
      const decidedKey = `core:decided.wf_run.${id}`
      const decidedStr = label(l, decidedKey)
      assert.equal(typeof decidedStr, "string", `${lang} ${decidedKey}`)
      assert.ok(decidedStr.trim(), `${lang} ${decidedKey}`)
    }
  }
})

test("every project node alert and proposal option in steve-types has a label in zh-CN and en", () => {
  const src = readFileSync(new URL("../../hub-rs/crates/steve-types/src/projects.rs", import.meta.url), "utf8")
  for (const [constName, subject] of [
    ["PROJECT_NODE_ACCESS_ALERT_OPTIONS", "project_node_access_alert"],
    ["PROJECT_NODE_BINDING_PROPOSAL_OPTIONS", "project_node_binding_proposal"],
  ]) {
    const m = new RegExp(`pub const ${constName}: \\[&str; \\d+\\] = \\[([^\\]]*)\\];`).exec(src)
    assert.ok(m, `found ${constName} in steve-types/src/projects.rs`)
    const ids = m[1].split(",").map((x) => x.trim().replace(/^"|"$/g, "")).filter(Boolean)
    assert.ok(ids.length >= 2, `${constName} options: ${ids}`)
    assert.equal(hasOptionIds(subject), true, `${subject} is registered in OPTION_IDS`)
    assert.deepEqual([...OPTION_IDS[subject]], ids, `${subject} OPTION_IDS matches Rust constants`)
    for (const id of ids) {
      const key = optionKey(subject, id)
      assert.ok(key, `${subject} option "${id}" is listed in decision-options.ts`)
      for (const [lang, l] of [["zh-CN", zh], ["en", en]]) {
        const s = label(l, key)
        assert.equal(typeof s, "string", `${lang} ${key}`)
        assert.ok(s.trim() && s !== id, `${lang} ${key} is words, not the id: ${s}`)
        const decidedKey = `core:decided.${subject}.${id}`
        const decidedStr = label(l, decidedKey)
        assert.equal(typeof decidedStr, "string", `${lang} ${decidedKey}`)
        assert.ok(decidedStr.trim(), `${lang} ${decidedKey}`)
      }
    }
  }
})

test("project node alert & proposal copy localizes every reason without raw enums or Hub", async () => {
  const reasonSrc = readFileSync(new URL("../src/gen/ProjectNodeAccessReason.ts", import.meta.url), "utf8")
  const reasons = [...reasonSrc.matchAll(/"([a-z_]+)"/g)].map((m) => m[1])
  assert.ok(reasons.includes("invalid_target"), `found reasons: ${reasons}`)
  assert.equal(reasons.length, 14, `expected 14 access reasons, got ${reasons.length}`)

  for (const [lang, expectedLocal] of [["zh-CN", "本机"], ["en", "This machine"]]) {
    await inLang(lang, () => {
      assert.equal(formatProjectNodeName("local", "Hub"), expectedLocal)
      assert.equal(formatProjectNodeName("nod_dev", "BuildRunner"), "BuildRunner")

      for (const reason of reasons) {
        const reasonLabel = projectNodeAccessReasonText(reason)
        assert.ok(reasonLabel.trim(), `${lang} ${reason} label non-empty`)
        assert.ok(!reasonLabel.includes(reason), `${lang} ${reason} must not echo raw enum: ${reasonLabel}`)

        const alertText = decisionText({
          kind: "key",
          template: {
            code: "project_node_access_alert",
            project_id: "prj_1",
            project_name: "Payments",
            node_id: "local",
            node_name: "local",
            mode: "directory",
            path: "/srv/work/payments",
            reason,
            detail: null,
          },
        })
        assert.ok(alertText.includes(expectedLocal), `${lang} alert uses localized local name: ${alertText}`)
        assert.ok(!alertText.includes("Hub"), `${lang} alert must not leak Hub: ${alertText}`)
        assert.ok(!alertText.includes(reason), `${lang} alert must not leak raw enum ${reason}: ${alertText}`)
      }

      const authText = decisionText({
        kind: "key",
        template: {
          code: "project_node_access_alert",
          project_id: "prj_1",
          project_name: "Payments",
          node_id: "nod_1",
          node_name: "MacStudio",
          mode: "directory",
          path: "/srv/work/payments",
          reason: "node_unauthorized",
          detail: null,
        },
      })
      const outdatedText = decisionText({
        kind: "key",
        template: {
          code: "project_node_access_alert",
          project_id: "prj_1",
          project_name: "Payments",
          node_id: "nod_1",
          node_name: "MacStudio",
          mode: "directory",
          path: "/srv/work/payments",
          reason: "unsupported_node",
          detail: null,
        },
      })
      const timeoutText = decisionText({
        kind: "key",
        template: {
          code: "project_node_access_alert",
          project_id: "prj_1",
          project_name: "Payments",
          node_id: "nod_1",
          node_name: "MacStudio",
          mode: "directory",
          path: "/srv/work/payments",
          reason: "timeout",
          detail: null,
        },
      })
      assert.notEqual(authText, outdatedText)
      assert.notEqual(outdatedText, timeoutText)

      const propText = decisionText({
        kind: "key",
        template: {
          code: "project_node_binding_proposal",
          project_id: "prj_1",
          project_name: "Payments",
          node_id: "local",
          node_name: "local",
          mode: "directory",
          path: "/srv/work/payments",
          proposed_by: "bot:steve",
          reason: "Attach local checkout",
          last_error: "outside_roots",
        },
      })
      assert.ok(propText.includes(expectedLocal), `${lang} proposal uses localized local name: ${propText}`)
      assert.ok(!propText.includes("Hub"))
    })
  }
})

test("every UnpushedCommitsChoice in item_delivery.rs has a label in zh-CN and en", () => {
  const src = readFileSync(new URL("../../hub-rs/crates/steve-types/src/item_delivery.rs", import.meta.url), "utf8")
  const block = /impl UnpushedCommitsChoice \{[\s\S]*?pub const fn as_str\(self\) -> &'static str \{([\s\S]*?)\n    \}/.exec(src)
  assert.ok(block, "found UnpushedCommitsChoice::as_str")
  const ids = [...block[1].matchAll(/Self::\w+\s*=>\s*"([^"]+)"/g)].map((m) => m[1])
  assert.deepEqual(ids, ["open_pr", "discard"])
  assert.deepEqual(WORDS_OPTIONS.unpushed_commits, ["discard"])
  for (const id of ids) {
    const key = optionKey("unpushed_commits", id)
    assert.ok(key, `unpushed_commits option "${id}" is listed in decision-options.ts`)
    for (const [lang, l] of [["zh-CN", zh], ["en", en]]) {
      const s = label(l, key)
      assert.equal(typeof s, "string", `${lang} ${key}`)
      assert.ok(s.trim() && s !== id, `${lang} ${key} is words, not the id: ${s}`)
      const decidedKey = `core:decided.unpushed_commits.${id}`
      const decidedStr = label(l, decidedKey)
      assert.equal(typeof decidedStr, "string", `${lang} ${decidedKey}`)
      assert.ok(decidedStr.trim(), `${lang} ${decidedKey}`)
    }
  }
})
