import assert from "node:assert/strict"
import { test } from "node:test"
import * as i18n from "../src/i18n/index.ts"
import { decisionText } from "../src/i18n/decision.ts"
import {
  composeIssueDraft,
  isPublicIssueRisk,
  issueDraftApprovalText,
  splitIssueDraft,
} from "../src/thread/github-issue-draft.ts"

const inLang = async (l, fn) => {
  await i18n.default.changeLanguage(l)
  try {
    return fn()
  } finally {
    await i18n.default.changeLanguage("zh-CN")
  }
}

test("decisionText formats open_github_issue approval prompts for private and public repos in zh-CN and en", async () => {
  const privateSaid = {
    kind: "key",
    template: {
      code: "open_github_issue",
      repo: "acme/private-app",
      title: "Fix retry timeout",
      public_repo: false,
      labels: ["bug", "ci"],
    },
  }

  assert.equal(
    decisionText(privateSaid),
    "在仓库 acme/private-app 开一个 Issue：Fix retry timeout（标签：bug, ci）",
  )
  assert.equal(
    await inLang("en", () => decisionText(privateSaid)),
    "Open an issue in acme/private-app: Fix retry timeout (labels: bug, ci)",
  )

  const publicLeakSaid = {
    kind: "key",
    template: {
      code: "open_github_issue",
      repo: "Infranite/steve",
      title: "Add open issue tool",
      public_repo: true,
      labels: [],
      pat_login: "alice",
      disclosure_warning: "leak",
    },
  }

  assert.equal(
    decisionText(publicLeakSaid),
    "在公开仓库 Infranite/steve 开一个 Issue：Add open issue tool（公开可见，请确认不含内部信息）（以你的 GitHub 账号 alice 发出）（披露检查提示可能泄露内部信息）",
  )
  assert.equal(
    await inLang("en", () => decisionText(publicLeakSaid)),
    "Open an issue in public repository Infranite/steve: Add open issue tool (publicly visible — confirm no internal info) (posted as your GitHub account alice) (disclosure check flagged possible internal info)",
  )

  const uncheckedSaid = {
    kind: "key",
    template: {
      code: "open_github_issue",
      repo: "Infranite/steve",
      title: "Check timeout",
      public_repo: true,
      labels: [],
      disclosure_warning: "unchecked",
    },
  }
  assert.ok(decisionText(uncheckedSaid).includes("披露检查未完成"))
  assert.ok((await inLang("en", () => decisionText(uncheckedSaid))).includes("disclosure check did not finish"))
})

test("gh_issue_open draft editing helpers split, compose, guard conflicts, and classify public risk", () => {
  assert.deepEqual(splitIssueDraft("Fix retry timeout\n\nDetailed steps\nLine 2"), {
    title: "Fix retry timeout",
    body: "Detailed steps\nLine 2",
  })
  assert.deepEqual(splitIssueDraft("  Title only  "), { title: "Title only", body: "" })

  assert.equal(composeIssueDraft("  Edited\ntitle  ", "  Sanitized body  "), "Edited title\n\nSanitized body")
  assert.equal(composeIssueDraft("Title only", "   "), "Title only")
  assert.equal(composeIssueDraft("   \n ", "Body"), null)
  assert.equal(composeIssueDraft("a".repeat(300), "Body"), `${"a".repeat(256)}\n\nBody`)

  const draft = "Public bug report\n\nMentions INTERNAL-SECRET"
  assert.deepEqual(issueDraftApprovalText(draft, null), {
    text: undefined,
    canApprove: true,
    conflict: false,
  })
  assert.deepEqual(
    issueDraftApprovalText(draft, { base: draft, title: "Public bug report", body: "Sanitized public description." }),
    {
      text: "Public bug report\n\nSanitized public description.",
      canApprove: true,
      conflict: false,
    },
  )
  assert.deepEqual(
    issueDraftApprovalText(draft, { base: draft, title: "   ", body: "No title" }),
    {
      text: undefined,
      canApprove: false,
      conflict: false,
    },
  )
  assert.deepEqual(
    issueDraftApprovalText("Updated draft\n\nBody", { base: draft, title: "My title", body: "My body" }),
    {
      text: "My title\n\nMy body",
      canApprove: false,
      conflict: true,
    },
  )

  assert.equal(isPublicIssueRisk({ code: "open_github_issue", repo: "acme/priv", title: "T", public_repo: false }), false)
  assert.equal(isPublicIssueRisk({ code: "open_github_issue", repo: "acme/pub", title: "T", public_repo: true }), true)
  assert.equal(
    isPublicIssueRisk({ code: "open_github_issue", repo: "acme/priv", title: "T", public_repo: false, disclosure_warning: "leak" }),
    true,
  )
  assert.equal(isPublicIssueRisk({ code: "merge_pull_request", number: 1, repo: "acme/pub" }), false)
})
