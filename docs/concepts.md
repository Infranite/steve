<p>
  <a href="../README.md">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/brand/steve-logo-horizontal-dark.svg">
      <img src="assets/brand/steve-logo-horizontal-light.svg" alt="Steve" height="36">
    </picture>
  </a>
</p>

# Core Concepts

This guide explains the domain model behind Steve: how conversations become tracked work, how decisions are consolidated, how harnesses are governed without rewriting their settings, and where boundaries sit.

## Steve as coordinator

In a Steve workspace, **Steve** (the main bot) is the **coordinator**, not an implicit worker.

- When a message becomes a tracked item, Steve dispatches it to a configured worker **Bot** (or a workspace **Team** of Bots bound to specific execution Nodes). Steve itself is never silently picked as an automatic item executor.
- If no eligible worker Bot can take the work (none enabled, or a Team has no reachable Node/Bot), Steve still creates the item unassigned and opens a single deduplicated **No executor** (`no_executor`) decision card with rejection reasons and an optional Bot proposal. A workspace's `noExecutor` policy (`Ask` by default, or `Steve`) controls whether Steve asks first or accepts deferred execution.
- In the **instance owner's private main conversation**, asking Steve to inspect, organize, or fix something on the Hub host lets inline execution run with that OS user's permissions while `steve-confine` keeps Steve's own keys, database, and binaries out of reach. For all other contexts, inline research is read-only across three layers (adapter `plan` mode, ACP kind/path guard, OS read-only sandbox).

## Chat routing and durable threads

Every message in the main conversation passes through a per-space serial durable reply pipeline (`thread_reply_tasks` with lease fencing, idempotency keys, and immutable `thread_reply_receipts`):

- **Deterministic shortcuts first**: Explicit commands (`/汇报`), `@Bot` mentions, quoted item focus, short confirmations of an open offer, onboarding, and obvious greetings bypass the router model completely.
- **Nine routes**: When classification is needed, the router proposes one of `answer`, `research`, `item`, `suggest`, `ask`, `supplement`, `status`, `config`, or `reroute`. Code-level guards can overrule the model (for example, preventing a closed item from being silently supplemented, or preferring read-only research plus an offer over prematurely creating an item).
- **Conversational configuration**: Requests like *"Use Opus for the backend bot"* draft field-level changes through `steve-modules` transactional SQLite changesets with conflict checks (`409`) and 24-hour undo across restarts.
- **Interactive surfaces (A2UI)**: Replies may include `a2ui` blocks (forms, choices, tabs, charts) rendered declaratively by the client with no arbitrary code execution and single-submission semantics across tabs and reloads.

## Items and delivery semantics

An **Item** is the unit of tracked work.

- **Lifecycle**: `ready → active → closing → closed`, plus `paused`. Reopening a closed item starts a new cycle (`cycle + 1`) while preserving prior cycles, plans, and deliveries.
- **Five-gate closing**: Moving through `closing` freezes the git worktree's content-addressed result and checks five gates before closing: (1) no active turns or queued human messages, (2) no open required operations (such as an in-flight release), (3) the frozen result has not drifted or is verified on the default branch, (4) acceptance is settled (`automatic` by default, `human`, or `waived`), and (5) no open question or approval was raised after close began.
- **Type and Delivery tags**: Each item carries one **Type** tag (`Fix`, `Feature`, `Docs`, `Refactor`, `Ops`, `Chore`) and multi-select **Delivery** tags (`Plan`, `Code`, `Report`, `Content`, `Data`, `Operation`) so outcomes are distinguished from work categories.
- **Design gate**: When a goal asks for a design without authorizing implementation, the delivered design pauses for an explicit decision (`implement`, `keep design only`, or `revise`). Workspace permission levels cannot bypass this gate.
- **Goal edits**: Editing an item's goal sends the updated version (`vN`) directly to the running session without replacing the session behind the agent's back.
- **Worktrees, outputs, and preview links**: Git items run in isolated worktrees on `steve/<id>` branches with disk-floor protection. Non-Git deliverables persist in `<STEVE_HOME>/workspaces/<item>/outputs`. Bots (`steve_deliver_file`) and humans (`steve publish <file|folder>`) can publish immutable Hub-hosted preview links (static HTML by default, or an isolated sandboxed interactive frame with no access to Steve or the network) and optional revocable share tokens.
- **Pull request merging**: For git projects with a *merged* (or *merged and tagged*) completion rule, agents commit and open a pull request on the host but never push or merge the default branch. Steve never enables host auto-merge; after acceptance and a human merge approval bound to the exact repository, PR number, full head SHA, and item cycle, Steve merges once CI passes via `gh pr merge --match-head-commit`.
- **Dependencies and forks**: Prerequisite graphs are cycle-checked and governed by durable `WaitContract` timeouts. Any point in a session transcript can be forked into a new session or child item and inspected in the relation graph.

