/**
 * Deterministic POSIX shell lexical tokenizer and structured command summarizer.
 * Used to distill noisy command prefixes (`BRAIN=...`, `ulimit`, `cd`, `export`, `env`, `sh -c`)
 * into concise single-line activity summaries while folding `$HOME` / `.steve` paths and
 * redacting sensitive environment variable values. Uses no regular expressions.
 */

/** Maximum recursive unwrap depth for nested `sh -c` / `bash -lc` / `zsh -lc` invocations. */
export const MAX_SHELL_UNWRAP_DEPTH = 4

/** Maximum pipeline stages preserved in a concise summary (`cmd1 | cmd2`). */
export const MAX_PIPELINE_SEGMENTS = 2

/** Segments after `.steve/data/` kept visible before collapsing intermediate state/id folders. */
export const MAX_STEVE_DATA_UNFOLDED_SEGMENTS = 1

/** Relative path segments inside `.steve/worktrees/<id>/` kept visible before folding. */
export const MAX_STEVE_WORKTREE_REL_SEGMENTS = 2

/** Deterministic placeholder for redacted secret environment variable values. */
export const REDACTED_MARKER = "[REDACTED]"

/** Path segment placeholder used when collapsing long `.steve` internal paths. */
export const PATH_COLLAPSE_SEGMENT = "…"

const ENV_ASSIGNMENT_BUILTINS = new Set(["export", "declare", "typeset", "local", "readonly"])

const BOOTSTRAP_COMMANDS = new Set([
  ...ENV_ASSIGNMENT_BUILTINS,
  "ulimit",
  "cd",
  "set",
  "unset",
  "umask",
  "shopt",
  "source",
  ".",
  "true",
  ":",
])

const ENV_WRAPPER_COMMANDS = new Set(["env", "command", "nohup", "exec"])
const ENV_FLAGS_WITH_ARG = new Set(["-u", "--unset", "-C", "--chdir", "-S", "--split-string"])
const ENV_FLAGS_NO_ARG = new Set(["-i", "-0", "--ignore-environment", "--null"])

const SHELL_WRAPPER_COMMANDS = new Set(["sh", "bash", "zsh", "dash", "ash", "ksh"])
const SHELL_OPTION_FLAGS_WITH_ARG = new Set(["-o", "+o"])

/** High-confidence secret identifier segments redacted in both env assignments and command args. */
const HIGH_CONFIDENCE_SECRET_SEGMENTS = new Set([
  "TOKEN",
  "SECRET",
  "APIKEY",
  "PASSWORD",
  "PASSWD",
  "PASSPHRASE",
  "CREDENTIAL",
  "CREDENTIALS",
  "AUTHORIZATION",
  "BEARER",
  "JWT",
  "OAUTH",
  "COOKIE",
])

/** Qualifiers that make a multi-segment `*_KEY` / `KEY_*` name a credential. */
const KEY_SENSITIVE_QUALIFIERS = new Set([
  "API",
  "ACCESS",
  "SECRET",
  "PRIVATE",
  "SIGNING",
  "AUTH",
  "CLIENT",
  "MASTER",
  "ENCRYPTION",
  "SESSION",
  "WEBHOOK",
  "SSH",
  "TLS",
  "SSL",
  "LICENSE",
])

/** Qualifiers that make a multi-segment `*_PASS` / `PASS_*` name a credential. */
const PASS_SENSITIVE_QUALIFIERS = new Set([
  "DB",
  "SMTP",
  "REDIS",
  "MYSQL",
  "PG",
  "POSTGRES",
  "SQL",
  "AUTH",
  "LOGIN",
  "USER",
  "ADMIN",
  "PROXY",
  "BASIC",
  "FTP",
  "SSH",
  "KEY",
  "CERT",
  "STORE",
  "TRUST",
  "VAULT",
  "CLIENT",
  "APP",
  "MAIL",
  "API",
])

const WEBHOOK_SENSITIVE_PARTNERS = new Set(["URL", "SIGNING", "SECRET", "TOKEN", "KEY"])
const SIGNING_SENSITIVE_PARTNERS = new Set(["CERT", "KEY", "SECRET", "TOKEN"])
const PRIVATE_SENSITIVE_PARTNERS = new Set(["CERT", "KEY", "TOKEN"])
const AUTH_SENSITIVE_PARTNERS = new Set(["HEADER", "COOKIE", "TOKEN", "KEY", "SECRET", "PASS"])
const ENV_ONLY_SENSITIVE_SEGMENTS = new Set(["AUTH", "WEBHOOK", "SIGNING"])

