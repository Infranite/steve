/* Guard against automatic heuristic content masking/redaction in web/src.
 * Allowed: length truncation, path folding, CSS fade masks, QR masks, and Vault secret fields that
 * stay hidden until revealed. Forbidden: [REDACTED] placeholders, secret-guessing regexes, and
 * secret-keyword tables replacing arbitrary content. */
import assert from "node:assert/strict"
import { test } from "node:test"
import { readFileSync, readdirSync } from "node:fs"
import { join, relative } from "node:path"
import { fileURLToPath } from "node:url"
import ts from "typescript"

const root = fileURLToPath(new URL("..", import.meta.url))

/** Explicit allowlist reserved strictly for exact-value vault masking if ever needed. */
const EXACT_VAULT_MASK_ALLOWLIST = new Set([])

const SECRET_KEYWORD_WORDS = new Set([
  "TOKEN",
  "SECRET",
  "APIKEY",
  "API_KEY",
  "PASSWORD",
  "PASSWD",
  "PASSPHRASE",
  "CREDENTIAL",
  "CREDENTIALS",
  "AUTHORIZATION",
  "BEARER",
  "JWT",
  "OAUTH",
  "ACCESS_TOKEN",
  "REFRESH_TOKEN",
  "CLIENT_SECRET",
  "PRIVATE_KEY",
])

const files = (dir) =>
  readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const p = join(dir, entry.name)
    const rel = relative(root, p).replaceAll("\\", "/")
    if (["src/i18n/locales", "src/gen"].includes(rel)) return []
    return entry.isDirectory() ? files(p) : /\.(ts|tsx)$/.test(entry.name) ? [p] : []
  })

function looksLikeSecretRegex(pattern) {
  const lower = pattern.toLowerCase()
  if (lower.includes("begin") && lower.includes("private key")) {
    return "PEM private-key redaction regex"
  }
  if (lower.includes("bearer") && lower.includes("basic")) {
    return "Authorization Bearer/Basic redaction regex"
  }
  const prefixHits = ["sk-", "ghp_", "gh[pousr]_", "github_pat_", "xox[", "aiza"].filter((p) =>
    lower.includes(p),
  ).length
  if (prefixHits >= 2) {
    return "token-prefix secret-guessing regex"
  }
  const kvHits = [
    "api[_-]?key",
    "api_key",
    "access[_-]?token",
    "refresh[_-]?token",
    "secret[_-]?key",
    "client[_-]?secret",
    "password",
    "passwd",
    "authorization",
  ].filter((k) => lower.includes(k)).length
  if (kvHits >= 2) {
    return "key/value credential-guessing regex"
  }
  return null
}

function scanSource(rel, src) {
  const ast = ts.createSourceFile(
    rel,
    src,
    ts.ScriptTarget.Latest,
    true,
    rel.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
  )
  assert.equal(ast.parseDiagnostics.length, 0, `${rel}: invalid TypeScript`)

  const violations = []
  const checkRedactedText = (text) => {
    if (text.toLowerCase().includes("[redacted]")) {
      violations.push(`${rel}: forbidden [REDACTED] placeholder literal ${JSON.stringify(text)}`)
    }
  }
  const checkRegexPattern = (pattern) => {
    const kind = looksLikeSecretRegex(pattern)
    if (kind) violations.push(`${rel}: forbidden ${kind}`)
  }

  const visit = (node) => {
    if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) {
      checkRedactedText(node.text)
    } else if (ts.isTemplateExpression(node)) {
      checkRedactedText(node.head.text)
      for (const span of node.templateSpans) checkRedactedText(span.literal.text)
    } else if (ts.isRegularExpressionLiteral(node)) {
      checkRegexPattern(node.text)
    } else if (
      (ts.isNewExpression(node) || ts.isCallExpression(node)) &&
      ts.isIdentifier(node.expression) &&
      node.expression.text === "RegExp"
    ) {
      const first = node.arguments?.[0]
      if (first && (ts.isStringLiteral(first) || ts.isNoSubstitutionTemplateLiteral(first))) {
        checkRegexPattern(first.text)
      }
    } else if (ts.isArrayLiteralExpression(node)) {
      const matched = new Set()
      for (const elem of node.elements) {
        if (ts.isStringLiteral(elem) || ts.isNoSubstitutionTemplateLiteral(elem)) {
          const upper = elem.text.trim().toUpperCase()
          if (SECRET_KEYWORD_WORDS.has(upper)) matched.add(upper)
        }
      }
      if (matched.size >= 3) {
        violations.push(`${rel}: forbidden secret-guessing keyword list (${[...matched].join(", ")})`)
      }
    }
    ts.forEachChild(node, visit)
  }
  visit(ast)
  return violations
}

test("web/src contains no automatic masking placeholders, secret regexes, or secret keyword lists", () => {
  const paths = files(join(root, "src"))
  assert.ok(paths.length > 0, "expected web/src TypeScript files")
  const violations = []
  for (const file of paths) {
    const rel = relative(root, file).replaceAll("\\", "/")
    if (EXACT_VAULT_MASK_ALLOWLIST.has(rel)) continue
    violations.push(...scanSource(rel, readFileSync(file, "utf8")))
  }
  assert.deepEqual(
    violations,
    [],
    `Automatic content masking / secret-guessing is forbidden in web/src:\n${violations.join("\n")}`,
  )
})

test("guard catches [REDACTED], secret regexes, and keyword lists while ignoring comments", () => {
  const bad = `
    export const MARKER = "[REDACTED]"
    const tpl = \`token=[REDACTED]\`
    const pem = /-----BEGIN [A-Z ]*PRIVATE KEY-----/
    const auth = new RegExp("\\\\b(Bearer|Basic)\\\\s+\\\\S+", "i")
    const toks = /(?:sk-[A-Za-z0-9]+|ghp_[A-Za-z0-9]+)/
    const kv = /(api_key|password|access_token)=/i
    const words = new Set(["TOKEN", "SECRET", "PASSWORD"])
  `
  const hits = scanSource("fixture.ts", bad)
  assert.ok(hits.some((h) => h.includes("forbidden [REDACTED] placeholder literal")), `${hits}`)
  assert.ok(hits.some((h) => h.includes("PEM private-key")), `${hits}`)
  assert.ok(hits.some((h) => h.includes("Bearer/Basic")), `${hits}`)
  assert.ok(hits.some((h) => h.includes("token-prefix")), `${hits}`)
  assert.ok(hits.some((h) => h.includes("key/value credential-guessing")), `${hits}`)
  assert.ok(hits.some((h) => h.includes("secret-guessing keyword list")), `${hits}`)
  assert.equal(hits.length, 7, `${hits}`)

  const clean = `
    // Comments mentioning [REDACTED] or TOKEN/SECRET/PASSWORD are ignored.
    export const fold = (s: string) => s.slice(0, 100)
  `
  assert.deepEqual(scanSource("clean.ts", clean), [])
})
