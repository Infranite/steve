//! Opening the database and the migration runner.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};

use crate::{Result, StoreError};

/// The migrations, in order. Index `i` brings the schema from version `i` to `i + 1`. A released one is
/// frozen (`migrations/LOCK`); a change goes into a new migration, with its columns added to the row
/// types (`row_types_follow_column_order` fails until they match).
pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001.sql"),
    include_str!("../migrations/002.sql"),
    include_str!("../migrations/003.sql"),
    // 1–3 are the schema of the TypeScript Hub this one replaced. Numbering from there: 4 shared base +
    // contacts, 5 accounts & vault, 6 signals & automation + schedules, 7 channels + Feishu, 8 knowledge,
    // 9 email, 10 GitHub, 11 channel poll cursors, 12 spaces outlive their connection. 4–11 are
    // `IF NOT EXISTS` and alter nothing existing; 12 rebuilds `spaces` (see `migrate`). Once these
    // reach a production database they are frozen, changes go into a new migration.
    include_str!("../migrations/004.sql"),
    include_str!("../migrations/005.sql"),
    include_str!("../migrations/006.sql"),
    include_str!("../migrations/007.sql"),
    include_str!("../migrations/008.sql"),
    include_str!("../migrations/009.sql"),
    include_str!("../migrations/010.sql"),
    include_str!("../migrations/011.sql"),
    include_str!("../migrations/012.sql"),
    // 13 is a comment-only placeholder that stays empty (the delivery queue takes the next free number);
    // versions are positions in this list, so it keeps the later ones in place. 14: the former approval engine.
    // 15: statistics. 16: thread routing. All new tables only.
    include_str!("../migrations/013.sql"),
    include_str!("../migrations/014.sql"),
    include_str!("../migrations/015.sql"),
    include_str!("../migrations/016.sql"),
    // 17: reasoning effort (conditional columns in run_pending for TS Hub compatibility).
    include_str!("../migrations/017.sql"),
    // 18: ownership: the `stewards` table and its one-time backfill.
    include_str!("../migrations/018.sql"),
    // 19: a space's attention (实时/不提醒/屏蔽) and voice, the `space_prefs` table.
    include_str!("../migrations/019.sql"),
    // 20: IM reactions (`chan_reactions`).
    include_str!("../migrations/020.sql"),
    // 21: the durable outbox (`outbox_events`, consumers, receipts, leases; [`crate::outbox`]).
    include_str!("../migrations/021.sql"),
    // 22: lossless, session-owned large event payloads.
    include_str!("../migrations/022.sql"),
    // 23: Feishu / Lark app registrations (`chan_app_registrations`, the PersonalAgent bootstrap).
    include_str!("../migrations/023.sql"),
    // 24: durable restart intents and dispatch receipts.
    include_str!("../migrations/024.sql"),
    // 25: provider lookup results and retry schedule.
    include_str!("../migrations/025.sql"),
    // 26: personal conversation-list preferences.
    include_str!("../migrations/026.sql"),
    // 27: the item lifecycle (phase, cycle, revision, closing intent, outcome) and its closed cycles.
    include_str!("../migrations/027.sql"),
    // 28: GitHub deliveries `received` until processed, with their source and payload.
    include_str!("../migrations/028.sql"),
    // 29: approved GitHub writes as rows, with an unknown state.
    include_str!("../migrations/029.sql"),
    // 30: what a channel send needs to be retried and accounted for.
    include_str!("../migrations/030.sql"),
    // 31: merge lanes: one per target, their requests and units (the merge window).
    include_str!("../migrations/031.sql"),
    // 32: model prices synced from Models.dev and the state of the sync.
    include_str!("../migrations/032.sql"),
    // 33: outputs delivered as records of the work, and the user's notes on outputs (ST-38).
    include_str!("../migrations/033.sql"),
    // 34: Node dispatch intents, execution projections and durable event inbox.
    include_str!("../migrations/034.sql"),
    // 35: indexes only, for lookups that scanned whole tables (send queue, tokens, subjects, stats polls).
    include_str!("../migrations/035.sql"),
    // 36: indexes for the coordinator's lookups in the Node event inbox and its pruning by age.
    include_str!("../migrations/036.sql"),
    // 37: Node permission cards (expiry, one answer each) and a Node session's desired config.
    include_str!("../migrations/037.sql"),
    // 38: paired Nodes, pairing codes (hashed) and the Node audit trail (N2).
    include_str!("../migrations/038.sql"),
    // 39: per-stream fault and the quarantine of conflicting Node events (N1-6).
    include_str!("../migrations/039.sql"),
    // 40: Node jobs (think calls, research runs), their one-model attempts, and commands that target them (N0d).
    include_str!("../migrations/040.sql"),
    // 41: an extension adapter's own poll cursors (`chan_cursors.token`).
    include_str!("../migrations/041.sql"),
    // 42: the connection a message was sent through, the provider's create time of a send, and
    // the remote's delivery ids per connection (`chan_message_seen`).
    include_str!("../migrations/042.sql"),
    // 43: the content key of a message (matching copies without a provider id) and the connection
    // that supplied a copy without one.
    include_str!("../migrations/043.sql"),
    // 44: the `message` row that began a Node message, by session and message id (a text delta's role).
    include_str!("../migrations/044.sql"),
    // 45: when a failing outbox delivery began failing; archived sessions compacted under keepSess.
    include_str!("../migrations/045.sql"),
    // 46: Steve's own seeded project releases through the merge lane, not ops/release.sh.
    include_str!("../migrations/046.sql"),
    // 47: a channel account's undo window before an approved message goes out (`send_delay_s`).
    include_str!("../migrations/047.sql"),
    // 48: the model a turn is booked under (`agent_turns.model`), for the rebuild and the hourly view.
    include_str!("../migrations/048.sql"),
    // 49: the inbound watermark: when a connection was last turned on, how late a channel message
    // may arrive, the history counts, and which messages were only recorded as history.
    include_str!("../migrations/049.sql"),
    // 50: path model S1: who a run works for (`items.requested_by`, `runtime_sessions.principal`,
    // `audience`), `bots.owner`, and `node_grants`, `node_roots`, `node_env`, with their backfill.
    include_str!("../migrations/050.sql"),
    // 51: durable multi-Bot work graphs, their unit attempts and replanning history.
    include_str!("../migrations/051.sql"),
    // 52: per-item prerequisite waiting and durable automatic continuation.
    include_str!("../migrations/052.sql"),
    // 53: path model S2: each Node session's view and its difference from today's roots, in shadow.
    include_str!("../migrations/053.sql"),
    // 54: bounded, item-scoped diagnostic capture and metadata.
    include_str!("../migrations/054.sql"),
    // 55: access tokens and the clients signed in with them (who connects, with what, by which route).
    include_str!("../migrations/055.sql"),
    include_str!("../migrations/056.sql"),
    include_str!("../migrations/057.sql"),
    include_str!("../migrations/058.sql"),
    include_str!("../migrations/059.sql"),
    // 59: Steve's own calls booked under their harness adapter (`claude-cli` → `claude-code`).
    include_str!("../migrations/060.sql"),
    // 60: a research run's session under a neutral name, with the harness adapter it belongs to.
    include_str!("../migrations/061.sql"),
    // 62: a Bot's own MCP servers (`bot_mcp_servers`); their secrets stay in the vault.
    include_str!("../migrations/062.sql"),
    // 63: a Bot's skills (`bot_skills`), written where its harness reads them when a session opens.
    include_str!("../migrations/063.sql"),
    // 64: what agents changed in the memories (`mem_changes`) and merges (`mem_supersedes`).
    include_str!("../migrations/064.sql"),
    // 65: the capabilities library: MCP servers, skills and A2A agents per workspace, assigned per
    // Bot (`bot_capabilities`); 62's and 63's rows move into it.
    include_str!("../migrations/065.sql"),
    // 66: how each session's last turn ended and whether you stopped it (`session_stops`), and each
    // turn by attempt (`session_turns`): its end judged once, a pause's stop kept.
    include_str!("../migrations/066.sql"),
    // 67: each device's concurrent sessions (`max_sessions`), enforced by the Hub: 32 by default,
    // 1–256, on the Hub's `devices` row and on each paired Node's `nodes` row.
    include_str!("../migrations/067.sql"),
    // 68: deterministic conversation digest intake and durable knowledge indexes.
    include_str!("../migrations/068.sql"),
    // 69: tool search: what each Bot keeps loaded (`bot_tool_pins`) and how often each tool was found
    // and called (`tool_usage`).
    include_str!("../migrations/069.sql"),
    // 70: expiring connector references bound to workspace, connection and account.
    include_str!("../migrations/070.sql"),
    // 71: durable output intents and manual/learned channel preferences.
    include_str!("../migrations/071.sql"),
    // 72: explicit personal notification policies and inbox, linked to E1 delivery receipts.
    include_str!("../migrations/072.sql"),
    include_str!("../migrations/073.sql"),
    // 74: persistent realtime output estimates and replay-safe block offsets.
    include_str!("../migrations/074.sql"),
    // 75: uncollected baselines, indexed coverage gaps and safe persisted stop boundaries.
    include_str!("../migrations/075.sql"),
    // 76: bound uncollected upgrade attempts with durable Node stop / unsent evidence.
    include_str!("../migrations/076.sql"),
    // 77: device configuration compare-and-swap revision.
    include_str!("../migrations/077.sql"),
    // 78–81: live attempt bills, durable gateway ownership/inbox and fair result recovery.
    include_str!("../migrations/078.sql"),
    include_str!("../migrations/079.sql"),
    include_str!("../migrations/080.sql"),
    include_str!("../migrations/081.sql"),
    // 82: immutable Hub-owned file deliveries and user-authorized expiring shares.
    include_str!("../migrations/082.sql"),
    // 83: a work unit's retries keep its child item; retired attempts are keyed by (item, attempt).
    include_str!("../migrations/083.sql"),
    // 84: a Node's choice whether its owner's sessions load the owner's personal harness config.
    include_str!("../migrations/084.sql"),
    include_str!("../migrations/085.sql"),
    // 86: the merge lane and the merge queue go (pull requests land changes); their open cards expire.
    include_str!("../migrations/086.sql"),
    // 87: deliveries without an item, their managing user and the interactive HTML switch.
    include_str!("../migrations/087.sql"),
    // 88: one space per platform chat: identities numbered per space with their platform and owner;
    // what each message is seen by.
    include_str!("../migrations/088.sql"),
    // 89: writes a channel refused for good (read-only connections, chats that refuse writes),
    // remembered for a day.
    include_str!("../migrations/089.sql"),
    // 90: the design gate is a switch on the item, off by default; only the owner turns it on.
    include_str!("../migrations/090.sql"),
    // 91: the model access setting for service sessions goes (harnesses use their own sign-in).
    include_str!("../migrations/091.sql"),
    // 92: the workflow statistics (#242): a session's first tool call; closing invalidations and pull
    // request merges become item marks (their timeline lines before, once).
    include_str!("../migrations/092.sql"),
    // 93: how far each user has read a channel conversation (unread counts in 对话).
    include_str!("../migrations/093.sql"),
    // 94: each Node's machine (`host`) and how its latest link arrived (`link`), for when it is away.
    include_str!("../migrations/094.sql"),
    // 95: the personal harness configuration default moves from each workspace to the Hub.
    include_str!("../migrations/095.sql"),
    // 96: per space, whether Steve replies for you on your own account (`space_prefs.reply_as_you`), and the
    // later message whose turn answers a message (`chan_messages.turn_of`).
    include_str!("../migrations/096.sql"),
    // 97: the composer's answer kept with a draft in your name (`chan_messages.composed`), per space what a bot's
    // message becomes on your own account (`space_prefs.bot_notices`), and how long an unanswered card about your
    // own account stays open (`channel_settings.card_ttl_h`, none by default).
    include_str!("../migrations/097.sql"),
    // 98: prospective final reply ordering/read state and scoped attention page capabilities (#290).
    include_str!("../migrations/098.sql"),
    // 99: todos become goals and dated todos (kind, parent, target date, date-only deadlines,
    // reminders, snooze, priority, star, recurrence).
    include_str!("../migrations/099.sql"),
    // 100: the calendar read cache: calendars per connection and person, events, attendees, meetings.
    include_str!("../migrations/100.sql"),
    // 101: a starred contact's message to you becomes a personal notification (`personal_notifications.kind`,
    // `message_id`; `notification_policies.starred_in_quiet`), and the feed reads it as its own kind (`feed_entries`
    // rebuilt to allow `starred`; 098's triggers on it created again).
    include_str!("../migrations/101.sql"),
    // 102: alarms (`time_alarms`, each fires at most once; `time_alarm_dirty`, the subjects to plan again, written
    // by triggers on todos); a personal notification's one topic (`personal_notifications.topic`, 101's `kind`
    // folded in and legacy), and the feed kind `reminder`.
    include_str!("../migrations/102.sql"),
    // 103: the morning brief: its schedule's alarms planned again by triggers, `briefings` (one per member
    // and local day), the topic `briefing.ready` and the feed kind `briefing`.
    include_str!("../migrations/103.sql"),
    // 104: shadow facts of an item's work (#327): delivery facts with their provenance, waits, judge
    // results and the operator's overrides of the named work policy. Nothing acts on them yet.
    include_str!("../migrations/104.sql"),
    // 105: what the sweep would do for each open item (#334), in shadow: a log of decisions keyed by
    // (item, cycle, session, turn, scope revision, action, reason, target). Nothing carries them out yet.
    include_str!("../migrations/105.sql"),
    // 106: the completion judge in shadow (#335): judge candidates per (item, cycle, session, turn,
    // scope revision) and what a judgement rests on. Nothing acts on them.
    include_str!("../migrations/106.sql"),
    include_str!("../migrations/107.sql"),
    // 108: removing a Node from its machine (#325): each removal its owner asked for, and where it
    // is. Additive: a new, empty table.
    include_str!("../migrations/108.sql"),
    // 109: immutable deliveries captured from replies keep their original session scope.
    include_str!("../migrations/109.sql"),
    // 110: opt-in Bot execution bindings and workspace Team presets.
    include_str!("../migrations/110.sql"),
    // 111: verified live receipts for personal chat triggers (no historical replay).
    include_str!("../migrations/111.sql"),
    include_str!("../migrations/112.sql"),
    include_str!("../migrations/113.sql"),
    include_str!("../migrations/114.sql"),
    // 115: Node events are applied as they are received; the inbox and the quarantine go.
    include_str!("../migrations/115.sql"),
    // 116: one dispatch model; the pre-Team automatic spread list goes.
    include_str!("../migrations/116.sql"),
    // 117: data older builds left in shapes nothing reads any more, rewritten or removed.
    include_str!("../migrations/117.sql"),
    // 118: typed command lookups and durable session permission modes.
    include_str!("../migrations/118.sql"),
    // 119: Node telemetry now lives only in the Hub's in-memory recorder.
    include_str!("../migrations/119.sql"),
    // 120: immutable Bot selection and session placement facts.
    include_str!("../migrations/120.sql"),
    // 121: retire Steve's automatic decisions and add native harness approval.
    include_str!("../migrations/121.sql"),
    // 122: ordinary Node errors, intent identity, stall evidence, and scoped review findings.
    include_str!("../migrations/122.sql"),
    // 123: item lifecycle and delivery cutover.
    include_str!("../migrations/123.sql"),
    // 124: decision revisions, choice receipts, natural keys, prompt templates, and typed undo.
    include_str!("../migrations/124.sql"),
    // 125: durable daily aggregates for low-cardinality telemetry counters.
    include_str!("../migrations/125.sql"),
    // 126: remove retired dynamic work-graph tables and steve_workflow tool pins.
    include_str!("../migrations/126.sql"),
    // 127: unified WaitContract columns, bounds, and due indexes across durable wait tables.
    include_str!("../migrations/127.sql"),
    // 128: Steve as coordinator (strip main bot from Teams, migrate steve_fallback, wait queue).
    include_str!("../migrations/128.sql"),
    // 129: link workspace members to contact parties, add decisions.resolved_by, backfill legacy actors.
    include_str!("../migrations/129.sql"),
    // 130: durable thread submit keys, reply tasks/receipts, dispatch/delivery refs, and typed notices.
    include_str!("../migrations/130.sql"),
    // 131: redefine knowledge: project AGENTS.md proposals, reclassify facts, withdraw items/chat.
    include_str!("../migrations/131.sql"),
    // 132: per-Bot ordered fallback execution surfaces for automatic handoff.
    include_str!("../migrations/132.sql"),
    // 133: installation-wide daily backup policy.
    include_str!("../migrations/133.sql"),
    // 134: remove legacy raw ACP event rows and backfill sessions.first_tool_at from steve.v1 tool events.
    include_str!("../migrations/134.sql"),
    // 135: migrate the former approval engine's rows to Steve settlement and backfill bot_node_bindings.
    include_str!("../migrations/135.sql"),
    // 136: migrate bots.perm_mode to Steve PermissionMode values and default to ask.
    include_str!("../migrations/136.sql"),
    // 137: drop retired bots.project_dir, bots.worktree, and items.project_dir columns.
    include_str!("../migrations/137.sql"),
    // 138: clear cached harness update state persisted before typed update reasons.
    include_str!("../migrations/138.sql"),
    // 139: add mems.pinned for priority-and-budget personal context assembly.
    include_str!("../migrations/139.sql"),
    // 140: canonicalize reasoning_effort to Steve's five levels and add sessions.effort_mapping.
    include_str!("../migrations/140.sql"),
    // 141: dynamic script workflow ledger (`wf_runs`, `wf_script_versions`, `wf_calls`, `wf_call_attempts`, `wf_version_calls`).
    include_str!("../migrations/141.sql"),
    // 142: one-time retirement of non-terminal legacy dynamic work-graph child items (`source[1] = "workflow"`).
    include_str!("../migrations/142.sql"),
    // 143: rebind work.tidy consumer to work.item.lifecycle so all close kinds clean worktrees.
    include_str!("../migrations/143.sql"),
    // 144: attribute usage_records, agent_turns, gateway_calls, and stat_daily to Node (`node_id`).
    include_str!("../migrations/144.sql"),
    // 145: file-as-truth memory architecture (source role/write_mode, sidecar memory_entries, evidence, observations, tombstones, revisions, SKILL.md proposals).
    include_str!("../migrations/145.sql"),
    // 146: incoming channel reactions (#277), durable reply-to-source links, burst grouping (#268), and [AI] mark preference.
    include_str!("../migrations/146.sql"),
    // 147: three-level workspace permissions (`ask`, `auto`, `full_access`) and per-mode turn counts (#622).
    include_str!("../migrations/147.sql"),
    // 148: async Steve bot-dispatch jobs (`item_dispatch_jobs`) and cleanup of legacy keyword-scoring placement reasons (#626).
    include_str!("../migrations/148.sql"),
    // 149: remove retired agent-robot-avatar skin field from bots.avatar JSON (#645).
    include_str!("../migrations/149.sql"),
    // 150: sink Bot.default_project into workspace-scoped bot_workspaces (#582).
    include_str!("../migrations/150.sql"),
    // 151: workspace-scoped delegated approval policy, breaker, and single-attempt ledger.
    include_str!("../migrations/151.sql"),
    // 152: migrate persisted Chinese enums and price notes to ASCII codes and add notice/timeline code/params (#684).
    include_str!("../migrations/152.sql"),
    // 153: multi-tag item_node_tags, per-offer dispatch_slot in thread_dispatch_refs, and canonical messages.meta.offers.
    include_str!("../migrations/153.sql"),
    // 154: dedicated durable table for deferred workflow parent wake-ups (#713).
    include_str!("../migrations/154.sql"),
    // 155: mark items with deterministic fallback titles for renaming (#671).
    include_str!("../migrations/155.sql"),
    // 156: Project <-> Node bindings and portable Git metadata (backfills existing projects to their original Node).
    include_str!("../migrations/156.sql"),
    // 157: enforce mode/path invariant on project_node_bindings via CHECK constraint.
    include_str!("../migrations/157.sql"),
    // 158: track user-chosen calendar colors (`color_set`) and upgrade subscribed calendars to full detail.
    include_str!("../migrations/158.sql"),
    // 159: single user time zone source (`users.timezone`), legacy UTC repair, drop duplicate tz fields.
    include_str!("../migrations/159.sql"),
    // 160: persist provider-reported bot_count and live membership verification metadata on spaces.
    include_str!("../migrations/160.sql"),
    // 161: track owner-disabled connection caps (`disabled_caps`) and converge existing ext_ws rows.
    include_str!("../migrations/161.sql"),
    // 162: indexes for channel presence and supersession lookups (#939).
    include_str!("../migrations/162.sql"),
    // 163: add `decision` kind to memory_entries/observations and allow mem_about/mem_ranges to index `me_*` entries.
    include_str!("../migrations/163.sql"),
    // 164: channel.v2 structured content, lifecycle, space metadata, capabilities, and task-thread bindings.
    include_str!("../migrations/164.sql"),
    // 165: strip stale WebSocket `url`/`pin` from socket-credential `ext_ws` connections (#986).
    include_str!("../migrations/165.sql"),
    // 166: detach github_app bot accounts from self-org onto dedicated bot parties and clear github org_party_id.
    include_str!("../migrations/166.sql"),
    // 167: core indexes for channel disconnect cleanup preview (#983).
    include_str!("../migrations/167.sql"),
    // 168: partial covering indexes for conversation list replied filter and unseen counts (#994).
    include_str!("../migrations/168.sql"),
    // 169: rewrite retired `ci_failure_proposal` category `"timeout"` to `"infrastructure"`.
    include_str!("../migrations/169.sql"),
    // 170: remove unused workspace settings `lang` and `home` (IA B1).
    include_str!("../migrations/170.sql"),
    // 171: retire `settings.reduceMotion` and initialize `stats.timezone` from primary owner `users.timezone`.
    include_str!("../migrations/171.sql"),
    // 172: per-member away summary threshold (`awayH`) and notification read cursor (`notifySeen`).
    include_str!("../migrations/172.sql"),
    // 173: typed failure facts of Hub-run Node upgrades; `error` stays the plain English diagnostic.
    include_str!("../migrations/173.sql"),
    // 174: backfill `github_analysis_target` and `github_analysis_repo` index links from existing `github_analysis` rows.
    include_str!("../migrations/174.sql"),
    // 175: remove unreferenced empty-object (`{}`) Steve main-thread notices, obsolete `gh_notice` dedupe links, and stale `gh_repos.poll_state.pr_ci_notices` keys.
    include_str!("../migrations/175.sql"),
    // 176: drop workspace `quiet` settings outside allowed schema values (including former "关闭").
    include_str!("../migrations/176.sql"),
    // 177: mark stale open bot-notice, channel-fail, and CI decision cards due via wait_deadline.
    include_str!("../migrations/177.sql"),
    // 178: close open unkeyed item-less failure notices (#1125).
    include_str!("../migrations/178.sql"),
    // 179: record whether a pending attempt cancellation waits until session/prompt is written.
    include_str!("../migrations/179.sql"),
    // 180: per-Node Hub-enforced upgrade download rate limit and cancelled pre-switch phase.
    include_str!("../migrations/180.sql"),
    // 181: clear the retired `verify_failed` error state on Feishu / Lark app registrations (#1120).
    include_str!("../migrations/181.sql"),
    // 182: delete retired navigation counters and rewrite persisted `changesets.href` routes (#1120).
    include_str!("../migrations/182.sql"),
    // 183: drop open merge proposals, expire open party_merge decisions, and detach rule:email_prefix accounts (verified=1) and their records from me.
    include_str!("../migrations/183.sql"),
    // 184: unify space participation/intake switches, add `item_proposals` + `items.origin`, and strip flow/rule `mode`.
    include_str!("../migrations/184.sql"),
    // 185: remove automatic GitHub PR review and issue triage analysis settings, links, template flows, source types, open approvals, pending comment effects, and gh_deliveries.automation (#1204).
    include_str!("../migrations/185.sql"),
    // 186: daily digest parent items, child batch tracking, typed auto_outputs contract, and todo inferred_kind (#1202).
    include_str!("../migrations/186.sql"),
    // 187: per-Node harness takeover overrides and Node/harness maintenance audit log (#733).
    include_str!("../migrations/187.sql"),
    // 188: private owner profile derived cache (`profile_facts`) and source exclusions (#1208).
    include_str!("../migrations/188.sql"),
    // 189: bind sessions to item cycles (#673) and persist structured thread refs on reply tasks.
    include_str!("../migrations/189.sql"),
    // 190: per-member attention last-seen timestamp for cross-device away summary (#1205).
    include_str!("../migrations/190.sql"),
    // 191: Change-request review/merge pipeline state & timeline, project review settings, and item delivery payloads (#728).
    include_str!("../migrations/191.sql"),
    // 192: Steve's goals (#1206): todos.assignee, todo_waits, goal_proposals, goal_pending_ticks,
    // thread_reply_tasks.turn_cause, goal time_alarms kinds, and dirty-subject triggers.
    include_str!("../migrations/192.sql"),
    // 193: routine Bot action pre-authorization switches and durable plugin_install decision effects (#946).
    include_str!("../migrations/193.sql"),
    // 194: Structured owner-facing decision card payload column on decisions (#730).
    include_str!("../migrations/194.sql"),
    // 195: Attention P3 (#1207): typed TodoOrigin, upstream sync metadata, StepWait::Source,
    // per-type settings, Not-mine tombstones, candidate ledger, and act-rate reviews.
    include_str!("../migrations/195.sql"),
    // 196: project-level custom reclaimable build artifact paths (#740).
    include_str!("../migrations/196.sql"),
    // 197: Proposal Pool (#723): proposals ledger, links, mentions, settings, audit logs,
    // filter rules, and optional external sync links.
    include_str!("../migrations/197.sql"),
    // 198: platform-neutral conversation scopes, turns, tasks, mutations, knowledge, and chan_messages.root_id (#1262).
    include_str!("../migrations/198.sql"),
    // 199: allow `'owner_reattributed'` in `memory_entries.origin_class` for self-merge/me-party reattribution (#1261).
    include_str!("../migrations/199.sql"),
];