## Decisions (single entry)

Every human action — reviews, approvals, agent questions, proposals, failures, and confirmations — lands in one place: **Decisions** (`#/inbox`, Chinese: **待我决定**).

- **Six kinds**: `accept` (Review), `approve` (Approval), `ask` (Question), `propose` (Proposal), `fail` (Problem), and `confirm` (Confirm).
- **Three tiers**:
  - `decide`: Actionable cards counted in the sidebar badge (delivery reviews, SHA-pinned PR merges, ACP tool permissions, agent questions, `no_executor` coordinator cards, `handoff_unavailable`, vault `secret_use`, design gates, mail send approvals, project `AGENTS.md` proposals, flow approvals, and `bot_notice_proposal` cards for spaces explicitly set to `item`).
  - `draft`: Grouped outbound channel reply drafts (no badge noise).
  - `folded`: Collapsed one-line entries (already replied, expired, unsendable, or `low_priority` such as `auto`-mode `bot_notice_proposal` cards, which expire after 24 hours) expandable in place.
- **Fact-driven lifecycle & proposal settlement**:
  - Open cards follow their live domain facts: outbound `fail/chan_message` cards expire when the message leaves `failed`/`unknown` or relinks to a newer card, and CI rerun/failure cards expire when the PR closes/merges, required checks pass, or the target SHA is verified superseded.
  - Expiring or dismissing an open `propose` card on an item cancels its proposed item cycle (without undo) when that cycle has not started work yet (`ready`, or `paused` with no session in the current cycle); already-started or closing cycles settle only the card, and starting work supersedes open `propose` cards on that item. Unanswered bot-notice proposals expire after 24 hours; other unanswered proposals expire after 7 days.
- Decisions support **Snooze** and a **Handled** tab covering the last 7 days with 24-hour undo where reversible.

## Proposal Pool (`#/proposals`)

**Proposals** are a first-class workspace object (separate from tracked **Items** and immediate **Decisions**) for ideas, non-urgent requests, and work/life/code improvements that can wait or that the owner chooses to park (*"先放着"*).

- **Existing-exit capture**: Captures parked chat offers (`park: true`), delivery report follow-ups, non-urgent channel or mail requests, deferred page feedback annotations (`#/items/{id}` *"我再想想"*), post-merge review follow-ups, flow `item.create` `mode=propose` suggestions, Steve-discovered issues, and manual notes. Pure maintenance changes are skipped and logged to the Proposal audit log (`#/proposals/audit`).
- **Deterministic + model-assisted linking & dedupe**: First links by deterministic clues (same person, channel thread, mail thread, project, or related item) and uses model judgment only for ambiguous cases, storing explicit `link_reason`. Repeated mentions increment `occurrences` rather than creating duplicates and wake the proposal once `repetition_wake_threshold` is reached. Proposals are indexed under **Records** (`steve_proposals_search`) and never mixed into Personal Knowledge.
- **Triage, wake-up, and weekly cap**: The main page shows **Needs Attention** (capped at 5 initially with capability cue), single-line stale/observing hints, and collapsible **Resting** groups toggleable between **By project** (default) and **By tag**. **Settings → Proposal Pool** (`#/settings/proposals`) supports two weekly auto-ingest cap modes — **Unlimited** or **Limited** (`5–200`, default `35`, overflowing into `observing`) — with two-step confirmation showing before/after diff and undoable audit logging.
- **Single-project synthesis into parent items**: Within one project group, selecting multiple proposals merges their structured quotes, options, and linked people deterministically into a parent synthesis **Item**, marks the source proposals `started`, runs `steve_workflow_run` child tasks, allows returning individual unsplit or declined proposals to `resting`, marks source proposals `done` when the parent finishes, and returns them to `resting` if dropped.
- **Optional external sync plugins**: Core works standalone with zero external dependencies; optional plugins (such as GitHub issues or Feishu tasks) mirror status changes bidirectionally when enabled.

## Permissions

Steve separates **Hub administration** (`users.role = "owner"`, checked uniformly for instance-wide Node management, built-in `local` Node maintenance, client/access oversight, and Hub upgrades) from **workspace ownership** (`workspace_members.role = "owner"`, scoped to settings, bots, and approvals inside a single workspace). Owning a workspace does not grant Hub admin authority, and being a Hub admin does not make an account the owner of workspaces it only belongs to as a member.