export type ShellQuoteStyle = "none" | "single" | "double" | "mixed"
export type ShellOperator = "&&" | "||" | ";" | "|" | "\n"

export type ShellWordToken = {
  kind: "word"
  value: string
  quote: ShellQuoteStyle
}

export type ShellOpToken = {
  kind: "op"
  op: ShellOperator
}

export type ShellToken = ShellWordToken | ShellOpToken

export type ShellCommandSummary = {
  summary: string
  sanitizedFull: string
  /** Verbatim command preserving full paths, newlines, comments, quotes and heredocs, with only in-place sensitive env redaction. */
  redactedCommand: string
}

type SpanWordToken = ShellWordToken & {
  start: number
  end: number
  charStarts: number[]
  charEnds: number[]
}

type SpanOpToken = ShellOpToken & {
  start: number
  end: number
}

type SpanToken = SpanWordToken | SpanOpToken

type SpanSegment = {
  words: SpanWordToken[]
  opAfter: ShellOperator | null
}

type SpanEdit = {
  start: number
  end: number
  replacement: string
}

type PendingHeredoc = {
  delimiter: string
  stripTabs: boolean
}

function isAsciiLetter(ch: string): boolean {
  const code = ch.charCodeAt(0)
  return (code >= 65 && code <= 90) || (code >= 97 && code <= 122)
}

function isAsciiDigit(ch: string): boolean {
  const code = ch.charCodeAt(0)
  return code >= 48 && code <= 57
}

function isAllAsciiDigits(text: string): boolean {
  if (!text.length) return false
  for (let i = 0; i < text.length; i++) {
    if (!isAsciiDigit(text[i])) return false
  }
  return true
}

function isEnvIdentifier(name: string): boolean {
  if (!name.length) return false
  const first = name[0]
  if (!isAsciiLetter(first) && first !== "_") return false
  for (let i = 1; i < name.length; i++) {
    const ch = name[i]
    if (!isAsciiLetter(ch) && !isAsciiDigit(ch) && ch !== "_") return false
  }
  return true
}

function isInlineWhitespace(ch: string): boolean {
  return ch === " " || ch === "\t" || ch === "\r"
}

function hasAnyPart(parts: readonly string[], set: ReadonlySet<string>): boolean {
  return parts.some((part) => set.has(part))
}

