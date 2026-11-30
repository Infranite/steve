import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"
import { runInNewContext } from "node:vm"
import ts from "typescript"

const src = readFileSync(new URL("../src/lib/redact.ts", import.meta.url), "utf8")
const compiled = ts.transpileModule(src, {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2023 },
}).outputText
const exports = {}
runInNewContext(compiled, { exports })
const { redactSecrets, REDACTED } = exports

test("redactSecrets masks auth headers, token prefixes, key-value secrets, and PEM keys", () => {
  const raw = [
    "Authorization: Bearer abc.def.ghi",
    "Authorization: Basic dXNlcjpwYXNz",
    "Authorization: Token legacy_tok_12345",
    "token=secret_123",
    'api_key="my_secret_value_123"',
    "ghp_0123456789abcdef",
    "github_pat_0123456789abcdef",
    "sk-proj1234567890abcdef",
    "xoxb-1234567890-abcdef",
    "AIzaSyDemoKeyValue1234567890",
    "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAK\n-----END RSA PRIVATE KEY-----",
    "token usage: 42 tokens",
  ].join("\n")

  const out = redactSecrets(raw)
  for (const secret of [
    "abc.def.ghi",
    "dXNlcjpwYXNz",
    "legacy_tok_12345",
    "secret_123",
    "my_secret_value_123",
    "ghp_0123456789abcdef",
    "github_pat_0123456789abcdef",
    "sk-proj1234567890abcdef",
    "xoxb-1234567890-abcdef",
    "AIzaSyDemoKeyValue1234567890",
    "MIIEowIBAAK",
  ]) {
    assert.equal(out.includes(secret), false, `expected secret masked: ${secret} in ${out}`)
  }

  assert.equal(out.includes(`Authorization: Bearer ${REDACTED}`), true)
  assert.equal(out.includes(`Authorization: Basic ${REDACTED}`), true)
  assert.equal(out.includes(`Authorization: Token ${REDACTED}`), true)
  assert.equal(out.includes(`token=${REDACTED}`), true)
  assert.equal(out.includes(`api_key="${REDACTED}"`), true)
  assert.equal(out.includes("token usage: 42 tokens"), true)
})

test("redactSecrets masks URL userinfo passwords, URL query keys, and CLI secret flags", () => {
  const cmd =
    'git clone https://alice:hunter2@github.com/org/repo.git && curl "https://api.example.com/v1?key=abc123&page=2&access_token=tok999#frag" -u admin:s3cr3t --password mypass --token tok_value'
  const out = redactSecrets(cmd)

  for (const secret of ["hunter2", "abc123", "tok999", "s3cr3t", "mypass", "tok_value"]) {
    assert.equal(out.includes(secret), false, `expected secret masked: ${secret} in ${out}`)
  }
  assert.equal(out.includes(`https://alice:${REDACTED}@github.com/org/repo.git`), true, out)
  assert.equal(out.includes(`?key=${REDACTED}&page=2&access_token=${REDACTED}#frag`), true, out)
  assert.equal(out.includes(`-u admin:${REDACTED}`), true, out)
  assert.equal(out.includes(`--password ${REDACTED}`), true, out)
  assert.equal(out.includes(`--token ${REDACTED}`), true, out)
})

test("redactSecrets preserves ordinary commands and paths", () => {
  const clean = [
    "cargo test --workspace --test hub_live_stream_contract -- --nocapture --exact",
    "git push origin steve/st-263",
    "npm run check",
    "https://docs.example.com/guide?tab=overview&section=auth",
  ]
  for (const line of clean) {
    assert.equal(redactSecrets(line), line)
  }
})