/// 027's item columns and their one-time backfill (applied by `run_pending` when `items.phase` is missing).
pub const ITEM_LIFECYCLE: &str = include_str!("../migrations/027_items.sql");

/// The schema version this build writes (`MIGRATIONS.length`).
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Where a database stands: its schema and the oldest schema a build must know to open it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Compat {
    pub schema: i64,
    pub min_reader: i64,
}

impl crate::Store {
    /// Schema compatibility stamps from the same snapshot of the opened database.
    pub fn schema_compat(&self) -> Result<Compat> {
        self.sqlite_read(|c| crate::read_snapshot(c, compat))
    }
}

/// Read the on-disk compatibility stamp, including committed WAL frames.
pub fn inspect_schema(path: &Path) -> Result<Compat> {
    if_exists(
        path,
        Compat {
            schema: 0,
            min_reader: 0,
        },
        |c| {
            let (schema, stamp) = read_schema(c)?;
            if schema != 0 && stamp.is_none() {
                return Err(StoreError::Storage(format!(
                    "database schema {schema} has no schema_compat stamp; nothing was changed"
                )));
            }
            Ok(Compat {
                schema,
                min_reader: stamp.unwrap_or(0),
            })
        },
    )
}

/// Read-only inspection of harnesses configured for core model purposes (`models.route`,
/// `models.lightweight`, and the main bot's harness — falling back to `default_adapter` whenever
/// no active main bot is configured, matching `Models::steve()`) without migrating or mutating
/// the database.
pub fn inspect_core_harnesses(path: &Path, default_adapter: &str) -> Result<Vec<String>> {
    let fallback = || {
        let trimmed = default_adapter.trim();
        if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_string()]
        }
    };
    if_exists(path, fallback(), |c| {
        let mut out = Vec::new();
        let mut push_unique = |h: String| {
            let trimmed = h.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        };
        if let Ok(mut stmt) = c.prepare(
            "SELECT value FROM settings WHERE key IN ('models.route', 'models.lightweight') ORDER BY workspace_id, key",
        ) && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
        {
            for raw in rows.flatten() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                    && let Some(h) = val.get("harness").and_then(serde_json::Value::as_str)
                {
                    push_unique(h.to_string());
                }
            }
        }
        let main_bot_harness = c
            .prepare(
                "SELECT harness FROM bots WHERE main = 1 AND deleted = 0 ORDER BY updated LIMIT 1",
            )
            .ok()
            .and_then(|mut stmt| {
                stmt.query_row([], |r| r.get::<_, String>(0))
                    .optional()
                    .ok()
            })
            .flatten()
            .filter(|h| !h.trim().is_empty());
        match main_bot_harness {
            Some(h) => push_unique(h),
            None => push_unique(default_adapter.to_string()),
        }
        Ok(out)
    })
}