function tokenizePosixShellWithSpans(input: string): SpanToken[] {
  const tokens: SpanToken[] = []
  let buf = ""
  let charStarts: number[] = []
  let charEnds: number[] = []
  let inWord = false
  let wordStart = 0
  let wordEnd = 0
  let hasSingle = false
  let hasDouble = false
  let hasUnquoted = false
  let mode: "unquoted" | "single" | "double" = "unquoted"
  let heredocPendingDelim: { startIdx: number; stripTabs: boolean } | null = null
  let awaitingHeredocWord: { stripTabs: boolean } | null = null
  const pendingHeredocs: PendingHeredoc[] = []

  const pushChar = (ch: string, s: number, e: number) => {
    buf += ch
    charStarts.push(s)
    charEnds.push(e)
  }

  const flushWord = () => {
    if (!inWord) return
    const quote: ShellQuoteStyle =
      hasSingle && !hasDouble && !hasUnquoted
        ? "single"
        : hasDouble && !hasSingle && !hasUnquoted
          ? "double"
          : !hasSingle && !hasDouble
            ? "none"
            : "mixed"

    if (heredocPendingDelim) {
      const delim = buf.slice(heredocPendingDelim.startIdx)
      const stripTabs = heredocPendingDelim.stripTabs
      heredocPendingDelim = null
      if (delim.length > 0 || hasSingle || hasDouble) {
        pendingHeredocs.push({ delimiter: delim, stripTabs })
      } else {
        awaitingHeredocWord = { stripTabs }
      }
    } else if (awaitingHeredocWord) {
      pendingHeredocs.push({ delimiter: buf, stripTabs: awaitingHeredocWord.stripTabs })
      awaitingHeredocWord = null
    }

    tokens.push({
      kind: "word",
      value: buf,
      quote,
      start: wordStart,
      end: wordEnd,
      charStarts,
      charEnds,
    })
    buf = ""
    charStarts = []
    charEnds = []
    inWord = false
    hasSingle = false
    hasDouble = false
    hasUnquoted = false
  }

  for (let i = 0; i < input.length; i++) {
    const ch = input[i]

    if (mode === "single") {
      if (ch === "'") {
        mode = "unquoted"
        wordEnd = i + 1
      } else {
        pushChar(ch, i, i + 1)
        wordEnd = i + 1
      }
      continue
    }

    if (mode === "double") {
      if (ch === '"') {
        mode = "unquoted"
        wordEnd = i + 1
      } else if (ch === "\\") {
        if (i + 1 < input.length) {
          const next = input[i + 1]
          if (next === "\n") {
            i++
            wordEnd = i + 1
          } else if (next === '"' || next === "\\" || next === "$" || next === "`") {
            pushChar(next, i, i + 2)
            i++
            wordEnd = i + 1
          } else {
            pushChar("\\", i, i + 1)
            pushChar(next, i + 1, i + 2)
            i++
            wordEnd = i + 1
          }
        } else {
          pushChar(ch, i, i + 1)
          wordEnd = i + 1
        }
      } else {
        pushChar(ch, i, i + 1)
        wordEnd = i + 1
      }
      continue
    }

    // Unquoted mode
    if (ch === "'") {
      if (!inWord) {
        inWord = true
        wordStart = i
      }
      hasSingle = true
      mode = "single"
      wordEnd = i + 1
      continue
    }
    if (ch === '"') {
      if (!inWord) {
        inWord = true
        wordStart = i
      }
      hasDouble = true
      mode = "double"
      wordEnd = i + 1
      continue
    }
    if (ch === "\\") {
      if (i + 1 < input.length) {
        const next = input[i + 1]
        if (next === "\n") {
          i++
          continue
        }
        if (!inWord) {
          inWord = true
          wordStart = i
        }
        hasUnquoted = true
        pushChar(next, i, i + 2)
        i++
        wordEnd = i + 1
      } else {
        if (!inWord) {
          inWord = true
          wordStart = i
        }
        hasUnquoted = true
        pushChar(ch, i, i + 1)
        wordEnd = i + 1
      }
      continue
    }

    if (isInlineWhitespace(ch)) {
      flushWord()
      continue
    }

    if (ch === "#" && !inWord) {
      while (i + 1 < input.length && input[i + 1] !== "\n") {
        i++
      }
      continue
    }

    if (ch === "\n") {
      flushWord()
      awaitingHeredocWord = null
      tokens.push({ kind: "op", op: "\n", start: i, end: i + 1 })
      if (pendingHeredocs.length > 0) {
        let pos = i + 1
        while (pendingHeredocs.length > 0 && pos < input.length) {
          const heredoc = pendingHeredocs.shift()!
          while (pos < input.length) {
            const nl = input.indexOf("\n", pos)
            const lineEnd = nl === -1 ? input.length : nl
            let line = input.slice(pos, lineEnd)
            if (line.endsWith("\r")) line = line.slice(0, -1)
            if (heredoc.stripTabs) {
              let tabs = 0
              while (tabs < line.length && line[tabs] === "\t") tabs++
              line = line.slice(tabs)
            }
            pos = nl === -1 ? input.length : nl + 1
            if (line === heredoc.delimiter) break
          }
        }
        i = pos - 1
      }
      continue
    }

    if (ch === ";") {
      flushWord()
      awaitingHeredocWord = null
      tokens.push({ kind: "op", op: ";", start: i, end: i + 1 })
      continue
    }

    if (ch === "&") {
      if (i + 1 < input.length && input[i + 1] === "&") {
        flushWord()
        awaitingHeredocWord = null
        tokens.push({ kind: "op", op: "&&", start: i, end: i + 2 })
        i++
        continue
      }
      if (!inWord) {
        awaitingHeredocWord = null
        tokens.push({ kind: "op", op: ";", start: i, end: i + 1 })
        continue
      }
      // Inside a word such as `2>&1`, keep `&` attached to the redirection token.
      hasUnquoted = true
      pushChar(ch, i, i + 1)
      wordEnd = i + 1
      continue
    }

    if (ch === "|") {
      flushWord()
      awaitingHeredocWord = null
      if (i + 1 < input.length && input[i + 1] === "|") {
        tokens.push({ kind: "op", op: "||", start: i, end: i + 2 })
        i++
      } else {
        tokens.push({ kind: "op", op: "|", start: i, end: i + 1 })
      }
      continue
    }

    // Detect POSIX heredoc redirection (`<<`, `<<-`, excluding here-string `<<<`).
    if (
      ch === "<" &&
      i + 1 < input.length &&
      input[i + 1] === "<" &&
      input[i + 2] !== "<" &&
      (!inWord || (hasUnquoted && !hasSingle && !hasDouble && isAllAsciiDigits(buf)))
    ) {
      if (!inWord) {
        inWord = true
        wordStart = i
      }
      hasUnquoted = true
      pushChar("<", i, i + 1)
      pushChar("<", i + 1, i + 2)
      const stripTabs = input[i + 2] === "-"
      if (stripTabs) {
        pushChar("-", i + 2, i + 3)
        i += 2
      } else {
        i += 1
      }
      wordEnd = i + 1
      heredocPendingDelim = { startIdx: buf.length, stripTabs }
      continue
    }

    if (!inWord) {
      inWord = true
      wordStart = i
    }
    hasUnquoted = true
    pushChar(ch, i, i + 1)
    wordEnd = i + 1
  }

  flushWord()
  return tokens
}