Steve does not simulate automatic approvals or rewrite your harness configuration files. Each workspace has a three-level **Permissions** setting (`ApprovalMode`: `ask`, `auto`, `full_access`), controlled only by the workspace owner and defaulting to **Ask**.

- **Ask (`ask`)**: Sessions use the harness's asking mode. Permission requests that reach Steve open a decision card for the owner.
- **Auto (`auto`)**: Requests `PermissionMode::Auto` only on harnesses that declare native automatic approval (`native_approval`). Unsupported or refusing harnesses are shown honestly as unsupported or refused — never simulated.
- **Full access (`full_access`)**: Requests the harness's declared full-access mode (`modes.full_access`, `mode_args.full_access`, or `mode_meta.full_access`). Switching to **Full access** requires confirming a risk dialog in the UI (and `confirmed: true` in the API) stating that the harness stops asking before commands, can modify/delete writable files and use the network, Steve's sandbox still protects Steve's own files, and self-sandboxed harnesses (`nested_sandbox = false`) running outside Steve's sandbox can still reach those files.

| Harness | Auto | Full access |
| --- | --- | --- |
| Claude Code | `auto` | `bypassPermissions` |
| Codex | `agent` (inside Steve's sandbox its inner Seatbelt cannot start; `auto_review` auto-approves safe escalated commands and denies/escalates risky ones) | `agent-full-access` (skips inner sandbox, 0 prompts; still inside Steve's sandbox) |
| Antigravity CLI | `auto` (inside Steve's sandbox its own terminal sandbox cannot start; its classifier lets safe commands run and asks before risky ones) | `--dangerously-skip-permissions` (still inside Steve's sandbox) |
| goose | `smart_approve` | `auto` |
| Mistral Vibe | `smart-approve` | `auto-approve` |
| Kimi Code | `yolo` | `auto` |
| Pi | Unsupported | Native (`full_access_only`) |
| Other built-ins declaring full access (Gemini CLI, GitHub Copilot CLI, Qwen Code, Grok Build, Factory Droid, CodeBuddy Code, Qoder CLI) | Unsupported | Declared `modes.full_access` / `mode_meta.full_access` |
| OpenCode, Kilo Code, Cursor, Kiro CLI | Unsupported | Unsupported |

- **Two-layer permission architecture**:
  - **Layer 1 (harness-native modes)**: Controlled by workspace **Permissions** (`ask`, `auto`, `full_access`) and applied natively by each harness session.
  - **Layer 2 (Delegated approval / 替我审批)**: Optional opt-in reviewer behind Layer 1 that evaluates eligible open owner decision cards across configured categories (`tool_call`, `question`, `action` disabled by default and reject/escalate only, `stall`, `acceptance`) once via the smart model tier, enforces hard deterministic non-overridable red lines (`action` never auto-approves; `tool_call` is restricted to a structured read-only/search allowlist over full `runtime_permissions.request`; `question` requires an explicit owner item goal and escalates multi-option/design choices or owner interactive actions; manual login/QR/OTP/2FA, protected `.steve`/credential paths, destructive or over-length commands, external sends/deploys/charges/permission changes, and deliveries with failing or missing checks are all escalated), requires confidence at or above the configured threshold (`50–99%`, default `80%`), records delegated acceptance under `ClosePolicy::Delegated` (`delegated`) / `steve:delegated_approval`, and trips a manual-reset circuit breaker after 3 consecutive evaluation failures.
- **Invariants**:
  - `plan` and read-only sessions are never widened.
  - A Node owner's ceiling (`PolicyCeiling`) still caps the widest mode allowed on that Node.
  - Running turns keep their current mode; changes take effect at the next idle boundary or session open.
  - Hard red lines, vault secret use, release approvals, workflow run cards, and design decisions never auto-approve through Layer 2.

## Deterministic session handoff

When a session hits a provider quota limit, repeated provider errors, or an explicit owner handoff request (`HandoffReason::QuotaExhausted | ProviderError | OwnerRequest`), Steve performs a deterministic working-memory handoff:

- **Same Bot, fallback surface**: By default the item stays owned by the same Bot (preserving its identity, permissions, memories, and Team) and switches only its execution surface (`harness + model + effort`) from the Bot's configured fallback list.
- **Quota wait vs switch**: With `quotaAutoHandoff` enabled (default), Steve switches automatically unless the provider's quota reset is within `quotaWaitMinutes` (default `10`), in which case it waits for reset. If every fallback surface on that Bot is unavailable, Steve opens a `handoff_unavailable` coordinator card rather than switching Bots silently.
- **Offline Node handover**: If a remote Node goes offline with messages waiting for a session for at least `STEVE_NODE_HANDOFF_MIN` minutes (default `30`; `0` disables), Steve closes that session and continues the item on another eligible Node.