/// Identify the version of a database that will only be used to make a migrated copy.
pub fn inspect_schema_version(path: &Path) -> Result<i64> {
    inspect_header(path, schema_version)
}

/// Check whether `path` exists without swallowing permission or filesystem errors.
pub(crate) fn path_exists(path: &Path) -> Result<bool> {
    path.try_exists()
        .map_err(|e| StoreError::Storage(e.to_string()))
}

fn if_exists<T>(path: &Path, default: T, read: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    if !path_exists(path)? {
        return Ok(default);
    }
    inspect_header(path, read)
}

fn inspect_header<T>(path: &Path, read: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // Read the table definitions and their stamps from one snapshot.
    let tx = c.unchecked_transaction()?;
    read(&tx)
}

#[cfg(any(test, feature = "testkit"))]
pub mod testkit {
    use super::*;

    /// Write the schema header of a disposable upgrade fixture.
    pub fn set_schema(path: &Path, schema: i64, min_reader: Option<i64>) -> Result<()> {
        let mut c = Connection::open(path)?;
        let tx = c.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version(v BIGINT NOT NULL);
             CREATE TABLE IF NOT EXISTS schema_compat(min_reader BIGINT NOT NULL);
             DELETE FROM schema_version;
             DELETE FROM schema_compat;",
        )?;
        tx.execute("INSERT INTO schema_version VALUES(?)", [schema])?;
        if let Some(min_reader) = min_reader {
            tx.execute("INSERT INTO schema_compat VALUES(?)", [min_reader])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Build a genuine SQLite database stopped at an earlier schema version `target`
    /// (`1..=MIGRATIONS.len()`), so upgrade/init paths can be tested against real pending migrations.
    pub fn migrate_to(path: &Path, target: usize) -> Result<()> {
        assert!(
            (1..=MIGRATIONS.len()).contains(&target),
            "target {target} out of range 1..={}",
            MIGRATIONS.len()
        );
        let mut c = Connection::open(path)?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "foreign_keys", "OFF")?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (v INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS schema_compat (min_reader INTEGER NOT NULL);",
        )?;
        let tx = c.transaction()?;
        for (i, sql) in MIGRATIONS[..target].iter().enumerate() {
            let v = i + 1;
            if v == 17 {
                add_reasoning_effort(&tx)?;
            } else if v == 159 {
                let plan = plan_timezone_migration_159(&tx)?;
                tx.execute_batch(sql)?;
                apply_timezone_migration_159(&tx, &plan)?;
            } else if v == 161 {
                tx.execute_batch(sql)?;
                converge_ext_ws_caps_migration_161(&tx)?;
            } else {
                tx.execute_batch(sql)?;
            }
            if v == 27 {
                ensure_item_lifecycle(&tx)?;
            }
        }
        tx.execute("DELETE FROM schema_version", [])?;
        tx.execute("INSERT INTO schema_version (v) VALUES (?)", [target as i64])?;
        tx.execute("DELETE FROM schema_compat", [])?;
        tx.execute(
            "INSERT INTO schema_compat (min_reader) VALUES (?)",
            [target as i64],
        )?;
        tx.commit()?;
        c.pragma_update(None, "foreign_keys", "ON")?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn inspect_schema_reads_uncheckpointed_commits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite3");
    testkit::set_schema(&path, 42, Some(42)).unwrap();
    let mut writer = Connection::open(&path).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    let tx = writer.transaction().unwrap();
    tx.execute_batch("UPDATE schema_version SET v=43; UPDATE schema_compat SET min_reader=43;")
        .unwrap();
    assert_eq!(inspect_schema(&path).unwrap().schema, 42);
    tx.commit().unwrap();

    assert_eq!(
        inspect_schema(&path).unwrap(),
        Compat {
            schema: 43,
            min_reader: 43
        }
    );
    assert!(path.with_extension("sqlite3-wal").exists());
}

#[cfg(test)]
#[test]
fn inspect_core_harnesses_reads_route_lightweight_and_main_bot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite3");
    assert_eq!(
        inspect_core_harnesses(&path, "claude-code").unwrap(),
        vec!["claude-code"]
    );