/** Tokenize a POSIX shell string into word and operator tokens without regexes. */
export function tokenizePosixShell(input: string): ShellToken[] {
  return tokenizePosixShellWithSpans(input).map((tok) =>
    tok.kind === "word"
      ? { kind: "word", value: tok.value, quote: tok.quote }
      : { kind: "op", op: tok.op },
  )
}

function parseEnvAssignment(word: string): { name: string; value: string; eqIndex: number } | null {
  const eq = word.indexOf("=")
  if (eq <= 0) return null
  const name = word.slice(0, eq)
  if (!isEnvIdentifier(name)) return null
  return { name, value: word.slice(eq + 1), eqIndex: eq }
}

function isSensitiveEnvName(name: string, isEnvPosition: boolean): boolean {
  const upper = name.toUpperCase()
  const parts = upper.split("_").filter(Boolean)
  if (hasAnyPart(parts, HIGH_CONFIDENCE_SECRET_SEGMENTS)) return true

  if (parts.includes("KEY") && parts.length >= 2 && hasAnyPart(parts, KEY_SENSITIVE_QUALIFIERS)) {
    return true
  }
  if (parts.includes("PASS") && parts.length >= 2 && hasAnyPart(parts, PASS_SENSITIVE_QUALIFIERS)) {
    return true
  }
  if (parts.includes("PAT") && parts.length >= 2) return true
  if (parts.includes("WEBHOOK") && hasAnyPart(parts, WEBHOOK_SENSITIVE_PARTNERS)) return true
  if (parts.includes("SIGNING") && hasAnyPart(parts, SIGNING_SENSITIVE_PARTNERS)) return true
  if (parts.includes("PRIVATE") && hasAnyPart(parts, PRIVATE_SENSITIVE_PARTNERS)) return true
  if (parts.includes("AUTH") && hasAnyPart(parts, AUTH_SENSITIVE_PARTNERS)) return true

  if (isEnvPosition) {
    if (hasAnyPart(parts, ENV_ONLY_SENSITIVE_SEGMENTS)) return true
    if (name === "PAT") return true
  }
  return false
}

function shouldRedactAssignment(name: string, value: string, isEnvPosition: boolean): boolean {
  return value.length > 0 && value !== REDACTED_MARKER && isSensitiveEnvName(name, isEnvPosition)
}

function commandBasename(word: string): string {
  const slash = word.lastIndexOf("/")
  return slash >= 0 ? word.slice(slash + 1) : word
}

function isBinExecutablePath(word: string): boolean {
  if (!word.startsWith("/") && !word.startsWith("~/")) return false
  const parts = word.split("/").filter(Boolean)
  if (parts.length < 2) return false
  const parent = parts[parts.length - 2]
  return parent === "bin" || parent === "sbin"
}

