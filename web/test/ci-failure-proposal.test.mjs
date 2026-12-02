import assert from "node:assert/strict"
import { test } from "node:test"
import * as i18n from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"
import { formatCiRawPayload, safeCiHttpUrl } from "../src/thread/ci-failure-proposal-model.ts"

const inLang = async (l, fn) => {
  await i18n.default.changeLanguage(l)
  try {
    return fn()
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
}

test("decisionText renders structured CI failure proposals as a readable sentence in zh-CN and en", async () => {
  const prSaid = {
    kind: "key",
    template: {
      code: "ci_failure_proposal",
      repo: "acme/widget",
      target: { kind: "pull_request", number: 42, title: "Fix parser", branch: "feat/parser" },
      head_sha: "0123456789abcdef",
      url: "https://github.com/acme/widget/pull/42",
      failed: [
        { name: "rust-test", conclusion: "failure", url: "https://github.com/acme/widget/runs/1" },
        { name: "web-check", conclusion: "failure" },
      ],
      category: "code_failure",
      suggested_action: "fix_code",
    },
  }

  const zhPr = decisionText(prSaid)
  assert.equal(
    zhPr,
    "acme/widget 的 PR #42 检查失败（rust-test、web-check），原因类别：代码或测试失败，建议排查并修复代码。",
  )
  assert.ok(!zhPr.includes("<<<"), "must never contain untrusted fence markers")
  assert.ok(!zhPr.includes("head_sha"), "headline must not dump raw JSON keys")

  const enPr = await inLang("en", () => decisionText(prSaid))
  assert.equal(
    enPr,
    "CI failed on acme/widget PR #42 (rust-test, web-check). Category: code or test failure. Suggested action: investigate and fix.",
  )

  const branchSaid = {
    kind: "key",
    template: {
      code: "ci_failure_proposal",
      repo: "org/service",
      target: { kind: "branch", name: "release/1.0" },
      failed: [
        { name: "build-linux", conclusion: "timed_out" },
        { name: "build-macos", conclusion: "timed_out" },
        { name: "lint", conclusion: "failure" },
        { name: "e2e", conclusion: "failure" },
      ],
      category: "infrastructure",
      suggested_action: "rerun_failed_jobs",
    },
  }

  const zhBranch = decisionText(branchSaid)
  assert.equal(
    zhBranch,
    "org/service 的 release/1.0 分支检查失败（build-linux、build-macos、lint 等共 4 项），原因类别：基础设施故障，建议重跑失败任务。",
  )

  const enBranch = await inLang("en", () => decisionText(branchSaid))
  assert.equal(
    enBranch,
    "CI failed on org/service branch release/1.0 (build-linux, build-macos, lint (4 total)). Category: infrastructure issue. Suggested action: re-run failed jobs.",
  )

  const unknownSaid = {
    kind: "key",
    template: {
      code: "ci_failure_proposal",
      repo: "org/app",
      target: { kind: "branch", name: "trunk" },
      failed: [],
      category: "unknown",
      suggested_action: "fix_code",
    },
  }
  assert.ok(decisionText(unknownSaid).includes("未具名检查"))
  assert.ok(decisionText(unknownSaid).includes("未知原因"))
})

test("safeCiHttpUrl rejects unsafe schemes and formatCiRawPayload pretty-prints valid JSON", () => {
  assert.equal(safeCiHttpUrl("https://github.com/acme/widget/pull/42"), "https://github.com/acme/widget/pull/42")
  assert.equal(safeCiHttpUrl("http://localhost:8080/run/1"), "http://localhost:8080/run/1")
  assert.equal(safeCiHttpUrl("javascript:alert(1)"), null)
  assert.equal(safeCiHttpUrl("data:text/html,hi"), null)
  assert.equal(safeCiHttpUrl("not a url"), null)
  assert.equal(safeCiHttpUrl(undefined), null)

  assert.equal(formatCiRawPayload('{"repo":"acme/widget","number":42}'), '{\n  "repo": "acme/widget",\n  "number": 42\n}')
  assert.equal(formatCiRawPayload("plain fallback"), "plain fallback")
  assert.equal(formatCiRawPayload("   "), null)
})

test("decisionText uses configured-goal headline without contradicting heuristic suggested_action", async () => {
  const configuredPr = {
    kind: "key",
    template: {
      code: "ci_failure_proposal",
      repo: "acme/widget",
      target: { kind: "pull_request", number: 77, title: "Fix parser", branch: "feat/parser" },
      failed: [{ name: "rust-test", conclusion: "failure" }],
      category: "code_failure",
      suggested_action: "fix_code",
      configured_goal: "仅重跑失败任务，禁止改代码",
    },
  }

  const zhPr = decisionText(configuredPr)
  assert.equal(
    zhPr,
    "acme/widget 的 PR #77 检查失败（rust-test），原因类别：代码或测试失败，请确认是否按流程目标执行。",
  )
  assert.ok(!zhPr.includes("排查并修复代码"), "must not contradict configured flow goal")

  const enPr = await inLang("en", () => decisionText(configuredPr))
  assert.equal(
    enPr,
    "CI failed on acme/widget PR #77 (rust-test). Category: code or test failure. Confirm whether to run the configured goal.",
  )
  assert.ok(!enPr.includes("investigate and fix"), "must not contradict configured flow goal")

  const configuredBranch = {
    kind: "key",
    template: {
      code: "ci_failure_proposal",
      repo: "org/service",
      target: { kind: "branch", name: "main" },
      failed: [{ name: "lint", conclusion: "failure" }],
      category: "code_failure",
      suggested_action: "fix_code",
      configured_goal: "只汇报失败日志",
    },
  }
  assert.equal(
    decisionText(configuredBranch),
    "org/service 的 main 分支检查失败（lint），原因类别：代码或测试失败，请确认是否按流程目标执行。",
  )
  const enBranch = await inLang("en", () => decisionText(configuredBranch))
  assert.equal(
    enBranch,
    "CI failed on org/service branch main (lint). Category: code or test failure. Confirm whether to run the configured goal.",
  )
})