    let c = Connection::open(&path).unwrap();
    migrate(&c).unwrap();
    // Custom route configured, but no main bot yet -> must still include default_adapter because
    // Models::steve() falls back to it at runtime.
    c.execute_batch(
        "INSERT OR REPLACE INTO settings (workspace_id, key, value, updated) VALUES
            ('default', 'models.route', '{\"harness\":\"codex\",\"models\":[\"gpt-5\"]}', 1),
            ('default', 'models.lightweight', '{\"harness\":\"gemini-cli\",\"models\":[]}', 1);",
    )
    .unwrap();
    assert_eq!(
        inspect_core_harnesses(&path, "claude-code").unwrap(),
        vec!["gemini-cli", "codex", "claude-code"]
    );

    // Once a main bot exists on codex, default_adapter is no longer implicitly required.
    c.execute_batch(
        "INSERT INTO bots (id, workspace_id, name, main, harness, updated, deleted) VALUES
            ('bot_main', 'default', 'Steve', 1, 'codex', 1, 0);",
    )
    .unwrap();
    drop(c);

    assert_eq!(
        inspect_core_harnesses(&path, "claude-code").unwrap(),
        vec!["gemini-cli", "codex"]
    );
}

/// Read [`Compat`] off a connection. A database no build stamped yet (before 0.2.14) is readable only by
/// builds that know its schema.
pub fn compat(c: &Connection) -> Result<Compat> {
    let (schema, stamp) = read_schema(c)?;
    Ok(Compat {
        schema,
        min_reader: stamp.unwrap_or(schema),
    })
}

fn read_schema(c: &Connection) -> Result<(i64, Option<i64>)> {
    let schema = schema_version(c)?;
    let stamped = if has_table(c, "schema_compat")? {
        c.query_row("SELECT min_reader FROM schema_compat", [], |r| r.get(0))
            .optional()?
    } else {
        None
    };
    Ok((schema, stamped))
}

fn schema_version(c: &Connection) -> Result<i64> {
    if !has_table(c, "schema_version")? {
        return Ok(0);
    }
    Ok(
        c.query_row("SELECT v FROM schema_version", [], |r| r.get(0))
            .optional()?
            .unwrap_or(0),
    )
}

fn has_table(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |r| r.get(0),
    )?)
}