function foldRawPath(raw: string): string {
  if (!raw || raw.includes("://")) return raw
  const hasLeadingSlash = raw.startsWith("/")
  if (
    !hasLeadingSlash &&
    !raw.startsWith("~") &&
    !raw.startsWith("$HOME/") &&
    !raw.startsWith("${HOME}/") &&
    !raw.startsWith("$STEVE_HOME/") &&
    !raw.startsWith("${STEVE_HOME}/") &&
    !raw.startsWith(".steve/")
  ) {
    return raw
  }

  let parts = raw.split("/")
  while (parts.length > 2 && parts[parts.length - 1] === "") {
    parts.pop()
  }

  // Fold macOS /Users/<name>/... and Linux /home/<name>/... into ~/...
  if (hasLeadingSlash && parts.length >= 3 && parts[0] === "" && (parts[1] === "Users" || parts[1] === "home") && parts[2].length > 0) {
    parts = ["~", ...parts.slice(3)]
  }

  // Fold long .steve/data/... and .steve/worktrees/<id>/... paths deterministically without synthesizing $STEVE_HOME/.steve.
  const steveIdx = parts.indexOf(".steve")
  if (steveIdx >= 0 && steveIdx + 1 < parts.length) {
    const sub = parts[steveIdx + 1]
    const prefix = parts.slice(0, steveIdx)
    if (sub === "data") {
      const tail = parts.slice(steveIdx + 2)
      if (tail.length > MAX_STEVE_DATA_UNFOLDED_SEGMENTS) {
        return [...prefix, ".steve", "data", PATH_COLLAPSE_SEGMENT, tail[tail.length - 1]].join("/")
      }
    } else if (sub === "worktrees" && steveIdx + 2 < parts.length) {
      const worktreeId = parts[steveIdx + 2]
      const rel = parts.slice(steveIdx + 3)
      if (rel.length > MAX_STEVE_WORKTREE_REL_SEGMENTS) {
        return [...prefix, ".steve", "worktrees", worktreeId, PATH_COLLAPSE_SEGMENT, rel[rel.length - 1]].join("/")
      }
    }
  }

  // Also fold explicit $STEVE_HOME/data/... or $STEVE_HOME/worktrees/<id>/...
  if (parts[0] === "$STEVE_HOME" || parts[0] === "${STEVE_HOME}") {
    if (parts[1] === "data") {
      const tail = parts.slice(2)
      if (tail.length > MAX_STEVE_DATA_UNFOLDED_SEGMENTS) {
        return [parts[0], "data", PATH_COLLAPSE_SEGMENT, tail[tail.length - 1]].join("/")
      }
    } else if (parts[1] === "worktrees" && parts.length >= 3) {
      const worktreeId = parts[2]
      const rel = parts.slice(3)
      if (rel.length > MAX_STEVE_WORKTREE_REL_SEGMENTS) {
        return [parts[0], "worktrees", worktreeId, PATH_COLLAPSE_SEGMENT, rel[rel.length - 1]].join("/")
      }
    }
  }

  if (parts.length === 1 && parts[0] === "~") return "~"
  return parts.join("/")
}

/** Deterministically fold `$HOME` and `.steve` subpaths in a word or `key=value` / `--flag=value` token. */
export function foldPathValue(value: string): string {
  if (!value || value.includes("://")) return value
  const eq = value.indexOf("=")
  if (eq > 0) {
    const lhs = value.slice(0, eq)
    if (isEnvIdentifier(lhs) || lhs.startsWith("-")) {
      return `${lhs}=${foldRawPath(value.slice(eq + 1))}`
    }
  }
  return foldRawPath(value)
}

function needsShellQuoting(value: string): boolean {
  if (!value.length) return true
  for (let i = 0; i < value.length; i++) {
    const ch = value[i]
    if (ch === " " || ch === "\t" || ch === "\n" || ch === '"' || ch === "'" || ch === "\\" || ch === ";" || ch === "&" || ch === "|" || ch === "(" || ch === ")") {
      return true
    }
  }
  return false
}

function escapeDoubleQuoted(value: string): string {
  let out = ""
  for (let i = 0; i < value.length; i++) {
    const ch = value[i]
    if (ch === '"' || ch === "\\") {
      out += "\\" + ch
    } else {
      out += ch
    }
  }
  return out
}

function formatWord(value: string, originalQuote: ShellQuoteStyle): string {
  const assign = parseEnvAssignment(value)
  if (assign && originalQuote === "mixed") {
    const rhs = assign.value
    const formattedRhs = needsShellQuoting(rhs) || rhs.length > 0 ? `"${escapeDoubleQuoted(rhs)}"` : '""'
    return `${assign.name}=${formattedRhs}`
  }
  if (originalQuote === "single" && !value.includes("'")) {
    return `'${value}'`
  }
  if (originalQuote === "double" || (originalQuote === "single" && value.includes("'"))) {
    return `"${escapeDoubleQuoted(value)}"`
  }
  if (needsShellQuoting(value)) {
    return `"${escapeDoubleQuoted(value)}"`
  }
  return value
}

function isPureEnvSegment(words: ShellWordToken[]): boolean {
  return words.length > 0 && words.every((w) => parseEnvAssignment(w.value) !== null)
}

function unwrapEnvAndLeadingAssigns<T extends ShellWordToken>(words: T[]): T[] {
  let idx = 0
  while (idx < words.length) {
    if (parseEnvAssignment(words[idx].value)) {
      idx++
      continue
    }
    const base = commandBasename(words[idx].value)
    if (!ENV_WRAPPER_COMMANDS.has(base)) break
    idx++
    if (base === "env") {
      while (idx < words.length) {
        const w = words[idx].value
        if (w === "--") {
          idx++
          break
        }
        if (ENV_FLAGS_NO_ARG.has(w) || w.startsWith("--unset=") || w.startsWith("--chdir=")) {
          idx++
          continue
        }
        if (ENV_FLAGS_WITH_ARG.has(w)) {
          idx += 2
          continue
        }
        if (parseEnvAssignment(w)) {
          idx++
          continue
        }
        if (w.startsWith("-")) {
          idx++
          continue
        }
        break
      }
    }
  }
  return words.slice(idx)
}

