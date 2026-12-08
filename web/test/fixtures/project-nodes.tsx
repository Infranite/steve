import { mountFixture } from "./mount"
import "../../src/index.css"
import { Toaster } from "@/components/ui/toaster"
import { SidebarInset, SidebarProvider } from "@/components/ui/sidebar"
import { NewProjectDialog, ProjectsView, ProjectView } from "../../src/projects"
import { st } from "../../src/store"

const params = new URLSearchParams(location.search)
document.documentElement.classList.toggle(
  "dark",
  params.get("theme") === "dark" || (!params.has("theme") && matchMedia("(prefers-color-scheme: dark)").matches),
)

const role = params.get("role") ?? "admin"
st.owner = role === "admin"
st.me = role === "admin"
  ? { user_id: "u_admin", name: "Admin", login: "admin", role: "owner" }
  : { user_id: "u_owner", name: "Owner", login: "owner", role: role === "member" ? "member" : "owner" }
st.workspace = {
  id: "ws_1",
  name: "Personal",
  description: "",
  item_prefix: "ST",
  sort: 0,
  created: 1,
  role: role === "member" ? "member" : "owner",
}
st.workspaces = [st.workspace]
st.bots = {}
st.projects = [
  {
    id: "prj_1",
    workspace_id: "ws_1",
    name: "Core App",
    description: "Main application repository",
    device_id: "hub",
    path: "/srv/code/core-app",
    kind: "git",
    worktree: true,
    default_bot: null,
    remote_url: "https://github.com/example/broken.git",
    default_branch: "main",
    release: null,
    review_skill_id: null,
    pre_merge_checks: [
      { kind: "monotonic_lock_file", name: "migrations-lock", path: "migrations/LOCK", line_regex: "^(\\d+)\\.sql\\b" },
    ],
    archived: false,
    created: 1,
    updated: 100,
  },
  {
    id: "prj_portable",
    workspace_id: "ws_1",
    name: "Portable Repo",
    description: "Checked out on demand",
    device_id: "",
    path: "",
    kind: "git",
    worktree: true,
    default_bot: null,
    remote_url: "https://github.com/example/portable.git",
    default_branch: "develop",
    release: null,
    review_skill_id: null,
    pre_merge_checks: [],
    archived: false,
    created: 2,
    updated: 101,
  },
]

const view = params.get("view") ?? "project"
const content =
  view === "dialog"
    ? <NewProjectDialog />
    : view === "list"
      ? <ProjectsView />
      : <ProjectView id={params.get("id") ?? "prj_1"} />

void mountFixture(
  <SidebarProvider>
    <SidebarInset className="relative min-w-0 overflow-hidden">
      <div className="min-h-0 flex-1">{content}</div>
    </SidebarInset>
    <Toaster />
  </SidebarProvider>,
)
