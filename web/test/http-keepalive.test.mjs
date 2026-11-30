import assert from "node:assert/strict"
import http from "node:http"
import test from "node:test"
import {
  createTestHttpServer,
  drainRequest,
  TEST_HTTP_HEADERS_TIMEOUT_MS,
  TEST_HTTP_KEEP_ALIVE_TIMEOUT_MS,
} from "./fixtures/http-server.ts"

function sendRequest(agent, url, { method = "GET", headers = {}, body } = {}) {
  return new Promise((resolve, reject) => {
    let reusedSocket = false
    const req = http.request(url, { method, agent, headers }, (res) => {
      const chunks = []
      res.on("data", (chunk) => chunks.push(chunk))
      res.on("end", () => {
        resolve({
          status: res.statusCode ?? 0,
          body: Buffer.concat(chunks).toString("utf8"),
          reusedSocket,
        })
      })
    })
    req.on("socket", (socket) => {
      reusedSocket = req.reusedSocket
      void socket
    })
    req.on("error", reject)
    if (body !== undefined) req.write(body)
    req.end()
  })
}

test("createTestHttpServer configures keepAliveTimeout above Playwright UI gaps", () => {
  const server = createTestHttpServer((_req, res) => {
    res.writeHead(200)
    res.end("ok")
  })
  assert.equal(server.keepAliveTimeout, TEST_HTTP_KEEP_ALIVE_TIMEOUT_MS)
  assert.equal(server.headersTimeout, TEST_HTTP_HEADERS_TIMEOUT_MS)
  assert.ok(server.keepAliveTimeout >= 60_000)
  assert.ok(server.headersTimeout > server.keepAliveTimeout)
})

test("createTestHttpServer and drainRequest preserve pooled keep-alive sockets across idle gap and POST body", async () => {
  const server = createTestHttpServer(async (req, res) => {
    if (req.url === "/api/workspaces/other/switch" && req.method === "POST") {
      await drainRequest(req)
      res.writeHead(200, { "content-type": "application/json" })
      res.end('{"ok":true}')
      return
    }
    res.writeHead(200, { "content-type": "application/json" })
    res.end('{"status":"ok"}')
  })
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve))
  const port = server.address().port
  const base = `http://127.0.0.1:${port}`
  const agent = new http.Agent({ keepAlive: true })

  try {
    const first = await sendRequest(agent, `${base}/auth/dev`)
    assert.equal(first.status, 200)
    assert.equal(first.reusedSocket, false)

    await new Promise((resolve) => setTimeout(resolve, 50))

    const switched = await sendRequest(agent, `${base}/api/workspaces/other/switch`, {
      method: "POST",
      headers: { "content-type": "application/json", "content-length": "2" },
      body: "{}",
    })
    assert.equal(switched.status, 200)
    assert.equal(switched.body, '{"ok":true}')
    assert.equal(switched.reusedSocket, true)

    const followUp = await sendRequest(agent, `${base}/api/files/f1`)
    assert.equal(followUp.status, 200)
    assert.equal(followUp.reusedSocket, true)
  } finally {
    agent.destroy()
    server.closeAllConnections()
    await new Promise((resolve) => server.close(resolve))
  }
})

test("short server keepAliveTimeout closes idle socket unlike createTestHttpServer over the same delay", async () => {
  let shortClosed = false
  const shortServer = http.createServer((_req, res) => {
    res.writeHead(200)
    res.end("ok")
  })
  shortServer.keepAliveTimeout = 25
  shortServer.headersTimeout = 50
  shortServer.on("connection", (socket) => {
    socket.once("close", () => {
      shortClosed = true
    })
  })

  let keepAliveClosed = false
  const testServer = createTestHttpServer((_req, res) => {
    res.writeHead(200)
    res.end("ok")
  })
  testServer.on("connection", (socket) => {
    socket.once("close", () => {
      keepAliveClosed = true
    })
  })

  await Promise.all([
    new Promise((resolve) => shortServer.listen(0, "127.0.0.1", resolve)),
    new Promise((resolve) => testServer.listen(0, "127.0.0.1", resolve)),
  ])
  const shortAgent = new http.Agent({ keepAlive: true })
  const testAgent = new http.Agent({ keepAlive: true })

  try {
    await Promise.all([
      sendRequest(shortAgent, `http://127.0.0.1:${shortServer.address().port}/ping`),
      sendRequest(testAgent, `http://127.0.0.1:${testServer.address().port}/ping`),
    ])

    await new Promise((resolve) => setTimeout(resolve, 60))

    assert.equal(shortClosed, true, "short keepAliveTimeout server closes idle keep-alive socket")
    assert.equal(keepAliveClosed, false, "createTestHttpServer keeps idle keep-alive socket open")
  } finally {
    shortAgent.destroy()
    testAgent.destroy()
    shortServer.closeAllConnections()
    testServer.closeAllConnections()
    await Promise.all([
      new Promise((resolve) => shortServer.close(resolve)),
      new Promise((resolve) => testServer.close(resolve)),
    ])
  }
})