/// Prepared statements kept per connection.
const STATEMENT_CACHE: usize = 512;

/// Pragmas every connection gets. journal_mode is persistent in the file; these are per connection.
pub(crate) fn pragmas(c: &Connection) -> rusqlite::Result<()> {
    c.pragma_update(None, "foreign_keys", "ON")?;
    c.pragma_update(None, "busy_timeout", 5000)?;
    // WAL + NORMAL: no fsync per commit (only at checkpoints), which is what lets the bus keep up with
    // thousands of writes a second. The database stays consistent; a power loss (not a crash) can
    // drop the last commits. Accepted by the user on 2026-11-01 (the default FULL synced every commit).
    c.pragma_update(None, "synchronous", "NORMAL")?;
    // the default of 16 cached statements is far fewer than the repositories use
    c.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    // sorts and GROUP BYs build their temp b-trees in memory instead of temp files; reads of the file
    // go through a shared mapping instead of a copy per connection
    c.pragma_update(None, "temp_store", "MEMORY")?;
    c.pragma_update(None, "mmap_size", MMAP_SIZE)?;
    // 16 MiB page cache per reader (the default is 2 MB); the writer gets more in `open_writer`
    c.pragma_update(None, "cache_size", -16_384)?;
    Ok(())
}

/// Bytes of the database file mapped into memory per connection.
const MMAP_SIZE: i64 = 256 * 1024 * 1024;

/// What the WAL file is truncated back to after a checkpoint (unbounded by default, so one spike such
/// as a migration or a big prune would keep it large for good).
const JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// Refreshes the planner's statistics where they are missing or stale (`PRAGMA optimize`), bounded so
/// it stays cheap on a large database. Only on the writer: the readers are read-only.
pub(crate) fn optimize(c: &Connection, at_open: bool) -> rusqlite::Result<()> {
    // 0x10002 also looks at tables never analyzed, which is what a database opened for the first
    // time after an upgrade needs; afterwards the plain form only redoes tables that changed a lot
    c.execute_batch(if at_open {
        "PRAGMA analysis_limit = 400; PRAGMA optimize = 0x10002;"
    } else {
        "PRAGMA analysis_limit = 400; PRAGMA optimize;"
    })
}

/// Administrative writer: existing files only, strict read-only header validation, no migration.
/// Do not change journal mode or checkpoint on close: even a list must leave an existing WAL's
/// pending frames alone, rather than copying them into the main database on the last close.
pub(crate) fn open_admin_writer(path: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| StoreError::AdminSchema(e.to_string()))?;
    c.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    let header = (|| -> rusqlite::Result<_> {
        let schema: (i64, i64) =
            c.query_row("SELECT min(v), count(*) FROM schema_version", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let compat: (i64, i64) = c.query_row(
            "SELECT min(min_reader), count(*) FROM schema_compat",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((schema, compat))
    })()
    .map_err(|e| StoreError::AdminSchema(e.to_string()))?;
    let ((schema, versions), (min_reader, stamps)) = header;
    if versions != 1
        || stamps != 1
        || schema != SCHEMA_VERSION
        || !(1..=SCHEMA_VERSION).contains(&min_reader)
    {
        return Err(StoreError::AdminSchema(format!(
            "schema v{schema}, min_reader v{min_reader}, rows {versions}/{stamps}; expected schema v{SCHEMA_VERSION}"
        )));
    }
    // These pragmas affect this connection only. In particular there is no WAL switch or optimize.
    pragmas(&c)?;
    Ok(c)
}

/// Opens (creating if needed) the write connection and migrates it.
pub(crate) fn open_writer(path: &Path, observer: Option<MigrationObserver>) -> Result<Connection> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let current_mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if !current_mode.eq_ignore_ascii_case("wal") {
        let mode: String = c.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            tracing::warn!(mode, "journal_mode WAL not accepted");
        }
    }
    pragmas(&c)?;
    c.pragma_update(None, "cache_size", -32_768)?;
    c.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)?;
    let migrated = migrate_observed(&c, observer)?;
    if migrated {
        optimize(&c, true)?;
    }
    Ok(c)
}

/// Read `schema_version` (0 if none), run missing migrations and record the new version in one
/// transaction. When the database is already at `SCHEMA_VERSION` with a compatible `schema_compat`
/// stamp, return without opening any write transaction.
///
/// A database is opened only when this build knows the schema recorded in `schema_compat` (the newest
/// any build that opened it knew): one a newer build migrated is refused before anything is written, so an
/// old binary (a rollback) can't misread or damage it. A database whose recorded schema is newer than its
/// `schema_version` (none so far) is opened as is: writing the version down would make the newer build
/// rerun a migration.
///
/// Pending migrations run with `foreign_keys` off, because a table rebuild (012) drops a table other
/// tables reference; `foreign_key_check` must then be empty before the transaction commits. The
/// pragma cannot change inside a transaction, so it is switched around it and always restored.
pub fn migrate(c: &Connection) -> Result<()> {
    migrate_observed(c, None).map(|_| ())
}

/// Apply pending migrations to an existing offline database, such as a scratch backup copy.
pub fn migrate_file(path: &Path) -> Result<()> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    migrate(&c)
}

/// Actual SQLite execution progress, including inside a single long backfill statement. This is
/// optional and carries no filesystem or installer dependency. `complete` means the transaction
/// committed, not that the candidate is healthy. A failed migration never reports completion.
#[derive(Clone, Copy, Debug)]
pub struct MigrationProgress {
    pub migration: u32,
    pub target: u32,
    pub vm_steps: u64,
    pub complete: bool,
}
pub type MigrationObserver = Arc<dyn Fn(MigrationProgress) + Send + Sync>;

struct MigrationTracker<'a> {
    connection: &'a Connection,
    observer: MigrationObserver,
    state: Arc<Mutex<MigrationProgress>>,
}
impl<'a> MigrationTracker<'a> {
    fn new(connection: &'a Connection, observer: MigrationObserver) -> Result<Self> {
        let state = Arc::new(Mutex::new(MigrationProgress {
            migration: 0,
            target: SCHEMA_VERSION as u32,
            vm_steps: 0,
            complete: false,
        }));
        let (progress, report) = (state.clone(), observer.clone());
        connection.progress_handler(
            100_000,
            Some(move || {
                let snapshot = {
                    let mut state = progress.lock().unwrap_or_else(|e| e.into_inner());
                    state.vm_steps = state.vm_steps.saturating_add(100_000);
                    *state
                };
                report(snapshot);
                false
            }),
        )?;
        Ok(Self {
            connection,
            observer,
            state,
        })
    }
    fn report(&self, migration: u32, complete: bool) {
        let snapshot = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.migration = migration;
            state.complete = complete;
            *state
        };
        (self.observer)(snapshot);
    }
}
impl Drop for MigrationTracker<'_> {
    fn drop(&mut self) {
        let _ = self.connection.progress_handler(0, None::<fn() -> bool>);
    }
}

/// Returns `true` when schema tables or migrations were written, `false` when already up to date.
fn migrate_observed(c: &Connection, observer: Option<MigrationObserver>) -> Result<bool> {
    let (cur, stamped) = read_schema(c)?;
    let needs = match stamped {
        Some(n) => n,
        None if cur == 0 => 0,
        None => cur,
    };
    if needs > SCHEMA_VERSION {
        return Err(StoreError::Incompatible {
            schema: cur,
            min_reader: needs,
            ours: SCHEMA_VERSION,
        });
    }
    if cur > SCHEMA_VERSION {
        tracing::warn!(
            "database schema v{cur} is newer than this Hub (v{SCHEMA_VERSION}) but asks only for v{needs}; opening it unchanged"
        );
        return Ok(false);
    }
    // Already at the current schema with schema_compat stamped: zero write transactions on startup.
    if cur == SCHEMA_VERSION && stamped.is_some() {
        if let Some(observer) = observer {
            observer(MigrationProgress {
                migration: SCHEMA_VERSION as u32,
                target: SCHEMA_VERSION as u32,
                vm_steps: 0,
                complete: true,
            });
        }
        return Ok(false);
    }
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (v INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS schema_compat (min_reader INTEGER NOT NULL);",
    )?;
    let tracker = observer.map(|o| MigrationTracker::new(c, o)).transpose()?;
    if let Some(progress) = &tracker {
        progress.report((cur + 1).clamp(1, SCHEMA_VERSION) as u32, false);
    }
    if cur == SCHEMA_VERSION {
        run_pending(c, cur, tracker.as_ref())?;
        if let Some(progress) = &tracker {
            progress.report(SCHEMA_VERSION as u32, true);
        }
        return Ok(true);
    }
    let fks: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
    c.pragma_update(None, "foreign_keys", "OFF")?;
    let ran = run_pending(c, cur, tracker.as_ref());
    let restored = c.pragma_update(None, "foreign_keys", fks);
    ran?;
    restored?;
    if let Some(progress) = &tracker {
        progress.report(SCHEMA_VERSION as u32, true);
    }
    tracing::info!(from = cur, to = SCHEMA_VERSION, "migrated database");
    Ok(true)
}