## Subagents and background tasks

Steve tracks subagents, background tasks, and harness-native workflows through structured `subtask` events in the `steve.v1` transcript rather than matching hardcoded tool names in the UI:

- Child tool calls nest under their parent subtask and deduplicate launcher rows.
- Verified runtime adapters (`Claude Code`, `Codex`, `Antigravity CLI`, `Kimi Code`, `Pi`) surface live status, step counts, elapsed time, and settle open subtasks when a turn ends. Explicitly reported per-subtask usage (`UsageScope::Subtask`) appears only in a row hover tooltip; unreported usage is omitted and never estimated.
- Item views unify both layers (`Parent item -> Workflow child items -> Child session subagents`) under the same status dots and title/progress layout, keeping active and failed subtasks visible while folding completed entries past `3`.
- Harnesses running without a verified subagent adapter (**Cursor**, **Gemini CLI**, **GitHub Copilot CLI**, and other `GenericAdapter` runtimes) **do not show subagents yet** (**Subagents are not shown yet** / 暂不展示子代理) unless they emit standard RFD `subagent_update` events — Steve never guesses from raw tool names.
- Active subtasks appear in the session header's running capsule and expose per-subtask **Cancel** whenever the adapter advertises `can_cancel`.

## Script workflows (`steve_workflow_run`)

When a tracked item has multiple modules, independent fixes, or requires an independent review gate, the parent item's agent can submit a sandboxed QuickJS ES module through the core tool `steve_workflow_run` (`agent`, `all`, `race`, `phase`, `state`, `log`). Each `agent(...)` call launches a tracked child item under the parent item:

- **Parent waiting and wake-up**: While a workflow run is active, the parent item enters the **Waiting for subtasks** view state (`ItemWait::Workflow` / **Wait**). The parent wakes automatically when the workflow finishes or when an owner decision resolves; if the parent already has an open owner question or approval card, the workflow wake-up is stored in `wf_deferred_wakeups` and delivered (alongside any remaining context) as soon as the last open card closes, or cleared if the cycle closes or the goal is superseded.
- **Call option IDs and fault pausing**: Call options `bot`, `team`, `project`, and `node` take **IDs** rather than display names (omit `bot` to use workspace placement). Deterministic dispatch errors (unknown ID, disabled Bot, missing project/team) pause the run (`script_fault` / `WfPauseReason::ScriptFault`) and open a `wf_run` fail card in **Decisions** instead of staying stuck in `running`. Repeated step failures likewise pause after `3` consecutive errors (`infrastructure_fault` / `WfPauseReason::InfrastructureFault`) with a `wf_run` fail card.
- **Independent review gate and `excluded`**: Calls marked `{ review: true }` exclude both the parent item's assigned Bot and every non-review worker Bot that ran in the workflow so reviewers cannot review their own work or act as a rubber stamp. Placement records skipped Bots under reason `excluded`. In a workspace with only two eligible Bots (the parent item's Bot plus one worker Bot), a `{ review: true }` call can have no eligible reviewer left and open a `no_executor` card; the owner can enable a third worker Bot, explicitly assign an uninvolved Bot on the card, or choose `single_session` / `cancel` on a `wf_run` card to proceed without an automated independent reviewer.
- **`wf_run` decision card options**:
  - `retry` — retry failed or placement-blocked calls on the current script without discarding completed child work.
  - `revise` — keep the run paused and wake the parent agent to submit an updated script version (`vN+1`).
  - `add_budget` — raise the run's call/review/revision budget and resume execution.
  - `single_session` — cancel remaining child work and return execution to the parent item's own session (`single_session_override`) so it can finish and deliver directly.
  - `cancel` — abort the workflow run while keeping the workflow delivery gate closed (delivery remains blocked until the parent submits a new script or the owner grants `single_session`).

## Identity, avatars, and navigation

