import assert from "node:assert/strict"
import { test } from "node:test"
import {
  describeSteveTool,
  formatSteveToolFallback,
  resolveSteveToolLabel,
  stripStevePrefix,
  unwrapSteveTool,
} from "../src/data/steve-tool-display.ts"

test("stripStevePrefix strips MCP server and Steve prefixes cleanly", () => {
  assert.equal(stripStevePrefix("mcp__steve__steve_digest_read"), "steve_digest_read")
  assert.equal(stripStevePrefix("mcp_steve_steve_tool_call"), "steve_tool_call")
  assert.equal(stripStevePrefix("mcp__custom__foo_bar"), "foo_bar")
  assert.equal(stripStevePrefix("steve_digest_batch"), "steve_digest_batch")
})

test("unwrapSteveTool unwraps object and JSON-string steve_tool_call payloads", () => {
  const fromObj = unwrapSteveTool("mcp__steve__steve_tool_call", {
    name: "mcp_steve_steve_digest_read",
    arguments: { packet: "pkt_42", chunk: 2 },
  })
  assert.equal(fromObj.tool, "steve_digest_read")
  assert.deepEqual(fromObj.args, { packet: "pkt_42", chunk: 2 })

  const fromStr = unwrapSteveTool(
    "steve_tool_call",
    JSON.stringify({
      name: "steve_digest_chunk",
      arguments: JSON.stringify({ summary: "Confirmed Friday deploy window" }),
    }),
  )
  assert.equal(fromStr.tool, "steve_digest_chunk")
  assert.deepEqual(fromStr.args, { summary: "Confirmed Friday deploy window" })

  const passthrough = unwrapSteveTool("mcp_steve_steve_digest_batch", { limit: 8 })
  assert.equal(passthrough.tool, "steve_digest_batch")
  assert.deepEqual(passthrough.args, { limit: 8 })
})

test("formatSteveToolFallback and resolveSteveToolLabel never return placeholder Steve", () => {
  assert.equal(formatSteveToolFallback("mcp__steve__steve_digest_read"), "digest read")
  assert.equal(formatSteveToolFallback("steve"), "steve")
  assert.equal(
    resolveSteveToolLabel("mcp__steve__steve_tool_call", () => "Steve"),
    "tool call",
  )
  assert.equal(
    resolveSteveToolLabel("steve_digest_read", (name) => (name === "steve_digest_read" ? "Read digest chunk" : undefined)),
    "Read digest chunk",
  )
})

test("describeSteveTool extracts concise descriptions and ignores Steve placeholders", () => {
  assert.equal(describeSteveTool("steve_digest_batch", { limit: 12 }), "limit 12")
  assert.equal(describeSteveTool("steve_digest_read", { packet: "pkt_9", chunk: 1 }), "pkt_9 #1")
  assert.equal(
    describeSteveTool("steve_digest_chunk", { summary: "Line 1 summary\nLine 2 ignored", packet: "pkt_9" }),
    "Line 1 summary",
  )
  assert.equal(describeSteveTool("steve_digest_finish", { conv: "room_alpha" }), "room_alpha")
  assert.equal(describeSteveTool("steve_unknown", undefined, "Steve"), "")
  assert.equal(describeSteveTool("steve_unknown", undefined, "  real target  "), "real target")
})