fn add_reasoning_effort(c: &Connection) -> Result<()> {
    for table in ["bots", "sessions"] {
        let present: bool = c.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'reasoning_effort')"),
            [], |r| r.get(0),
        )?;
        if !present {
            c.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN reasoning_effort TEXT"
            ))?;
        }
    }
    Ok(())
}

fn ensure_item_lifecycle(c: &Connection) -> Result<()> {
    /* 027's item columns: once, where there are items without them (a module-only schema has no items) */
    let items: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'items')",
        [],
        |r| r.get(0),
    )?;
    if items {
        let phase: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = 'phase')",
            [],
            |r| r.get(0),
        )?;
        if !phase {
            c.execute_batch(ITEM_LIFECYCLE)?;
        }
        c.execute_batch(
            "CREATE INDEX IF NOT EXISTS items_closing ON items(phase) WHERE phase = 'closing'",
        )?;
    }
    Ok(())
}

fn canonical_iana_159(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim().trim_matches('"').trim_start_matches('/');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("system") {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("utc") {
        return Some("UTC");
    }
    trimmed.parse::<chrono_tz::Tz>().ok().map(|tz| tz.name())
}

fn is_utc_iana_159(canonical: &str) -> bool {
    matches!(canonical, "UTC" | "Etc/UTC")
}

#[derive(Default)]
struct TimezoneMigration159Plan {
    user_timezones: std::collections::BTreeMap<String, &'static str>,
    stats_rebuild_workspaces: Vec<String>,
}

/// Computes the deterministic v159 user timezone backfill and affected stats-rebuild workspaces
/// BEFORE `159.sql` drops `notification_policies.timezone`, `settings.{tz,stats.tz}`, and own
/// contact `tz` attributes.
///
/// Rules:
/// - Every candidate value is validated against the real IANA database (`chrono-tz`) so invalid
///   strings (e.g. `Mars/Base`, free-text notes) never pollute `users.timezone` or block fallbacks.
/// - Explicit choices across `notification_policies` (non-UTC, or `'UTC'` confirmed by a prior
///   non-UTC audit entry on `notification.policy.updated`), own active contact `tz` attrs, and
///   owner workspace `settings.{tz,stats.tz}` compete chronologically by `(updated DESC,
///   source_priority DESC, tie_key ASC)`, so an explicit switch back to `'UTC'` beats older
///   non-UTC records instead of being shadowed by them.
/// - Quiet-hours `'UTC'` without any explicit candidate conservatively preserves `'UTC'`; bare
///   auto-default `'UTC'` without quiet hours or explicit evidence is repaired to `NULL` (Hub).
/// - Any workspace whose effective statistics timezone (`old settings['stats.tz']` vs new primary
///   owner `users.timezone`) changed is queued into `stat_rebuild_pending`.
fn plan_timezone_migration_159(c: &Connection) -> Result<TimezoneMigration159Plan> {
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    let has_policy_tz: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('notification_policies') WHERE name = 'timezone')",
        [],
        |r| r.get(0),
    )?;
    if !has_policy_tz {
        return Ok(TimezoneMigration159Plan::default());
    }

    // 1) Collect audit evidence of explicit non-UTC -> UTC transitions on notification policies.
    let mut audit_non_utc: BTreeSet<(String, String)> = BTreeSet::new();
    let mut audit_latest_utc: HashMap<(String, String), i64> = HashMap::new();
    {
        let mut st = c.prepare(
            "SELECT workspace_id, target, ts, detail
             FROM audit
             WHERE action = 'notification.policy.updated'",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (ws, target, ts, detail) = row?;
            let Some(raw_detail) = detail else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw_detail) else {
                continue;
            };
            let Some(tz_raw) = v.get("timezone").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(canonical) = canonical_iana_159(tz_raw) else {
                continue;
            };
            let key = (ws, target);
            if is_utc_iana_159(canonical) {
                audit_latest_utc
                    .entry(key)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            } else {
                audit_non_utc.insert(key);
            }
        }
    }

    // Explicit candidates per user: (updated_ts, source_priority, tie_key, canonical_tz)
    // Source priority (tie-breaker when timestamps are equal):
    //   3 = notification_policies, 2 = own contact tz, 1 = settings.tz, 0 = settings['stats.tz']
    let mut candidates: HashMap<String, Vec<(i64, u8, String, &'static str)>> = HashMap::new();
    let mut ambiguous_quiet_utc: BTreeSet<String> = BTreeSet::new();

    // 2) notification_policies
    {
        let mut st = c.prepare(
            "SELECT workspace_id, user_id, timezone, quiet_start, quiet_end, updated
             FROM notification_policies",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows {
            let (ws, uid, tz_raw, quiet_start, quiet_end, updated) = row?;
            let Some(canonical) = canonical_iana_159(&tz_raw) else {
                continue;
            };
            if !is_utc_iana_159(canonical) {
                candidates
                    .entry(uid)
                    .or_default()
                    .push((updated, 3, ws, canonical));
            } else {
                let key = (ws.clone(), uid.clone());
                if audit_non_utc.contains(&key) {
                    let ts = updated.max(audit_latest_utc.get(&key).copied().unwrap_or(0));
                    candidates.entry(uid).or_default().push((ts, 3, ws, "UTC"));
                } else if quiet_start.is_some() && quiet_end.is_some() {
                    ambiguous_quiet_utc.insert(uid);
                }
            }
        }
    }

    // 3) Own active contact card ("Me") `tz` attributes, filtered with real IANA validation.
    {
        let mut st = c.prepare(
            "SELECT p.user_id, a.value, a.updated, a.id
             FROM attr_values a
             JOIN parties p ON p.id = a.party_id AND p.workspace_id = a.workspace_id
             WHERE p.user_id IS NOT NULL
               AND p.status = 'active'
               AND a.key = 'tz'
               AND a.status <> 'stale'",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (uid, val, updated, attr_id) = row?;
            if let Some(canonical) = canonical_iana_159(&val) {
                candidates
                    .entry(uid)
                    .or_default()
                    .push((updated, 2, attr_id, canonical));
            }
        }
    }

    // 4) Legacy workspace settings (`tz` and `stats.tz`), validated against real IANA database.
    let mut old_ws_stats_tz: HashMap<String, &'static str> = HashMap::new();
    {
        let mut st =
            c.prepare("SELECT workspace_id, value FROM settings WHERE key = 'stats.tz'")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (ws, raw_val) = row?;
            if let Ok(text) = serde_json::from_str::<String>(&raw_val)
                && let Some(canonical) = canonical_iana_159(&text)
            {
                old_ws_stats_tz.insert(ws, canonical);
            }
        }
    }
    {
        let mut st = c.prepare(
            "SELECT wm.user_id, s.workspace_id, s.key, s.value, s.updated, wm.created
             FROM workspace_members wm
             JOIN settings s ON s.workspace_id = wm.workspace_id
             WHERE wm.role = ?1
               AND s.key IN ('tz', 'stats.tz')",
        )?;
        let rows = st.query_map([crate::WORKSPACE_OWNER_ROLE], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        for row in rows {
            let (uid, ws, key, raw_val, updated, wm_created) = row?;
            let Ok(text) = serde_json::from_str::<String>(&raw_val) else {
                continue;
            };
            let Some(canonical) = canonical_iana_159(&text) else {
                continue;
            };
            let prio = if key == "tz" { 1 } else { 0 };
            let tie = format!("{wm_created:020}:{ws}");
            candidates
                .entry(uid)
                .or_default()
                .push((updated, prio, tie, canonical));
        }
    }

    // 5) Resolve final `users.timezone` per user.
    let mut user_timezones: BTreeMap<String, &'static str> = BTreeMap::new();
    for (uid, mut list) in candidates {
        list.sort_by(|a, b| {
            (Reverse(a.0), Reverse(a.1), &a.2).cmp(&(Reverse(b.0), Reverse(b.1), &b.2))
        });
        if let Some((_, _, _, tz)) = list.first() {
            user_timezones.insert(uid, *tz);
        }
    }
    for uid in ambiguous_quiet_utc {
        user_timezones.entry(uid).or_insert("UTC");
    }

    // 6) Flag every workspace whose effective statistics timezone changed so startup rebuilds
    //    `stat_daily` / `usage_records.day` / `gateway_calls.day` atomically.
    let mut stats_rebuild_workspaces = Vec::new();
    {
        let mut st = c.prepare(
            "SELECT w.id, (
                 SELECT wm.user_id
                 FROM workspace_members wm
                 WHERE wm.workspace_id = w.id AND wm.role = ?1
                 ORDER BY wm.created ASC
                 LIMIT 1
             )
             FROM workspaces w
             ORDER BY w.id ASC",
        )?;
        let rows = st.query_map([crate::WORKSPACE_OWNER_ROLE], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (ws_id, owner_id) = row?;
            let old_effective = old_ws_stats_tz.get(&ws_id).copied();
            let new_effective = owner_id
                .as_deref()
                .and_then(|uid| user_timezones.get(uid).copied());
            if old_effective != new_effective {
                stats_rebuild_workspaces.push(ws_id);
            }
        }
    }

    Ok(TimezoneMigration159Plan {
        user_timezones,
        stats_rebuild_workspaces,
    })
}