function isBootstrapSegment(words: ShellWordToken[]): boolean {
  if (!words.length) return true
  if (isPureEnvSegment(words)) return true
  const stripped = unwrapEnvAndLeadingAssigns(words)
  if (!stripped.length) return true
  return BOOTSTRAP_COMMANDS.has(commandBasename(stripped[0].value))
}

function splitSegments(tokens: SpanToken[]): SpanSegment[] {
  const rawSegments: SpanSegment[] = []
  let words: SpanWordToken[] = []

  for (const tok of tokens) {
    if (tok.kind === "word") {
      words.push(tok)
    } else {
      rawSegments.push({ words, opAfter: tok.op })
      words = []
    }
  }
  if (words.length > 0 || rawSegments.length === 0) {
    rawSegments.push({ words, opAfter: null })
  }

  // Merge multiline continuation arguments (e.g. `\n  --flag` or `\n  "https://..."`)
  // into the preceding non-bootstrap segment while treating `\n` after bootstrap lines as a boundary.
  const merged: SpanSegment[] = []
  for (const seg of rawSegments) {
    const prev = merged[merged.length - 1]
    if (
      prev &&
      prev.opAfter === "\n" &&
      prev.words.length > 0 &&
      !isBootstrapSegment(prev.words) &&
      seg.words.length > 0 &&
      (seg.words[0].value.startsWith("-") || seg.words[0].quote !== "none" || seg.words[0].value.includes("://"))
    ) {
      prev.words.push(...seg.words)
      prev.opAfter = seg.opAfter
    } else {
      merged.push({ words: [...seg.words], opAfter: seg.opAfter })
    }
  }
  return merged
}

function hasShortShellCFlag(flag: string): boolean {
  if (!flag.startsWith("-") || flag.startsWith("--") || flag.length < 2) return false
  for (let i = 1; i < flag.length; i++) {
    if (!isAsciiLetter(flag[i])) return false
  }
  return flag.slice(1).includes("c")
}

function extractShellWrapperArgIndex(words: ShellWordToken[]): number | null {
  if (!words.length) return null
  if (!SHELL_WRAPPER_COMMANDS.has(commandBasename(words[0].value))) return null
  for (let i = 1; i < words.length; i++) {
    const w = words[i].value
    if (w === "--") return null
    if (SHELL_OPTION_FLAGS_WITH_ARG.has(w)) {
      i++
      continue
    }
    if (hasShortShellCFlag(w)) {
      return i + 1 < words.length ? i + 1 : null
    }
    if (w.startsWith("-")) continue
    return null
  }
  return null
}

function applySpanEdits(source: string, edits: readonly SpanEdit[]): string {
  if (!edits.length) return source
  const sorted = [...edits].sort((a, b) => a.start - b.start || a.end - b.end)
  let out = ""
  let cursor = 0
  for (const edit of sorted) {
    if (edit.start < cursor) continue
    out += source.slice(cursor, edit.start) + edit.replacement
    cursor = edit.end
  }
  out += source.slice(cursor)
  return out
}

function makeRedactionEdit(source: string, tok: SpanWordToken, eqIndex: number): SpanEdit {
  const wrapsWholeWord =
    (tok.quote === "double" && source[tok.start] === '"' && tok.end - tok.start >= 2 && source[tok.end - 1] === '"') ||
    (tok.quote === "single" && source[tok.start] === "'" && tok.end - tok.start >= 2 && source[tok.end - 1] === "'")
  const start = tok.charEnds[eqIndex]
  const end = wrapsWholeWord ? tok.end - 1 : tok.end
  return { start, end, replacement: REDACTED_MARKER }
}

