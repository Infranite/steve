import { StrictMode, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { AboutVersions } from "../../src/version"
import { st } from "../../src/store"
import { HubUpdateNotice } from "../../src/shell"
import { draftKey, readDraft, saveDraft } from "../../src/composer-draft"
const q = new URLSearchParams(location.search)
st.version = q.get("hub") ?? "fixture-hub-version"
st.webVersion = ""
st.buildChannel = q.get("channel") || null
st.buildCommit = q.get("commit") || null
// ?update=<version>: what /api/shell says the Hub found on its own
const found = q.get("update")
st.update = found ? { version: found, owner: true } : null
function Fixture() {
  const key = draftKey("test", "chat", "upgrade-draft")
  const [text, setText] = useState(() => readDraft(key).text)
  return <main style={{ maxWidth: 760, margin: "auto", padding: 20 }}>
    <label>对话草稿<textarea aria-label="对话草稿" value={text} onChange={e => { setText(e.target.value); saveDraft(key, { text: e.target.value, files: [], mentions: [] }) }} /></label>
    <nav aria-label="sidebar"><HubUpdateNotice /></nav>
    <AboutVersions />
  </main>
}
createRoot(document.getElementById("root")!).render(<StrictMode><Fixture /></StrictMode>)