fn apply_timezone_migration_159(c: &Connection, plan: &TimezoneMigration159Plan) -> Result<()> {
    for (uid, tz) in &plan.user_timezones {
        c.execute(
            "UPDATE users SET timezone = ?1 WHERE id = ?2",
            rusqlite::params![tz, uid],
        )?;
    }
    if !plan.stats_rebuild_workspaces.is_empty() {
        let ts = crate::now();
        for ws_id in &plan.stats_rebuild_workspaces {
            c.execute(
                "INSERT OR REPLACE INTO stat_rebuild_pending (workspace_id, reason, flagged_at)
                 VALUES (?1, 'migration_159_timezone', ?2)",
                rusqlite::params![ws_id, ts],
            )?;
        }
    }
    Ok(())
}

const KNOWN_CAPS_161: [&str; 12] = [
    "msg.receive",
    "msg.send",
    "msg.send_as_user",
    "mail.read",
    "mail.draft",
    "mail.send",
    "cal.read",
    "cal.write",
    "directory.read",
    "repo.read",
    "repo.write",
    "events",
];

fn area_of_cap_161(cap: &str) -> Option<&'static str> {
    if cap == "msg.send_as_user" || cap == "im.send" || cap == "im.react" || cap == "im.recall" {
        return Some("send_as_you");
    }
    match cap.split('.').next().unwrap_or("") {
        "msg" | "im" => Some("channel"),
        "mail" => Some("mail"),
        "cal" | "calendar" => Some("calendar"),
        "directory" => Some("directory"),
        "repo" => Some("repo"),
        "doc" | "docs" | "search" => Some("docs"),
        "sheet" | "sheets" => Some("sheets"),
        "task" | "tasks" => Some("tasks"),
        "approval" | "approvals" => Some("approval"),
        "minutes" | "meeting" | "meetings" | "okr" => Some("minutes"),
        _ => None,
    }
}

fn resource_area_161(resource: &str) -> Option<&'static str> {
    match resource.to_ascii_lowercase().as_str() {
        "document" | "doc" | "docs" | "wiki" | "drive" | "file" | "knowledge" => Some("docs"),
        "sheet" | "sheets" | "spreadsheet" | "bitable" | "base" => Some("sheets"),
        "calendar" | "event" | "events" => Some("calendar"),
        "task" | "tasks" | "issue" | "issues" | "todo" => Some("tasks"),
        "approval" | "approvals" => Some("approval"),
        "minutes" | "meeting" | "meetings" | "okr" => Some("minutes"),
        "mail" | "email" | "mailbox" => Some("mail"),
        "contact" | "contacts" | "directory" | "user" | "department" | "org" => Some("directory"),
        "repo" | "repository" | "pull_request" => Some("repo"),
        "chat" | "message" | "channel" => Some("channel"),
        _ => None,
    }
}