function makeFoldedValueEdit(source: string, tok: SpanWordToken, foldedValue: string): SpanEdit {
  const eq = tok.value.indexOf("=")
  if (eq > 0) {
    const lhs = tok.value.slice(0, eq)
    if (isEnvIdentifier(lhs) || lhs.startsWith("-")) {
      const rhsStart = tok.charEnds[eq]
      const rhsRawLen = tok.end - rhsStart
      const foldedRhs = foldedValue.slice(eq + 1)
      if (rhsRawLen >= 2) {
        const openCh = source[rhsStart]
        const closeCh = source[tok.end - 1]
        if (openCh === '"' && closeCh === '"' && tok.charStarts[eq + 1] === rhsStart + 1) {
          return { start: rhsStart + 1, end: tok.end - 1, replacement: escapeDoubleQuoted(foldedRhs) }
        }
        if (openCh === "'" && closeCh === "'" && tok.charStarts[eq + 1] === rhsStart + 1 && !foldedRhs.includes("'")) {
          return { start: rhsStart + 1, end: tok.end - 1, replacement: foldedRhs }
        }
      }
      return { start: tok.start, end: tok.end, replacement: formatWord(foldedValue, tok.quote) }
    }
  }

  if (tok.quote === "double" && tok.end - tok.start >= 2 && source[tok.start] === '"' && source[tok.end - 1] === '"') {
    return { start: tok.start + 1, end: tok.end - 1, replacement: escapeDoubleQuoted(foldedValue) }
  }
  if (tok.quote === "single" && tok.end - tok.start >= 2 && source[tok.start] === "'" && source[tok.end - 1] === "'" && !foldedValue.includes("'")) {
    return { start: tok.start + 1, end: tok.end - 1, replacement: foldedValue }
  }
  return { start: tok.start, end: tok.end, replacement: formatWord(foldedValue, tok.quote) }
}

function mapNestedEditsToOuter(
  tok: SpanWordToken,
  innerSource: string,
  innerEdits: readonly SpanEdit[],
  out: SpanEdit[],
): void {
  if (!innerEdits.length) return

  if (tok.quote === "mixed" || tok.quote === "none") {
    const rewritten = applySpanEdits(innerSource, innerEdits)
    out.push({ start: tok.start, end: tok.end, replacement: formatWord(rewritten, tok.quote) })
    return
  }

  if (tok.quote === "single") {
    const canSpliceAll = innerEdits.every(
      (e) =>
        e.start < innerSource.length &&
        e.end > e.start &&
        e.end <= innerSource.length &&
        !e.replacement.includes("'"),
    )
    if (!canSpliceAll) {
      const rewritten = applySpanEdits(innerSource, innerEdits)
      out.push({ start: tok.start, end: tok.end, replacement: formatWord(rewritten, tok.quote) })
      return
    }
    for (const e of innerEdits) {
      out.push({
        start: tok.charStarts[e.start],
        end: tok.charEnds[e.end - 1],
        replacement: e.replacement,
      })
    }
    return
  }

  // `double` quote: splice escaped replacements cleanly when every inner span maps within tok.value.
  const canSpliceAll = innerEdits.every(
    (e) => e.start < innerSource.length && e.end > e.start && e.end <= innerSource.length,
  )
  if (!canSpliceAll) {
    const rewritten = applySpanEdits(innerSource, innerEdits)
    out.push({ start: tok.start, end: tok.end, replacement: formatWord(rewritten, tok.quote) })
    return
  }
  for (const e of innerEdits) {
    out.push({
      start: tok.charStarts[e.start],
      end: tok.charEnds[e.end - 1],
      replacement: escapeDoubleQuoted(e.replacement),
    })
  }
}

function summarizePrimaryWords(
  source: string,
  words: SpanWordToken[],
  depth: number,
  isEnvBuiltin: boolean,
  cmdStart: number,
): string {
  const stripped = words.slice(cmdStart)
  if (!stripped.length) {
    const formatted: string[] = []
    for (const tok of words) {
      const assign = parseEnvAssignment(tok.value)
      if (assign && shouldRedactAssignment(assign.name, assign.value, true)) {
        formatted.push(`${assign.name}=${REDACTED_MARKER}`)
        continue
      }
      const folded = foldPathValue(tok.value)
      formatted.push(folded !== tok.value ? formatWord(folded, tok.quote) : source.slice(tok.start, tok.end))
    }
    return formatted.join(" ")
  }

  const cArgIdx = depth < MAX_SHELL_UNWRAP_DEPTH ? extractShellWrapperArgIndex(stripped) : null
  if (cArgIdx !== null) {
    const inner = analyzeShellCommand(stripped[cArgIdx].value, depth + 1)
    if (inner.summary) return inner.summary
  }

  const formatted: string[] = []
  for (let i = 0; i < stripped.length; i++) {
    const tok = stripped[i]
    if (i === 0 && isBinExecutablePath(tok.value)) {
      formatted.push(formatWord(commandBasename(tok.value), tok.quote))
      continue
    }
    const assign = parseEnvAssignment(tok.value)
    if (assign && shouldRedactAssignment(assign.name, assign.value, isEnvBuiltin)) {
      formatted.push(`${assign.name}=${REDACTED_MARKER}`)
      continue
    }
    const folded = foldPathValue(tok.value)
    formatted.push(folded !== tok.value ? formatWord(folded, tok.quote) : source.slice(tok.start, tok.end))
  }
  return formatted.join(" ")
}

