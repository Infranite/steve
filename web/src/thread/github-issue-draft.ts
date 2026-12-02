import type { DecisionPrompt } from "../gen/DecisionPrompt.ts"

export const GITHUB_ISSUE_OPEN = "gh_issue_open"

export type IssueDraftEditor = {
  base: string
  title: string
  body: string
}

/** Public repositories and flagged outbound disclosures both require high-risk visual treatment. */
export function isPublicIssueRisk(prompt?: DecisionPrompt | null): boolean {
  return prompt?.code === "open_github_issue" && (prompt.public_repo || prompt.disclosure_warning === "leak")
}

/** Mirrors hub-rs `accept::title_body`: first non-empty line is title, remainder is body. */
export function splitIssueDraft(draft: string): { title: string; body: string } {
  const trimmed = draft.trim()
  const nl = trimmed.indexOf("\n")
  if (nl === -1) return { title: trimmed, body: "" }
  return {
    title: trimmed.slice(0, nl).trim(),
    body: trimmed.slice(nl + 1).trim(),
  }
}

/** Composes edited title and body into the wire `text` accepted by `gh_issue_open` (`title\n\nbody`). */
export function composeIssueDraft(title: string, body: string): string | null {
  const singleLine = title.replace(/[\r\n]+/g, " ").trim()
  const cleanTitle = Array.from(singleLine).slice(0, 256).join("").trim()
  if (!cleanTitle) return null
  const cleanBody = body.trim()
  return cleanBody ? `${cleanTitle}\n\n${cleanBody}` : cleanTitle
}

/** Resolves approval payload and submit eligibility for a `gh_issue_open` card. */
export function issueDraftApprovalText(
  draft: string,
  editor: IssueDraftEditor | null,
): { text?: string; canApprove: boolean; conflict: boolean } {
  if (!editor) {
    return { text: undefined, canApprove: splitIssueDraft(draft).title.length > 0, conflict: false }
  }
  const conflict = editor.base !== draft
  const composed = composeIssueDraft(editor.title, editor.body)
  return {
    text: composed ?? undefined,
    canApprove: !conflict && composed !== null,
    conflict,
  }
}
