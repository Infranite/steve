import test from "node:test"
import assert from "node:assert/strict"
import { readdirSync, readFileSync } from "node:fs"
import { join, relative } from "node:path"

const WEB_SRC = join(import.meta.dirname, "..", "src")
const ALLOW_FILES = new Set([
  "store.ts", // defines WORKSPACE_OWNER_ROLE and isWorkspaceOwnerRole / isWorkspaceOwner
  "people/holdings.tsx", // StewardRole ("owner" | "maintainer" | "user"), not Hub admin or workspace owner
  "people/owner-chip.tsx", // StewardRole ("owner" | "maintainer" | "user"), not Hub admin or workspace owner
])

function walk(dir, out = []) {
  for (const ent of readdirSync(dir, { withFileTypes: true })) {
    const p = join(dir, ent.name)
    if (ent.isDirectory()) {
      if (ent.name === "i18n" || ent.name === "gen") continue
      walk(p, out)
    } else if (ent.isFile() && /\.(ts|tsx)$/.test(ent.name)) {
      out.push(p)
    }
  }
  return out
}

const FORBIDDEN_PATTERNS = [
  {
    name: "Hub admin role string literal (`owner_role === \"owner\"`)",
    re: /\bowner_role\s*[!=]==?\s*["']owner["']/g,
    hint: "Use typed backend booleans (e.g. `owner_is_hub_admin`) or `st.owner` instead of comparing raw role strings.",
  },
  {
    name: "Workspace/account role string literal (`wsRole` / `.role` compared to `\"owner\"`)",
    re: /(?:\bwsRole|\brole|\.[a-zA-Z0-9_]*[rR]ole)\s*[!=]==?\s*["']owner["']|["']owner["']\s*[!=]==?\s*(?:\bwsRole|\brole|\.[a-zA-Z0-9_]*[rR]ole)\b/g,
    hint: "Use `isWorkspaceOwner()` or `isWorkspaceOwnerRole(...)` from `@/store` for workspace owners, or `st.owner` / backend booleans for Hub admins.",
  },
]

test("web/src forbids handwritten role string comparisons against \"owner\"", () => {
  const files = walk(WEB_SRC).sort()
  assert.ok(files.length > 0, "expected TypeScript source files under web/src")

  const violations = []
  for (const file of files) {
    const rel = relative(WEB_SRC, file).replaceAll("\\", "/")
    if (ALLOW_FILES.has(rel)) continue
    const lines = readFileSync(file, "utf8").split("\n")
    for (let idx = 0; idx < lines.length; idx++) {
      const line = lines[idx]
      for (const pat of FORBIDDEN_PATTERNS) {
        pat.re.lastIndex = 0
        if (pat.re.test(line)) {
          violations.push(`web/src/${rel}:${idx + 1}: ${pat.name}\n  ${line.trim()}\n  -> ${pat.hint}`)
        }
      }
    }
  }

  assert.equal(
    violations.length,
    0,
    `Found ${violations.length} forbidden handwritten "owner" role check(s):\n${violations.join("\n")}`,
  )
})