- **Avatar as identity**: Every actor resolves to one of five kinds (`person`, `bot`, `system`, `org`, `team`) rendered through a single `ActorAvatar` component. People show circular photos or deterministic initials; Bots show distinct customizable robot avatars; harnesses and model makers are shown separately via `HarnessMark` and `ModelMark` inside `SessionIdentity` (`Bot · Harness · Model · Node · Status`).
- **Menu information architecture**: The desktop sidebar organizes workspaces into five scannable groups — Primary (`Chat`, `Decisions`, `Items`, `Proposals`, `Projects`), Schedule (`Calendar` with next meeting time, `My todos` with due count), Messages & people (`Feed`, `Chats`, `Mail`, `Contacts`), Library (`Knowledge`, `Connections`), and Bots & automation (`Bots`, `Conversations`, `Automation`, `Capabilities`, `Signals`) — with **Stats** pinned in the footer alongside the **Account** menu (`Me`, `Devices`, `Accounts`, `Settings`, `Sign out`) and theme toggle. On phones, a five-tab bottom bar (`Chat`, `Decisions`, `Items`, `Calendar`, `My todos`) pairs with a top-left **Me** hub.

## Knowledge, digest, and people

- **Redefined knowledge boundary**: Personal knowledge stores **people, organizations, projects, owner preferences/rules, commitments, and owner-provided materials** (notes, files, memories, read-only folders such as a wiki or Obsidian vault). Work items and chat history are intentionally excluded from knowledge indexing and searched separately (`scope=records|all`, default `knowledge`).
- **Project `AGENTS.md` proposals**: Codebase engineering lessons discovered during work route to project proposals (`agents_proposal` confirmation cards on Project pages) rather than polluting personal memory; confirming records acceptance for a later PR without directly editing repositories.
- **Gated steward & disclosure levels**: Scheduled knowledge extraction is deterministically gated (`knowledge.steward.threshold`) so idle periods do not trigger model calls. Every entry carries a disclosure level (`public`, `conclusion`, `reasoning`, `never`). Secrets and `never` entries are never indexed. Outbound messages to external audiences pass both deterministic rules and a cross-model audit (`exclude_model` avoids the drafting model).
- **Conversation digest**: `steve-digest` deterministically windows and extracts facts from already-stored channel messages and mail threads for an opt-in ordinary Digest Bot — no automatic history/attachment download and no model calls inside the digest crate.
- **Contacts and teams**: Contacts, organizations, virtual or Feishu-synced teams (usable as visibility scopes), holdings, stewards, and reversible merges.

## Connections, automation, feed, and stats

- **Connections**: Built-in **Feishu / Lark** (QR bot + OAuth self, spaces, personas, thread-to-item routing), **Email** (IMAP/SMTP with IDLE push, sandboxed HTML, server-computed recipients, content-bound send approval + disclosure audit), **GitHub** (multiple personal and organization GitHub Apps or fine-grained PAT, per-App vault secrets and HMAC webhook verification isolated by `(workspace, app_id, installation_id)` with zero-side-effect ignoring of unbound repository webhooks — see [GitHub Apps and webhooks](deployment.md#github-apps-and-webhooks) — plus poll fallback, PR/issue linking, collaborator review routing, CI failure flowback, and platform-neutral automated PR review, bounded rework, and gated merge), **Calendar** (`steve-calendar`: read-only ICS subscription/upload and `calendar.v1` connector plugins, meeting deduplication, 4 read-only MCP tools), plus external `ext_ws` / `ext_ws.bot` plugins.
- **Automated Change-Request Loop (`change_request.*`)**: When a ready change request targeting the repository's default branch passes CI, Steve dispatches an independent reviewer Bot (`reviewer_bot_id != author_bot_id`) with the resolved `pr-review` skill and deterministic 3-tier classification (`blocking`, `should_fix`, `followup`). Only `blocking` blocks merge; external PRs only receive review comments, Steve-linked PRs dispatch bounded rework up to `MAX_REWORK_ROUNDS = 3` (reopening the original item via `supplement("new")` if open, or creating a linked item on the PR branch if closed) before escalating to owner confirmation, and clean reviews trigger head-pinned merges only after re-verifying head identity, PR CI, target-branch CI health, and declarative `pre_merge_checks`.
- **Automation (`steve-flow`)**: Durable step-committed graphs with 11 built-in node kinds (`trigger`, `filter`, `table`, `flow`, `wait`, `approve`, `action`, `script` in QuickJS, shell-quoted `cmd`, SSRF-guarded `http`, `bot`), versioned edits, dry runs, per-run cost budgets, natural-language/cron schedules, and deduplicated signals with one-click undoable corrections.
- **Feed & notifications**: Scheduled workspace reports (shared visibility, per-person read state) and opted-in private personal notifications (`work.item.done`, `briefing.ready`) with IANA timezone-aware quiet hours.
- **Stats & durable usage ledger**: Unified accounting across sessions, items, and workspace stats (including persisted one-shot Think/Research bills, Models.dev daily price sync, cache hit rate/savings, lead/cycle/wait time, first-pass rate, and rework) plus a `/api/stats/realtime` 10-second output TPS trend API.