/// Computes `(available_caps, default_on_caps)` for an `ext_ws` / `ext_ws.bot` row from its stored
/// `config`, matching `ExtWs::available_caps_for` and `ExtWs::default_caps_for`.
fn ext_ws_caps_contract_161(
    adapter: &str,
    config: &serde_json::Value,
) -> (Vec<String>, Vec<String>) {
    let is_bot = adapter == "ext_ws.bot";
    let write_gate = if is_bot {
        "msg.send"
    } else {
        "msg.send_as_user"
    };
    let base_caps = || vec!["msg.receive".to_string(), write_gate.to_string()];

    let Some(manifest) = config
        .get("connector")
        .and_then(serde_json::Value::as_object)
    else {
        return (base_caps(), Vec::new());
    };
    let version = manifest.get("version").and_then(serde_json::Value::as_u64);
    let valid_id = manifest
        .get("id")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.is_empty());
    let profiles = manifest
        .get("profiles")
        .and_then(serde_json::Value::as_array);
    if !matches!(version, Some(1 | 2))
        || !valid_id
        || (version == Some(1) && profiles.is_some_and(|p| !p.is_empty()))
    {
        return (base_caps(), Vec::new());
    }

    let mut derived: Vec<(&'static str, String)> = Vec::new();
    let mut has_calendar_profile = false;
    if let Some(profiles) = profiles {
        for profile in profiles {
            let Some(pid) = profile.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let caps: Vec<&str> = profile
                .get("caps")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if pid == "calendar.v1" {
                has_calendar_profile = true;
                if caps.is_empty() {
                    derived.push(("calendar", "cal.read".to_string()));
                } else {
                    for cap in caps {
                        derived.push(("calendar", cap.to_string()));
                    }
                }
                continue;
            }
            for cap in caps {
                if let Some(area) = area_of_cap_161(cap) {
                    derived.push((area, cap.to_string()));
                }
            }
        }
    }

    let mut has_write_op = false;
    if let Some(ops) = manifest
        .get("operations")
        .and_then(serde_json::Value::as_array)
    {
        for op in ops {
            let annotations = op.get("annotations");
            let read_only = annotations
                .and_then(|a| a.get("readOnlyHint"))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let as_you = annotations
                .and_then(|a| a.get("steve"))
                .and_then(|s| s.get("asYou"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(!read_only);
            if is_bot && as_you {
                continue;
            }
            if !read_only {
                has_write_op = true;
            }
            let suffix = if read_only { "read" } else { "write" };
            if let Some(resources) = annotations
                .and_then(|a| a.get("steve"))
                .and_then(|s| s.get("resources"))
                .and_then(serde_json::Value::as_array)
            {
                for r in resources.iter().filter_map(serde_json::Value::as_str) {
                    if let Some(area) = resource_area_161(r) {
                        derived.push((area, format!("{area}.{suffix}")));
                    }
                }
            }
        }
    }

    let has_non_channel = derived.iter().any(|(area, _)| *area != "channel");
    let messaging = config
        .get("channel_messaging")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(!has_non_channel);
    let mut available = if messaging || has_write_op {
        base_caps()
    } else {
        vec!["msg.receive".to_string()]
    };
    for (_, cap) in &derived {
        if KNOWN_CAPS_161.contains(&cap.as_str())
            && !available.iter().any(|existing| existing == cap)
        {
            available.push(cap.clone());
        }
    }
    let defaults = if has_calendar_profile && available.iter().any(|c| c == "cal.read") {
        vec!["cal.read".to_string()]
    } else {
        Vec::new()
    };
    (available, defaults)
}

/// One-time v161 convergence of pre-existing `ext_ws` / `ext_ws.bot` rows:
/// - Prunes any stored capability outside the connection's `available_caps` (e.g. stale
///   `msg.send_as_user` on read-only calendar connectors written before v0.23.0).
/// - Enables default-on profile capabilities (e.g. `calendar.v1` -> `cal.read`) when the owner
///   never had that capability enabled and explicitly patched it off (checked against `audit`).
/// - Records explicit owner opt-outs in `connections.disabled_caps` so future reads/reconnects
///   never re-enable capabilities the owner turned off.
fn converge_ext_ws_caps_migration_161(c: &Connection) -> Result<()> {
    let has_audit = has_table(c, "audit")?;
    let rows: Vec<(String, String, String, String)> = {
        let mut st = c.prepare(
            "SELECT id, adapter, caps, config
             FROM connections
             WHERE adapter IN ('ext_ws', 'ext_ws.bot')
             ORDER BY id ASC",
        )?;
        st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?
    };

    for (id, adapter, raw_caps, raw_config) in rows {
        let stored_caps: Vec<String> = serde_json::from_str(&raw_caps).unwrap_or_default();
        let config: serde_json::Value = serde_json::from_str(&raw_config)
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));
        let (available, defaults) = ext_ws_caps_contract_161(&adapter, &config);

        let mut audit_caps: Vec<(String, Vec<String>)> = Vec::new();
        if has_audit {
            let mut st = c.prepare(
                "SELECT action, detail
                 FROM audit
                 WHERE target = ?1 AND action IN ('connection.create', 'connection.patch')
                 ORDER BY id ASC",
            )?;
            let entries = st.query_map([&id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for entry in entries {
                let (action, detail) = entry?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&detail)
                    && let Some(arr) = val.get("caps").and_then(serde_json::Value::as_array)
                {
                    let caps = arr
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(String::from)
                        .collect();
                    audit_caps.push((action, caps));
                }
            }
        }

        let mut disabled: Vec<String> = Vec::new();
        for def_cap in &defaults {
            let currently_missing = !stored_caps.iter().any(|c| c == def_cap);
            let previously_enabled = audit_caps
                .iter()
                .any(|(_, caps)| caps.iter().any(|c| c == def_cap));
            let explicitly_patched_off = audit_caps
                .iter()
                .rev()
                .find(|(action, _)| action == "connection.patch")
                .is_some_and(|(_, caps)| !caps.iter().any(|c| c == def_cap));
            if currently_missing && previously_enabled && explicitly_patched_off {
                disabled.push(def_cap.clone());
            }
        }
        if stored_caps.is_empty()
            && audit_caps
                .iter()
                .rev()
                .find(|(action, _)| action == "connection.patch")
                .is_some_and(|(_, caps)| caps.is_empty())
        {
            for cap in &available {
                if !disabled.iter().any(|d| d == cap) {
                    disabled.push(cap.clone());
                }
            }
        }
        disabled.sort();
        disabled.dedup();

        let converged: Vec<String> = available
            .iter()
            .filter(|cap| {
                !disabled.iter().any(|d| d == *cap)
                    && (stored_caps.iter().any(|s| s == *cap) || defaults.iter().any(|d| d == *cap))
            })
            .cloned()
            .collect();

        if converged != stored_caps || !disabled.is_empty() {
            c.execute(
                "UPDATE connections SET caps = ?1, disabled_caps = ?2 WHERE id = ?3",
                rusqlite::params![
                    serde_json::to_string(&converged)?,
                    serde_json::to_string(&disabled)?,
                    id,
                ],
            )?;
        }
    }
    Ok(())
}

/// The migrations after `cur` and the version row, in one transaction. IMMEDIATE: another process
/// (the upgrade supervisor) may open the same file, and the write lock is taken up front, where the
/// busy timeout applies, instead of at the first write.
fn run_pending(c: &Connection, cur: i64, progress: Option<&MigrationTracker<'_>>) -> Result<()> {
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
    for (i, m) in MIGRATIONS.iter().enumerate().skip(cur.max(0) as usize) {
        if let Some(progress) = progress {
            progress.report((i + 1) as u32, false);
        }
        if i == 119 {
            // Historical migrations added reasoning effort after the numbered SQL. Finish it
            // before adding Bot specialties so fresh and upgraded databases have the same order.
            add_reasoning_effort(&tx)?;
        }
        if i == 121 {
            ensure_item_lifecycle(&tx)?;
        }
        if i == 135 || i == 137 {
            // 136 and 138 rebuild `bots` referencing `reasoning_effort`; ensure the column exists
            // even if the database started at v120..v137 without having run the i == 119 hook.
            add_reasoning_effort(&tx)?;
        }
        if i == 158 {
            let plan = plan_timezone_migration_159(&tx)?;
            tx.execute_batch(m)?;
            apply_timezone_migration_159(&tx, &plan)?;
            continue;
        }
        if i == 160 {
            tx.execute_batch(m)?;
            converge_ext_ws_caps_migration_161(&tx)?;
            continue;
        }
        tx.execute_batch(m)?;
    }
    ensure_item_lifecycle(&tx)?;
    let broken: Vec<String> = if cur == SCHEMA_VERSION {
        Vec::new()
    } else {
        tx.prepare("SELECT \"table\" || ' -> ' || parent FROM pragma_foreign_key_check")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    if !broken.is_empty() {
        return Err(StoreError::Migration(format!(
            "foreign keys broken after migrating to v{SCHEMA_VERSION}: {}",
            broken.join(", ")
        )));
    }
    if cur == 0 {
        tx.execute(
            "INSERT INTO schema_version (v) VALUES (?)",
            [SCHEMA_VERSION],
        )?;
    } else {
        tx.execute("UPDATE schema_version SET v = ?", [SCHEMA_VERSION])?;
    }
    // every migration needs a build that knows it (letting older builds use one would also need a record
    // of what they wrote since, which nothing keeps); the stamp only ever rises
    let stamp = compat(&tx)?.min_reader.max(SCHEMA_VERSION);
    tx.execute("DELETE FROM schema_compat", [])?;
    tx.execute("INSERT INTO schema_compat (min_reader) VALUES (?)", [stamp])?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod migration_progress_tests {
    use super::*;

    fn old_database() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        for m in &MIGRATIONS[..73] {
            c.execute_batch(m).unwrap();
        }
        c.execute_batch("CREATE TABLE schema_version(v INTEGER NOT NULL); INSERT INTO schema_version VALUES(73);
            CREATE TABLE schema_compat(min_reader INTEGER NOT NULL); INSERT INTO schema_compat VALUES(73);
            INSERT INTO workspaces(id,name,created) VALUES('fixture','Fixture',1);
            INSERT INTO sessions(id,workspace_id,harness,cwd,status,created,updated) VALUES('session','fixture','fixture','.','idle',1,1);
            INSERT INTO runtime_sessions(session_id,node_id,workspace_ref,node_session_id,config_revision,phase,updated)
                VALUES('session','node','fixture','session','1','idle',1);
            INSERT INTO node_streams(node_id,stream,epoch) VALUES('node','events','epoch');").unwrap();
        for n in 0..30 {
            c.execute("INSERT INTO runtime_turns(turn_id,session_id,state,created,updated) VALUES(?1,'session','finished',1,1)", [format!("t{n}")]).unwrap();
            c.execute("INSERT INTO runtime_attempts(attempt_id,turn_id,ordinal,node_id,operation_id,execution,spec,digest,state,created,updated)
                VALUES(?1,?2,0,'node',?3,'fixture','{}','fixture','finished',1,1)", [format!("a{n}"), format!("t{n}"), format!("o{n}")]).unwrap();
        }
        c.execute_batch("WITH RECURSIVE numbers(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM numbers WHERE n<3999)
            INSERT INTO node_event_inbox SELECT 'node','events','epoch',n+1,'e'||n,
                json_object('subject',json_object('of','execution','type','turn','session','session','turn','t'||n,'attempt','a'||n),
                    'body',json_object('type',CASE WHEN n<30 THEN 'attempt_ended' ELSE 'text_delta' END)),1,n+1 FROM numbers;
            ANALYZE; PRAGMA foreign_keys=ON;").unwrap();
        c
    }

    #[test]
    fn reports_vm_work_inside_original_076_and_completion_only_after_commit() {
        let c = old_database();
        let records = Arc::new(Mutex::new(Vec::new()));
        let observed = records.clone();
        migrate_observed(
            &c,
            Some(Arc::new(move |p| observed.lock().unwrap().push(p))),
        )
        .unwrap();
        let seen = records.lock().unwrap();
        let inside: Vec<_> = seen.iter().filter(|p| p.migration == 76).collect();
        assert!(
            inside.windows(2).any(|p| p[1].vm_steps > p[0].vm_steps),
            "no evidence within migration 076: {inside:?}"
        );
        assert!(
            seen.windows(2)
                .all(|p| p[1].vm_steps >= p[0].vm_steps && p[1].migration >= p[0].migration)
        );
        assert!(seen.last().unwrap().complete);
        assert!(seen[..seen.len() - 1].iter().all(|p| !p.complete));
        assert_eq!(compat(&c).unwrap().schema, SCHEMA_VERSION);
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM realtime_output_attempts WHERE stop_evidence='node_event'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            30
        );
    }

    #[test]
    fn failed_migration_rolls_back_restores_foreign_keys_and_removes_the_callback() {
        let c = old_database();
        for m in &MIGRATIONS[73..75] {
            c.execute_batch(m).unwrap();
        }
        c.execute_batch(
            "UPDATE schema_version SET v=75; UPDATE schema_compat SET min_reader=75;
            ALTER TABLE realtime_output_attempts ADD COLUMN stop_evidence TEXT;",
        )
        .unwrap();
        let records = Arc::new(Mutex::new(Vec::new()));
        let observed = records.clone();
        assert!(
            migrate_observed(
                &c,
                Some(Arc::new(move |p| observed.lock().unwrap().push(p)))
            )
            .is_err()
        );
        assert_eq!(compat(&c).unwrap().schema, 75);
        assert_eq!(
            c.pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        let count = records.lock().unwrap().len();
        assert!(records.lock().unwrap().iter().all(|p| !p.complete));
        c.query_row("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<100000) SELECT sum(x) FROM n", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(
            records.lock().unwrap().len(),
            count,
            "observer leaked beyond the failed migration"
        );
    }
}

/// Process-wide SQLite settings, before the first connection: no memory statistics. With them on (the
/// default), every SQLite allocation takes one global mutex, which serializes the read pool.
pub fn tune_sqlite() {
    // SAFETY: sqlite3_config is only valid before sqlite3_initialize; this runs first thing in main
    let rc = unsafe {
        rusqlite::ffi::sqlite3_config(
            rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS,
            0 as std::os::raw::c_int,
        )
    };
    if rc != rusqlite::ffi::SQLITE_OK {
        tracing::warn!("sqlite3_config(MEMSTATUS) = {rc}");
    }
}
