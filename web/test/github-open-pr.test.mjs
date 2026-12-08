import assert from "node:assert/strict"
import { test } from "node:test"
import * as i18n from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"

const inLang = async (l, fn) => {
  await i18n.default.changeLanguage(l)
  try {
    return fn()
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
}

test("decisionText formats open_github_pull_request approval prompts in zh-CN and en", async () => {
  const draftSaid = {
    kind: "key",
    template: {
      code: "open_github_pull_request",
      repo: "acme/app",
      base: "staging",
      base_source: "project",
      title: "feat: support integration branch",
      draft: true,
    },
  }
  assert.equal(
    decisionText(draftSaid),
    "在验收前开一个草稿 PR（acme/app → staging）：feat: support integration branch",
  )
  assert.equal(
    await inLang("en", () => decisionText(draftSaid)),
    "Open a draft PR (acme/app → staging) before acceptance: feat: support integration branch",
  )

  const readyPatSaid = {
    kind: "key",
    template: {
      code: "open_github_pull_request",
      repo: "acme/app",
      base: "release/v2",
      base_source: "explicit",
      title: "fix: hotfix",
      draft: false,
      pat_login: "alice",
    },
  }
  assert.equal(
    decisionText(readyPatSaid),
    "在验收前开一个 PR（acme/app → release/v2）：fix: hotfix（以你的 GitHub 账号 alice 发出）",
  )
  assert.equal(
    await inLang("en", () => decisionText(readyPatSaid)),
    "Open a PR (acme/app → release/v2) before acceptance: fix: hotfix (posted as your GitHub account alice)",
  )
})
