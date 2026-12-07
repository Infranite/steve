import assert from "node:assert/strict"
import { test } from "node:test"
import i18n from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"
import { safeCiHttpUrl } from "../src/thread/ci-failure-proposal-model.ts"

const inLang = async (lang, fn) => {
  const prev = i18n.language
  await i18n.changeLanguage(lang)
  try {
    return await fn()
  } finally {
    await i18n.changeLanguage(prev)
  }
}

test("decisionText formats item_proposal for single, folded, and CI-backed prompts in zh-CN and en", async () => {
  const basePrompt = {
    code: "item_proposal",
    path: "bot_notice",
    source_ref: {
      kind: "channel_space",
      connection_id: "con_1",
      adapter: "feishu_user",
      space_id: "spc_1",
    },
    source_label: "告警机器人",
    sender_name: "告警机器人",
    space_id: "spc_1",
    title: "Disk high on node-1",
    summary: "Disk usage >= 90%",
    link_host: "ops.example.com",
    recent: [
      {
        id: "cm_1",
        summary: "Disk high on node-1",
        url: "https://ops.example.com/alerts/1",
        at: 1_700_000_000_000,
      },
    ],
    total_count: 1,
    first_at: 1_700_000_000_000,
    last_at: 1_700_000_000_000,
    tier_decide: false,
    extra_options: [],
  }

  const zhSingle = decisionText({ kind: "key", template: basePrompt })
  assert.ok(zhSingle.includes("告警机器人"), zhSingle)
  assert.ok(zhSingle.includes("Disk high on node-1"), zhSingle)
  assert.ok(!zhSingle.includes("共 1 条"), zhSingle)

  const enSingle = await inLang("en", () => decisionText({ kind: "key", template: basePrompt }))
  assert.ok(enSingle.includes("From 告警机器人"), enSingle)
  assert.ok(enSingle.includes("Disk high on node-1"), enSingle)

  const foldedPrompt = { ...basePrompt, total_count: 7 }
  const zhFolded = decisionText({ kind: "key", template: foldedPrompt })
  assert.ok(zhFolded.includes("共 7 条"), zhFolded)

  const enFolded = await inLang("en", () => decisionText({ kind: "key", template: foldedPrompt }))
  assert.ok(enFolded.includes("7 items from"), enFolded)

  const ciPrompt = {
    ...basePrompt,
    path: "github_template",
    source_ref: {
      kind: "github_repo",
      connection_id: "con_gh",
      repo_id: "repo_1",
      repo_full_name: "acme/widget",
      event_type: "check_run",
    },
    source_label: "acme/widget",
    space_id: undefined,
    ci_failure: {
      repo: "acme/widget",
      target: { kind: "pull_request", number: 42, title: "Fix parser", branch: "feat/parser" },
      failed: [{ name: "rust-test", conclusion: "failure" }],
      category: "code_failure",
      suggested_action: "fix_code",
    },
  }
  const zhCi = decisionText({ kind: "key", template: ciPrompt })
  assert.ok(zhCi.includes("acme/widget") && zhCi.includes("PR #42") && zhCi.includes("rust-test"), zhCi)
})

test("safeCiHttpUrl rejects non-http protocols for item_proposal links", () => {
  assert.equal(safeCiHttpUrl("https://ops.example.com/alerts/1"), "https://ops.example.com/alerts/1")
  assert.equal(safeCiHttpUrl("javascript:alert(1)"), null)
  assert.equal(safeCiHttpUrl("data:text/html,hi"), null)
})