function analyzeShellCommand(
  source: string,
  depth: number,
): { summary: string; redactionEdits: SpanEdit[]; sanitizedEdits: SpanEdit[] } {
  if (!source.trim()) return { summary: "", redactionEdits: [], sanitizedEdits: [] }

  const tokens = tokenizePosixShellWithSpans(source)
  if (!tokens.length) return { summary: source.trim(), redactionEdits: [], sanitizedEdits: [] }

  const segments = splitSegments(tokens).filter((s) => s.words.length > 0)
  if (!segments.length) return { summary: source.trim(), redactionEdits: [], sanitizedEdits: [] }

  const redactionEdits: SpanEdit[] = []
  const sanitizedEdits: SpanEdit[] = []

  const segmentInfos = segments.map((seg) => {
    const words = seg.words
    const stripped = unwrapEnvAndLeadingAssigns(words)
    const isEnvBuiltin = stripped.length > 0 && ENV_ASSIGNMENT_BUILTINS.has(commandBasename(stripped[0].value))
    const cmdStart = words.length - stripped.length
    const relCArgIdx = depth < MAX_SHELL_UNWRAP_DEPTH ? extractShellWrapperArgIndex(stripped) : null
    const cArgIdx = relCArgIdx !== null ? cmdStart + relCArgIdx : null

    for (let i = 0; i < words.length; i++) {
      const tok = words[i]
      if (cArgIdx !== null && i === cArgIdx) {
        const inner = analyzeShellCommand(tok.value, depth + 1)
        mapNestedEditsToOuter(tok, tok.value, inner.redactionEdits, redactionEdits)
        mapNestedEditsToOuter(tok, tok.value, inner.sanitizedEdits, sanitizedEdits)
        continue
      }

      const isEnvPosition = isEnvBuiltin || i < cmdStart
      const assign = parseEnvAssignment(tok.value)
      if (assign && shouldRedactAssignment(assign.name, assign.value, isEnvPosition)) {
        const edit = makeRedactionEdit(source, tok, assign.eqIndex)
        redactionEdits.push(edit)
        sanitizedEdits.push(edit)
        continue
      }

      const folded = foldPathValue(tok.value)
      if (folded !== tok.value) {
        sanitizedEdits.push(makeFoldedValueEdit(source, tok, folded))
      }
    }

    return { words, opAfter: seg.opAfter, isEnvBuiltin, cmdStart }
  })

  let primaryIndex = segmentInfos.findIndex((seg) => !isBootstrapSegment(seg.words))
  if (primaryIndex < 0) {
    primaryIndex = segmentInfos.length - 1
  }

  const first = segmentInfos[primaryIndex]
  const summaryParts: string[] = [
    summarizePrimaryWords(source, first.words, depth, first.isEnvBuiltin, first.cmdStart),
  ]
  let cursor = primaryIndex
  while (
    summaryParts.length < MAX_PIPELINE_SEGMENTS &&
    segmentInfos[cursor].opAfter === "|" &&
    cursor + 1 < segmentInfos.length
  ) {
    cursor++
    const next = segmentInfos[cursor]
    summaryParts.push(summarizePrimaryWords(source, next.words, depth, next.isEnvBuiltin, next.cmdStart))
  }

  return {
    summary: summaryParts.filter(Boolean).join(" | "),
    redactionEdits,
    sanitizedEdits,
  }
}

/**
 * Distill a raw shell command into:
 * - `summary`: concise primary command with bootstrap prefixes stripped and paths folded
 * - `sanitizedFull`: full command with sensitive vars redacted and long paths folded in-place
 * - `redactedCommand`: verbatim command with only sensitive vars redacted in-place
 */
export function summarizeShellCommand(raw: string): ShellCommandSummary {
  const trimmed = raw.trim()
  if (!trimmed) return { summary: "", sanitizedFull: "", redactedCommand: "" }
  const res = analyzeShellCommand(trimmed, 0)
  return {
    summary: res.summary,
    sanitizedFull: applySpanEdits(trimmed, res.sanitizedEdits),
    redactedCommand: applySpanEdits(trimmed, res.redactionEdits),
  }
}
