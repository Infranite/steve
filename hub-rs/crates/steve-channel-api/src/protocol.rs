//! # External Channel Protocol v2 (`channel.v2`)
//!
//! Status: **Protocol version 2** (`channel.v2`), normative specification.
//!
//! The Steve Hub owns and publishes this document as the single authoritative reference for IM
//! channel plugins and self-hosted channel gateways. A plugin author MUST be able to implement a
//! conforming `channel.v2` service from this specification alone without reading Hub internals.
//! The matching Rust contract types live in [`crate`], the wire transport lives in
//! `steve-channel-wire`, the standalone conformance suite & CLI live in
//! `steve-channel-conformance`, and the Hub reference fake lives in `steve_channels::fake::v2`.
//!
//! The keywords **MUST**, **MUST NOT**, **REQUIRED**, **SHALL**, **SHALL NOT**, **SHOULD**,
//! **SHOULD NOT**, **RECOMMENDED**, **MAY**, and **OPTIONAL** in this document are to be
//! interpreted as described in RFC 2119.
//!
//! ---
//!
//! ## 0. Terms and Responsibility Boundary
//!
//! - **Hub**: The Steve Hub. It is the **sole semantic brain**: it owns workspace storage, cross-
//!   account identity linking, trigger evaluation, fail-closed audience classification and
//!   disclosure checks, long-running task↔thread bindings, capability-driven degradation,
//!   interception records and approval flows, and user-facing localization.
//! - **Plugin (Driver / Remote / Server)**: An out-of-process driver bridging one external account
//!   connection on a messaging platform. One account = one process = one connection = one or more
//!   profiles (for example `["channel.v2", "calendar.v1"]`).
//! - **Account Mode (`account_mode`)**: Locked at handshake time for the lifetime of a connection,
//!   never implicitly converted or downgraded:
//!   - `bot`: An independent bot identity.
//!   - `delegated_user`: Acting with the signed-in human owner's account.
//! - **Space (`space_id`)**: A conversation container at the remote platform (`self_note`,
//!   `direct`, `group`, `channel`, or `forum`). The plugin MUST prefer the messaging platform's
//!   canonical chat identifier when one exists so bot and delegated-user connections on the same
//!   platform correlate into one space.
//! - **Locator (`MessageLocator`)**: Identifies a message by `{space_id, source_id?, platform_id?}`.
//!   Every live or sent message carries a stable per-connection `source_id`; `platform_id` is
//!   included whenever the platform assigns one.
//!
//! ### Hard Boundary Rules
//!
//! A `channel.v2` plugin is a **faithful protocol driver and fact translator**:
//! 1. It MUST faithfully translate platform events, three-layer content, audience/member facts,
//!    echo origins, capability gaps, and typed errors.
//! 2. It MUST NOT call LLMs, decide whether Steve should reply, compute disclosure policies,
//!    invent Hub-internal IDs, or emit localized natural-language UI copy to drive Hub logic.
//! 3. It MUST NOT drop embedded rich-text media, leak raw platform mention tokens (such as
//!    `@_user_1`), or replace unknown/system messages with generic placeholder text (such as
//!    `"[system message]"` or `"[unknown]"`).
//! 4. **Platform logic stays in the plugin**: all platform-specific behavior — emoji code mapping,
//!    card layout schemas, platform ID/realm parsing, member/audience queries, rich-text style
//!    conversion, and system-notice text expansion — belongs exclusively inside the plugin (and
//!    any upstream gateway it bundles). The Hub and Web UI operate strictly on platform-agnostic
//!    `channel.v2` primitives and MUST NOT add platform-specific branches.
//!
//! ---
//!
//! ## 1. Transports and Security
//!
//! `channel.v2` defines **one application-layer protocol** carried over either of two transports:
//!
//! ### 1.1 Local Managed Plugin (Default — Unix Domain Socket)
//!
//! - Installed via the Hub plugin store and spawned as a supervised child process by the Hub.
//!   A single installed provider plugin supports **N independent accounts**: each connected account
//!   runs as its own isolated plugin instance (`$STEVE_HOME/plugins/instances/<instance_id>/`) with
//!   its own Unix Domain Socket, Vault credential binding, and private data directory.
//! - A provider plugin MAY bundle and manage its own upstream gateway/helper daemon as part of the
//!   same store package (installed, upgraded, and rolled back together) while presenting one
//!   `channel.v2` Unix Domain Socket to the Hub. When that companion daemon holds per-account
//!   credentials or stateful session files, its store manifest declares `companion.scope =
//!   "per_instance"` so each account instance gets its own isolated companion process and data
//!   directory rather than sharing credentials across accounts.
//! - Listens on a Hub-allocated `0600` Unix Domain Socket inside a `0700` runtime directory
//!   (typically `$STEVE_HOME/run/p-<12hex>.sock`, with short user-private fallback when
//!   `$STEVE_HOME` exceeds the platform `AF_UNIX` `sun_path` limit), passed via
//!   `STEVE_PLUGIN_SOCK`, alongside `STEVE_PLUGIN_DATA` for the persistent private data directory
//!   and `STEVE_PLUGIN_SUPERVISED=1`.
//! - Merged non-secret settings and Vault-decrypted secrets are injected strictly in memory via
//!   an inherited read-only pipe (`STEVE_PLUGIN_CONFIG=/dev/fd/3`) — NEVER written to plaintext
//!   `config.json` or command-line arguments. When a bundled companion daemon is declared, the Hub
//!   additionally passes `STEVE_PLUGIN_COMPANION_ENDPOINT` and an inherited bearer-token pipe
//!   `STEVE_PLUGIN_COMPANION_TOKEN_FILE=/dev/fd/5`.
//! - After reading `STEVE_PLUGIN_CONFIG`, the plugin binds `STEVE_PLUGIN_SOCK` (mode `0600`) and
//!   answers a `channel.v2` `hello` handshake probe to signal readiness; `stdin` remains open as a
//!   parent-liveness sentinel, and EOF on `stdin` initiates graceful drain (§9.4).
//! - Persistent plugin-private state (idempotency ledger, platform caches, ID maps) lives under
//!   `$STEVE_HOME/plugins/instances/<instance_id>/data/` and is included in Hub backups.
//! - Wire framing on Unix sockets is **newline-delimited JSON (NDJSON)**: one UTF-8 JSON-RPC 2.0
//!   object per `\n`-terminated line (no embedded raw newlines, no BOM).
//!
//! ### 1.2 Remote Self-Hosted Gateway (Optional — WebSocket)
//!
//! - The gateway is the WebSocket server and the Hub dials out; the Hub opens no inbound port.
//! - URL validation (checked at connection creation and before every dial):
//!   - Scheme MUST be `wss://`. Plain `ws://` is accepted ONLY to a **literal** loopback IP
//!     (`127.0.0.0/8` or `::1`); hostnames such as `localhost` are refused.
//!   - Userinfo (`@`), fragments (`#`), query strings (`?`), `%` escapes, backslashes, whitespace,
//!     and control characters are refused everywhere in the URL.
//!   - TLS trust uses webpki roots or an explicit leaf certificate pin (`sha256:<64 hex>`).
//! - Credential: `Authorization: Bearer <token>` on the WebSocket upgrade and media HTTP requests
//!   (16–4096 bytes of printable ASCII, no whitespace; never in URLs, queries, frames, or logs).
//!   Upgrade 401/403 puts the connection in `auth_required` without a reconnect loop.
//! - Each WebSocket **text** frame holds one UTF-8 JSON-RPC 2.0 object. Binary frames and
//!   JSON-RPC batch arrays are protocol errors (close code `1003`).
//!
//! ### 1.3 Security Invariants
//!
//! - **No server-initiated outbound commands**: The plugin MUST NOT send requests instructing the
//!   Hub to send messages, alter settings, or fetch URLs. Outbound writes originate solely from
//!   the Hub.
//! - **Validation**: Every field is validated against the bounds of §2–§8. Malformed single events
//!   inside a batch are logged and skipped; frames exceeding byte/item ceilings or carrying invalid
//!   JSON-RPC terminate the transport without acking.
//! - **Media origin isolation**: Bearer tokens are NEVER sent to any other origin, redirects
//!   (3xx) are refused, and content URLs (e.g. `avatar_url`, `native_url`) are NEVER fetched with
//!   the plugin credential.
//!
//! ---
//!
//! ## 2. Framing, Exact Protocol Version, and Limits
//!
//! ### 2.1 Protocol Version (Strict Equality)
//!
//! - `protocol_version` is a single positive integer. This specification is **`2`**.
//! - There is **no** `[min, max]` range negotiation. Both Hub and plugin MUST speak exact version
//!   `2`. If versions differ, the server MUST answer `unsupported_version` (`-32001`) with
//!   `detail: {"kind": "unsupported_version", "supported": [2]}` and close the connection.
//! - Within version 2, structured capabilities carry per-domain `spec_version` integers (§3.3) so
//!   optional capability extensions evolve cleanly without ambiguous boolean bags.
//!
//! ### 2.2 Identifiers and Timestamps
//!
//! - All opaque IDs (`space_id`, `thread_id`, `source_id`, `platform_id`, `asset_id`, `event_id`,
//!   `principal.id`, `action_id`, `interaction_id`, `reaction_id`, `cursor`) are UTF-8 strings of
//!   **1–256 bytes** (cursors up to **1024 bytes**), containing no ASCII control characters.
//! - Remote IDs MUST NOT begin with the reserved Hub prefix `fp:`.
//! - `realm`, `plugin_id`, and `platform_code` MUST be 1–64 bytes of `[a-z0-9._-]`.
//! - `idempotency_key` MUST be 1–128 bytes of `[A-Za-z0-9._:-]`.
//! - All timestamps (`TimestampMs`) are signed 64-bit integer **UTC Unix milliseconds**. Receivers
//!   refuse timestamps before `2000-01-01T00:00:00Z` (`946684800000`) or more than 24 hours ahead
//!   of the receiver's clock. `time_precision_ms` MUST be within `1..=60000`.
//!
//! ### 2.3 Hard Ceilings (`ChannelLimits`)
//!
//! The plugin advertises its concrete limits in `ChannelHello.limits`. The Hub enforces the lesser
//! of the plugin's advertised limit and the Hub ceiling below:
//!
//! | Limit | Hub ceiling | Default / typical |
//! |---|---|---|
//! | `max_frame_bytes` | `1_048_576` (1 MiB) | `1_048_576` |
//! | `max_text_chars` | `65_536` | `4_000` |
//! | `max_text_bytes` | `262_144` (256 KiB) | `153_600` |
//! | `max_blocks_per_message` | `256` | `128` |
//! | `max_attachments_per_message` | `32` | `16` |
//! | `max_attachment_bytes` | Hub download cap | platform limit (e.g. 25 MiB) |
//! | `max_batch_items` | `200` | `100` |
//! | `max_unacked_batches` | `16` | `4` |
//! | `max_ids_per_call` | `100` | `50` |
//! | `history_max_limit` | `200` | `50` |
//! | `write_per_sec` / `write_burst` | unpaced if omitted | `5.0` / `5` |
//! | `max_inflight_requests` | `32` | `32` |
//! | `max_callback_deadline_ms` | `10_000` | `2_500` |
//!
//! ---
//!
//! ## 3. Handshake (`hello`), Identity, and Structured Capabilities
//!
//! ### 3.1 Handshake Sequence
//!
//! The first request on a new transport MUST be `hello` sent by the Hub within **10 s**. Any
//! other method received before `hello` succeeds MUST fail with `not_ready` (`-32000`) and close
//! the transport (WebSocket close code `1008`).
//!
//! Request (`Hub -> Plugin`):
//!
//! ```json
//! {
//!   "jsonrpc": "2.0",
//!   "id": 1,
//!   "method": "hello",
//!   "params": {
//!     "protocol_version": 2,
//!     "hub_version": "0.22.0",
//!     "time_ms": 1796140800000,
//!     "enabled_capabilities": [],
//!     "hub_features": ["message_content_updated"]
//!   }
//! }
//! ```
//!
//! Optional `hub_features` lists inbound event/protocol extensions supported by this Hub
//! (default empty; unknown feature strings MUST be ignored). Plugins MAY downgrade unadvertised
//! `channel.v2` extensions such as `message_content_updated` onto older `message_edited` payloads
//! so older Hubs never reject batches with unknown event variants.
//!
//! Response (`Plugin -> Hub`, `ChannelHello`):
//!
//! ```json
//! {
//!   "jsonrpc": "2.0",
//!   "id": 1,
//!   "result": {
//!     "protocol_version": 2,
//!     "plugin_id": "example-im",
//!     "plugin_version": "0.2.0",
//!     "platform_code": "example_chat",
//!     "profiles": [
//!       { "id": "channel.v2", "spec_version": 1, "capabilities": ["im.core"] }
//!     ],
//!     "account_mode": "bot",
//!     "realm": "acme-7f3a",
//!     "tenant": {
//!       "kind": "enterprise",
//!       "tenant_key": "acme-7f3a",
//!       "name": "Acme Corp",
//!       "verified_domains": ["acme.example"]
//!     },
//!     "self_org_profile": {
//!       "title": "Automation Bot",
//!       "department_chain": [{ "id": "dept_root", "name": "Engineering" }],
//!       "active": true
//!     },
//!     "self_principal": {
//!       "id": "u_bot_1",
//!       "kind": "bot",
//!       "display_name": "Steve Bot",
//!       "name_source": "directory",
//!       "avatar_url": null,
//!       "is_external": false,
//!       "cross_app_keys": [{ "kind": "union_id", "value": "u_cross_abc123" }]
//!     },
//!     "auth_state": "ready",
//!     "write_policy": "allowed",
//!     "time_precision_ms": 1,
//!     "time_ms": 1796140800012,
//!     "limits": {
//!       "max_frame_bytes": 1048576,
//!       "max_text_chars": 4000,
//!       "max_text_bytes": 153600,
//!       "max_blocks_per_message": 128,
//!       "max_attachments_per_message": 16,
//!       "max_attachment_bytes": 26214400,
//!       "max_batch_items": 100,
//!       "max_unacked_batches": 4,
//!       "max_ids_per_call": 50,
//!       "history_max_limit": 50,
//!       "write_per_sec": 5.0,
//!       "write_burst": 5,
//!       "max_inflight_requests": 32,
//!       "max_callback_deadline_ms": 2500
//!     },
//!     "capabilities": { "...": "see §3.3" }
//!   }
//! }
//! ```
//!
//! ### 3.2 Identity, Tenant Self-Classification, Multi-Account & Mode Invariants
//!
//! - `platform_code` is a **metadata label only** (e.g. grouping accounts under their real
//!   platform). Hub core business logic MUST NEVER branch on `platform_code`.
//! - **Multi-account identity quadruple & reconnect settings preservation**: One installed plugin
//!   binary MAY back arbitrarily many simultaneous connections. Each connected account is uniquely
//!   identified by `(plugin_id, account_mode, realm, self_principal.id)`
//!   (`ChannelHello::account_identity_key()`).
//!   - Each connection owns an isolated instance directory, sync cursor, idempotency ledger, and
//!     optional `per_instance` companion daemon.
//!   - The plugin MUST compute `realm` and `self_principal.id` deterministically from stable
//!     platform account/tenant identifiers — NEVER from ephemeral session tokens, random install
//!     UUIDs, or local directory names — so credential rotation/re-creation and plugin reinstall
//!     always produce the exact same identity quadruple.
//!   - When the same account reconnects (including after credential revocation/re-creation or
//!     plugin reinstall/upgrade), the Hub MUST match by `(plugin_id, account_mode, realm,
//!     self_principal.id)` and **reuse the existing connection**, preserving its `channel_settings`
//!     (command trigger toggle & prefix, default handling mode/policy) and per-space
//!     `space_settings` rather than creating a new connection with reset defaults.
//! - `account_mode` MUST be `"bot"` or `"delegated_user"`, and MUST agree with the connection's
//!   configured identity. Changing `realm`, `self_principal.id`, or `account_mode` across
//!   reconnects MUST fail with `account_changed` and pause the connection for re-authorization.
//! - **Plugin-side tenant/org self-classification (`tenant: TenantInfo`)**: On connect, the plugin
//!   itself determines whether the account belongs to an `enterprise` organization, a `personal`
//!   consumer account, a `community` workspace, or `unknown` (fail-closed non-enterprise).
//!   - `personal` accounts MUST NOT populate `tenant.name`, `tenant.verified_domains`, or
//!     `self_org_profile`. The Hub MUST NEVER create or bind an organization party (`org_party_id`)
//!     for `personal` or `unknown` connections.
//!   - Only `enterprise` accounts bind an `org_party_id` (derived deterministically from
//!     `(platform_code, tenant_key/realm)` and verified domains). Two accounts under different
//!     enterprises MUST remain strictly separated across disclosure boundaries.
//! - `self_principal.cross_app_keys` carries stable cross-application identifiers (`union_id`,
//!   `email`, `global_handle`, `tenant_user_id`) so the Hub can deterministically correlate the
//!   same human across bot and delegated-user accounts without guessing by display name.
//!
//! ### 3.3 Versioned Structured Capabilities (`ChannelCapabilities`)
//!
//! Every capability domain is reported using the tagged `CapabilityState<T>` envelope:
//!
//! - `{"state": "available", "spec_version": 1, "spec": { ... }}`
//! - `{"state": "degraded", "spec_version": 1, "spec": { ... }, "reason": { ... }}`
//! - `{"state": "unavailable", "reason": { ... }}`
//!
//! `CapabilityGapReason` explicitly distinguishes **why** a capability is unavailable or degraded:
//! - `{"kind": "platform_unsupported"}` — the messaging platform does not support this feature.
//! - `{"kind": "mode_unsupported"}` — the current `account_mode` cannot use it (for example,
//!   interactive cards in `delegated_user` mode).
//! - `{"kind": "missing_permission", "scope_code": "<scope>"}` — the credential lacks a required
//!   OAuth/API scope; the Hub surfaces `scope_code` to guide re-authorization.
//! - `{"kind": "auth_required"}` — the upstream session must re-authenticate first.
//! - `{"kind": "disabled_by_remote_policy"}` — an upstream admin or gateway policy disabled it.
//!
//! The 15 capability domains in `ChannelCapabilities` are:
//!
//! | Domain | Spec type | Key fields |
//! |---|---|---|
//! | `threads` | `ThreadSpec` | `model` (`sub_stream` \| `child_space`), `can_start_from_message`, `can_create_standalone_topic`, `supports_broadcast_to_space`, `supports_thread_history` |
//! | `reply_quote` | `ReplyQuoteSpec` | `supports_inbound_quote`, `supports_outbound_quote`, `supports_quote_inside_thread`, `degrades_to_prefix_quote` |
//! | `rich_text` | `RichTextSpec` | `inbound_styles`, `outbound_styles` (`bold`, `italic`, `strike`, `underline`, `code`, `spoiler`), `supports_code_blocks`, `supports_lists`, `supports_headings`, `supports_block_quotes`, `supports_dividers`, `supports_footer_block`, `supports_inline_mentions`, `supports_custom_emoji` |
//! | `attachments` | `AttachmentSpec` | `readable_kinds`, `writable_kinds`, `supports_embedded_rich_media`, `supports_voice_transcript`, `max_upload_bytes`, `max_download_bytes` |
//! | `cards` | `CardSpec` | `can_extract_inbound`, `can_send_outbound`, `supports_actions`, `supports_fields`, `supports_footer`, `max_actions` |
//! | `editing` | `EditSpec` | `receives_inbound_edits`, `can_edit_text`, `can_edit_card`, `min_interval_ms`, `max_window_secs`, `max_edits_per_message` |
//! | `deletion` | `DeleteSpec` | `receives_inbound_deletes`, `can_delete_own_messages`, `max_window_secs` |
//! | `reactions` | `ReactionSpec` | `receives_inbound_reactions`, `can_add_remove_reactions`, `supports_custom_emoji`, `distinguishes_manual_origin` |
//! | `read_state` | `ReadStateSpec` | `receives_inbound_read_watermarks`, `can_mark_read_outbound`, `reports_unread_count` |
//! | `history` | `HistorySpec` | `supports_space_history`, `supports_get_message`, `supports_thread_history`, `supports_forward_expand`, `supports_platform_search`, `retention_window_secs` |
//! | `audience` | `AudienceSpec` | `can_list_spaces`, `can_list_members`, `reports_member_count`, `reports_external_boundary`, `receives_membership_events`, `cross_app_keys` |
//! | `interactivity` | `InteractivitySpec` | `card_actions`, `slash_commands`, `ack_deadline_ms`, `supports_in_place_card_update` |
//! | `signals` | `SignalSpec` | `receives_typing`, `can_send_typing`, `supports_pin_events`, `can_open_direct_space` |
//! | `native_links` | `NativeLinkSpec` | `space_links`, `thread_links`, `message_links` |
//! | `directory` | `DirectorySpec` | `supports_self_context`, `supports_people_lookup`, `supports_department_list`, `supports_department_members`, `supports_search`, `provides_reporting_line`, `max_page_limit` |
//! | `live_turn` | `LiveTurnSpec` | `supports_streaming_updates`, `supports_structured_process`, `supports_stop_action`, `supports_approval_prompt`, `supports_human_input_form`, `supports_proactive_notify`, `stream_update_interval_ms`, `max_card_answer_chars` |
//!
//! ### 3.4 Capability Honesty and Dynamic Updates
//!
//! 1. **Honesty**: A plugin claiming `Available` for a capability MUST NOT answer
//!    `capability_unsupported` when that capability is exercised. Conversely, if a capability is
//!    declared `Unavailable`, calling its method MUST fail with `capability_unsupported` before
//!    causing any side effect.
//! 2. **Dynamic probing**: If a platform lacks a permission introspection API and an operation
//!    first discovers a missing scope at runtime, the plugin MUST return `permission_denied` with
//!    `MissingScope { scope_code }` AND emit `InboundEvent::CapabilitiesChanged` updating that
//!    domain to `Unavailable(MissingPermission { scope_code })` so the Hub stops retrying and
//!    updates UI state immediately.
//! 3. **Four-layer intersection & user toggle push (`capabilities.configure`)**: Effective
//!    capabilities in the Hub are always computed as
//!    `manifest_decl ∩ runtime_capabilities ∩ hub_policy ∩ user_toggles`. The Hub MAY push
//!    updated `enabled_capabilities` at handshake (`HelloParams`) or runtime via
//!    `capabilities.configure {"enabled_capabilities": [...]}` returning the updated
//!    `ChannelCapabilities`.
//!
//! ### 3.5 Sender Display Name Four-Tier Fallback (`NameResolutionSource`)
//!
//! Real IM platforms frequently withhold contact directory scopes or omit author display names in
//! message events. Display-name resolution MUST run **inside the plugin** via a deterministic,
//! bounded four-tier fallback chain and annotate `PrincipalRef.name_source`:
//!
//! 1. **Tier 1 (`directory`)**: Authoritative contact/org directory lookup (`people.lookup` /
//!    `directory.people.lookup`) when permitted.
//! 2. **Tier 2 (`message_inline`)**: Display name embedded in the message sender payload or
//!    in `@mention` records within the same message/batch.
//! 3. **Tier 3 (`cached_roster`)**: Plugin-local persistent bounded LRU name book
//!    (`NAME_BOOK_MAX_ENTRIES = 5000`, `NAME_BOOK_TOUCH_DEBOUNCE_SECS = 300`, stored in the
//!    instance's private data directory) persisted across restarts.
//! 4. **Tier 4 (`member_scan` / `mention_window`)**: Lazy bounded fallbacks when Tiers 1–3 miss:
//!    - `member_scan`: resumable space member pagination capped at `MEMBER_SCAN_MAX_PAGES_PER_ROUND`
//!      (3 pages/round) and `MEMBER_SCAN_TOTAL_PAGES_CAP` (20 pages/space).
//!    - `mention_window`: bounded surrounding history scan (`MENTION_SCAN_WINDOW_PAGES = 2`) for
//!      historical `@mention` displays referencing the same `PrincipalId`.
//!
//! If all four tiers miss, the plugin emits `display_name: None` with `name_source: Some(Unresolved)`.
//! The Hub maintains its own persisted `channel_names` table and merges updates **monotonically**
//! by `NameResolutionSource::priority_rank()` (`Directory(5) > MemberScan(4) > MessageInline(3) >
//! MentionWindow(2) > CachedRoster(1) > Unresolved(0)`). Hub core and Web UI MUST NEVER match
//! platform-specific ID prefixes (e.g. regexes over opaque user IDs) to guess whether a name is
//! unresolved.
//!
//! ---
//!
//! ## 4. Unified Three-Layer Content Model (`MessageContent`)
//!
//! Inbound and outbound messages share one strongly-typed `MessageContent` contract:
//!
//! ```json
//! {
//!   "blocks": [
//!     {
//!       "type": "paragraph",
//!       "inlines": [
//!         { "type": "text", "text": "Please review " },
//!         { "type": "styled", "flags": { "strike": true }, "children": [{ "type": "text", "text": "v1" }] },
//!         { "type": "text", "text": " v2 " },
//!         { "type": "mention", "target": { "kind": "user", "principal": { "id": "u_7", "kind": "human", "display_name": "Ada" }, "is_self": false } }
//!       ]
//!     },
//!     {
//!       "type": "attachment",
//!       "attachment": {
//!         "asset_id": "img_42",
//!         "kind": "image",
//!         "downloadable": true,
//!         "name": "diagram.png",
//!         "mime": "image/png",
//!         "width": 1200,
//!         "height": 800
//!       }
//!     }
//!   ],
//!   "plain_fallback": "Please review ~~v1~~ v2 @Ada\n[image: diagram.png]",
//!   "provenance": {
//!     "fidelity": { "kind": "full" },
//!     "native_url": "https://example.chat/messages/m_901",
//!     "platform_type": "post"
//!   }
//! }
//! ```
//!
//! ### 4.1 The Three Layers
//!
//! 1. **Layer 1 (`blocks: Vec<ContentBlock>`)** — Faithful structural representation:
//!    - `paragraph { inlines }`
//!    - `heading { level (1..=6), inlines }`
//!    - `list { ordered, start, items: [[ContentBlock]] }`
//!    - `block_quote { blocks }`
//!    - `code_block { language?, code }`
//!    - `divider`
//!    - `attachment { attachment: AttachmentRef }` — **multi-attachment native**: every image,
//!      file, audio clip, video, or sticker embedded inside a rich post MUST be preserved as an
//!      `attachment` block in document order.
//!    - `card { card: SemanticCard }` — platform-agnostic card (`header`, `body`, `fields`,
//!      `actions`, `footer`). Inbound platform cards MUST be extracted into `SemanticCard` blocks
//!      (or at minimum `SummaryOnly` provenance with readable `plain_fallback` + `native_url`).
//!    - `forwarded_bundle { bundle: ForwardedBundle }` — single or merged-forward conversation
//!      transcript (`title`, `item_count`, `items`, `expand_ref?`).
//!    - `shared_object { object: SharedObject }` — shared space, contact card, document, calendar
//!      event, poll, or location.
//!    - `footer { inlines }` — structured attribution/recipient footer (replaces ad-hoc `"[AI] "`
//!      string prefixes).
//!    - `unsupported { unsupported: UnsupportedBlock }` — faithful structured fallback for unknown
//!      or platform-exclusive message types.
//! 2. **Layer 2 (`plain_fallback: String`)** — Deterministic human- and model-readable plain text:
//!    - Mentions MUST be rendered as readable `@<display_name>` (never raw platform tokens such as
//!      `@_user_1` or `<at user_id="...">`).
//!    - Cards, forwards, attachments, and unknown types MUST contribute readable summaries.
//!    - MUST NOT be a generic placeholder such as `"[system message]"`, `"[unknown]"`, or
//!      `"[unsupported message]"`.
//! 3. **Layer 3 (`provenance: ContentProvenance`)** — Fidelity and escape hatch:
//!    - `fidelity`: `{"kind": "full"}` | `{"kind": "partial", "omitted": ["..."]}` |
//!      `{"kind": "summary_only"}`.
//!    - `native_url`: optional deep link to open the original message in the native IM client.
//!    - `platform_type`: optional diagnostic platform message type tag (never used for core logic
//!      branching).
//!
//! ### 4.2 Inline Nodes (`InlineNode`)
//!
//! - `{"type": "text", "text": "..."}`
//! - `{"type": "styled", "flags": {"bold"?, "italic"?, "strike"?, "underline"?, "code"?, "spoiler"?}, "children": [InlineNode]}`
//! - `{"type": "link", "url": "...", "label": [InlineNode]}`
//! - `{"type": "mention", "target": MentionTarget}` where `MentionTarget` is:
//!   - `{"kind": "user", "principal": PrincipalRef, "is_self": bool}`
//!   - `{"kind": "all"}`
//!   - `{"kind": "here"}`
//!   - `{"kind": "role", "id": "...", "label": "..."}`
//!   - `{"kind": "space", "space_id": "...", "label": "..."?}`
//! - `{"type": "emoji", "emoji": {"kind": "unicode", "glyph": "👍"} | {"kind": "custom", "key": "...", "shortcode": "...", "asset": "..."?}}`
//! - `{"type": "line_break"}`
//!
//! ### 4.3 Unknown / Platform-Exclusive Message Fidelity (`UnsupportedBlock`)
//!
//! When a plugin encounters a message type it cannot structurally render, it MUST emit an
//! `UnsupportedBlock`:
//! - `platform_type`: non-empty platform type identifier (e.g. `"custom_transfer"`, `"vote"`).
//! - `category`: `"system"` | `"card"` | `"app_object"` | `"media"` | `"financial"` | `"other"`.
//! - `title` and/or `summary`: non-empty human-readable description when available from the
//!   platform, or `native_url` pointing to the original item.
//! - `provenance.fidelity` MUST be `"summary_only"` or `"partial"`.
//!
//! ### 4.4 Outbound Content Degradation Chain
//!
//! The Hub sends `MessageContent` using the highest fidelity declared by the plugin:
//! `SemanticCard` → `RichText` (`blocks`) → `plain_fallback`. If a plugin must further degrade an
//! outbound element (for example, rendering mentions as plain text or degrading a card to rich
//! text), it MUST record the corresponding `DegradationCode` in `MessageReceipt.degradations`.
//!
//! ---
//!
//! ## 5. Unified Inbound Event Stream, Cursor, Ack, and Echo Attribution
//!
//! ### 5.1 Subscription, Watermark, Backpressure, and Ack
//!
//! - **`changes.subscribe`** params: `{"from": {"kind": "now"}}` or
//!   `{"from": {"kind": "resume", "cursor": "<SyncCursor>"}}`.
//!   Result: `{"subscription": "...", "watermark_ms": <i64>, "resumed": bool, "next_seq": <u64>}`.
//!   - With `from: now`, the server MUST NOT deliver events created before `watermark_ms`.
//!   - With `from: resume`, the server continues immediately after the saved cursor; expired or
//!     unrecognized cursors MUST return `cursor_too_old` or `cursor_unknown`.
//!   - Cursor retention SHOULD be at least **24 hours** and survive plugin restarts.
//! - **`changes.batch`** notification (`Plugin -> Hub`):
//!   `{"subscription": "...", "seq": <u64>, "cursor": "<SyncCursor>", "events": [InboundEnvelope]}`.
//!   - `seq` MUST strictly increase within a subscription.
//!   - At most `max_unacked_batches` batches may be outstanding. On buffer overflow or upstream
//!     disconnects, the plugin MUST emit `InboundEvent::StreamGap` rather than dropping events
//!     silently.
//!   - Redelivered unacked batches MUST carry the exact same `seq`, `cursor`, and `events`.
//! - **`changes.ack`** request (`Hub -> Plugin`):
//!   `{"subscription": "...", "seq": <u64>}` → `{}`. Cumulative; sent ONLY after Hub persistence
//!   commits.
//!
//! ### 5.2 Envelope and Event Variants (`InboundEnvelope` / `InboundEvent`)
//!
//! Every item in a batch is an `InboundEnvelope`:
//! `{"event_id": "...", "cursor": "..."?, "occurred_at": <i64>, "time_precision_ms": <u32>, "received_at": <i64>, "payload": {"type": "...", "data": { ... }}}`.
//!
//! All 17 typed `InboundEvent` variants:
//!
//! 1. **Message lifecycle**:
//!    - `message_created`: new message with `locator` (carrying `space_id`), `thread_id?`,
//!      `root_locator?`, `reply_to?`, `sender`, `actor_origin`, `content: MessageContent`,
//!      `created_at`, `edited_at?`, `mentions_self`, `is_backfill`, `reactions?`, `deleted?`.
//!    - `message_edited`: genuine author/publisher edit (`target: MessageLocator`, `edited_at`,
//!      `revision?`, `editor?`, `actor_origin`, `new_content: MessageContent`).
//!    - `message_content_updated`: non-edit content refresh such as interactive card updates or
//!      streaming snapshots (`target: MessageLocator`, `updated_at`, `revision?`, `actor?`,
//!      `actor_origin`, `new_content: MessageContent`); MUST NOT overwrite `edited_at`.
//!    - `message_deleted`: `target: MessageLocator`, `deleted_at`, `actor?`, `actor_origin`,
//!      `reason` (`recalled_by_sender` | `removed_by_moderator` | `expired` | `unknown`).
//!    - `reaction_changed`: `target: MessageLocator`, `actor`, `actor_origin`, `emoji: EmojiRef`,
//!      `op` (`add` | `remove`), `reaction_id?`.
//!    - `read_updated`: `space_id`, `thread_id?`, `actor`, `actor_origin`, `up_to_locator?`,
//!      `up_to_at?`, `unread_count?`.
//!    - `pin_changed`: `target: MessageLocator`, `pinned: bool`, `actor?`, `actor_origin`.
//! 2. **Space, thread, and membership facts** (elevated out of fake message bubbles):
//!    - `space_updated`: `space_id`, `change` (`joined` | `left` | `archived` | `unarchived` |
//!      `renamed` | `avatar_changed` | `external_boundary_changed` | `metadata_changed`),
//!      `metadata?: SpaceMetadata`.
//!    - `membership_changed`: `space_id`, `change` (`added` | `removed` | `role_changed`),
//!      `members: [SpaceMember]`, `external_boundary?`, `member_count?`.
//!    - `thread_updated`: `space_id`, `thread_id`, `title?`, `archived?`, `reply_count?`.
//!    - `system_notice`: `space_id`, `thread_id?`, `notice_kind`, `content: MessageContent`,
//!      `actor?` (system timeline notices MUST use `system_notice` and MUST NEVER masquerade as
//!      bot chat messages).
//! 3. **Interactive callbacks and commands** (deadline-bounded):
//!    - `interaction_triggered`: `interaction_id`, `deadline_ms`, `space_id`, `thread_id?`,
//!      `target: MessageLocator`, `actor`, `action_id`, `values: {key: value}`.
//!    - `command_invoked`: `interaction_id`, `deadline_ms`, `space_id`, `thread_id?`, `actor`,
//!      `command`, `raw_args`.
//! 4. **Signals, gaps, and operational state**:
//!    - `typing`: `space_id`, `thread_id?`, `actor`, `expires_in_ms` (`cursor` is `null`).
//!    - `stream_gap`: `reason` (`upstream_reconnect` | `buffer_overflow` | `cursor_expired` |
//!      `permission_changed`), `affected_spaces` (`{"kind": "all"}` | `{"kind": "list", "spaces": [...]}`),
//!      `from_ms`, `to_ms`.
//!    - `auth_state_changed`: `auth_state`, `write_policy`, `reason_code?`.
//!    - `capabilities_changed`: full updated `ChannelCapabilities`.
//!
//! ### 5.3 Mandatory Echo Attribution (`ActorOrigin`)
//!
//! Every message, edit, delete, reaction, read, and pin event carries `actor_origin`:
//! - `{"kind": "peer"}` — another person or bot.
//! - `{"kind": "self_manual"}` — the human account holder acted directly in the native IM client.
//!   In `delegated_user` mode this immediately triggers Hub yield / owner-handled semantics
//!   (canceling pending drafts and approvals).
//! - `{"kind": "self_via_plugin", "idempotency_key": "..."?}` — an echo of an action performed by
//!   Steve through this plugin. The Hub MUST ignore it as a trigger and MUST NOT mistake it for
//!   manual owner intervention.
//! - `{"kind": "system"}` — platform system event.
//! - `{"kind": "unknown"}` — origin could not be proven; treated fail-safe (never triggers
//!   automation).
//!
//! If the upstream platform does not provide native echo markers, the plugin MUST correlate
//! recent outbound `idempotency_key` / `MessageReceipt.locator` records in its private data
//! directory to distinguish `self_via_plugin` from `self_manual`.
//!
//! ---
//!
//! ## 6. Orthogonal Outbound Targets, Writes, Idempotency, and Interaction Ack
//!
//! ### 6.1 Orthogonal `OutboundTarget`
//!
//! Placement into a thread and quoting a specific message are **independent fields**:
//!
//! ```json
//! {
//!   "space_id": "sp_123",
//!   "thread": { "kind": "existing", "thread_id": "th_42" },
//!   "reply_to": { "space_id": "sp_123", "source_id": "src_99", "platform_id": "pm_99" },
//!   "broadcast_to_space": false
//! }
//! ```
//!
//! `thread` variants:
//! - `{"kind": "main_timeline"}` — post directly in the space's main timeline.
//! - `{"kind": "existing", "thread_id": "..."}` — append inside an existing thread.
//! - `{"kind": "start_from_message", "locator": MessageLocator}` — start a thread anchored at a
//!   main-timeline message.
//! - `{"kind": "create_topic", "title": "..."}` — create a standalone topic in a forum/topic
//!   space.
//!
//! Any `thread` variant MAY be combined with `reply_to: null` OR `reply_to: MessageLocator` (for
//! example, posting inside `existing(th_42)` while quoting child message `pm_99`). Every method
//! accepting a `MessageLocator` MUST resolve by `source_id`, `platform_id`, or both.
//!
//! ### 6.2 Write Safety Guards (Mandatory on Every Write)
//!
//! Every mutating request carries:
//! - `idempotency_key`: persisted by the plugin for **at least 24 hours**.
//!   - Identical `(idempotency_key, canonical_params)` MUST return the original receipt with **zero**
//!     additional upstream side effects.
//!   - Same `idempotency_key` with different params MUST fail with `idempotency_conflict` (`-32013`).
//! - `expected_sender: PrincipalId` and `expected_mode: AccountMode`: verified **before any side
//!   effect**. Mismatch on principal ID or account mode MUST fail with `account_changed` (`-32005`).
//!
//! ### 6.3 Outbound Methods
//!
//! | Method | Params | Result | Notes |
//! |---|---|---|---|
//! | `messages.send` | `SendMessageReq` | `MessageReceipt` | Required when `write_policy != forbidden`. Returns stable `locator`, `thread_id?`, `sent_at`, `native_url?`, `degradations[]`. |
//! | `messages.edit` | `EditMessageReq` | `EditReceipt` | Requires `editing` capability (`can_edit_text` / `can_edit_card`). |
//! | `messages.delete` | `DeleteMessageReq` | `{}` | Requires `deletion.can_delete_own_messages`. Idempotent if already deleted. |
//! | `reactions.mutate` | `ReactionReq` (`op: add\|remove`, `reaction: semantic\|emoji`) | `ReactionReceipt?` | Requires `reactions.can_add_remove_reactions`. Semantic values: `ack` (👀), `done` (✅), `failed` (❌). |
//! | `messages.mark_read` | `MarkReadReq` | `{}` | Requires `read_state.can_mark_read_outbound`. |
//! | `signals.typing` | `TypingReq` | `{}` | Requires `signals.can_send_typing`. Best-effort. |
//! | `spaces.open_direct` | `OpenDirectSpaceReq` | `SpaceMetadata` | Requires `signals.can_open_direct_space`. |
//! | `interactions.ack` | `{interaction_id, ack: InteractionAck}` | `{}` | Two-phase fast ack within `interactivity.ack_deadline_ms`. |
//!
//! ### 6.4 Two-Phase Interactive Callback Ack (`InteractionAck`)
//!
//! Many IM platforms require interactive card callbacks to be acknowledged within 3 seconds.
//! When the Hub receives `interaction_triggered` or `command_invoked`, it MUST call
//! `interactions.ack` before `deadline_ms` with one of:
//! - `{"kind": "accepted_silent"}`
//! - `{"kind": "toast", "code": "<NoticeCode>", "params": {...}}`
//! - `{"kind": "update_card", "card": SemanticCard}` (synchronous in-place update)
//! - `{"kind": "deferred", "loading_code": "<NoticeCode>"}` (immediate ack followed by async
//!   `messages.edit`)
//!
//! If the deadline has already elapsed, the plugin returns `callback_deadline_missed`.
//!
//! ---
//!
//! ## 7. Reads, History, Audience Facts, and Media Transfer
//!
//! ### 7.1 Read Methods
//!
//! | Method | Params | Result | Notes |
//! |---|---|---|---|
//! | `spaces.get` | `{space_id}` | `SpaceMetadata` | Required. Includes `kind` (`self_note\|direct\|group\|channel\|forum`), `member_count?`, `human_member_count?`, `bot_member_count?`, `external_boundary` (`internal_only\|has_external\|unknown`), `avatar_url?`, `native_url?`. |
//! | `spaces.list` | `SpaceListReq` | `SpaceListPage` | Gated by `audience.can_list_spaces`. |
//! | `spaces.members` | `MemberListReq` | `MemberListPage` | Gated by `audience.can_list_members`. MUST return `complete: bool`; Hub treats `complete: false` or unknown `external_boundary` fail-closed. |
//! | `people.lookup` | `ProfileLookupReq` | `ProfileLookupRes` | Required. Batch lookup up to `max_ids_per_call`; missing scopes reported in `missing_scopes[]`. |
//! | `messages.get` | `GetMessagesReq` | `{messages: [MessageCreatedEvent \| null]}` | Required. Accepts `MessageLocator` (`source_id` and/or `platform_id`). |
//! | `messages.history` | `HistoryReq` | `HistoryPage` | Required. `[from_ms, to_ms)` max 31 days; returns `complete: bool`. |
//! | `threads.history` | `ThreadHistoryReq` | `HistoryPage` | Required when `threads.supports_thread_history` is true. |
//! | `messages.expand_forward` | `ExpandForwardReq` | `ForwardedBundle` | Gated by `history.supports_forward_expand`. |
//! | `messages.search` | `SearchReq` | `HistoryPage` | Gated by `history.supports_platform_search`. |
//!
//! ### 7.2 Bounded Organization Directory Sync (`directory.*`)
//!
//! Gated by `capabilities.directory`. Directory synchronization is strictly **bounded,
//! deterministic, and resumable** — plugins MUST NOT attempt unbounded full-company crawls.
//! Hub synchronizes a 3-layer bounded ego-centric subgraph:
//! - **Layer 0 (connect)**: `ChannelHello.tenant` + `ChannelHello.self_org_profile`.
//! - **Layer 1 (initial seed)**: `directory.self_context` returning `self_profile`, upward
//!   `manager_chain` (at most `MAX_REPORTING_CHAIN_HOPS = 4` hops, loop-free), bounded
//!   `direct_reports` (at most `MAX_DIRECT_REPORTS_SEED = 50`), and `department_chain` (at most
//!   `MAX_DEPT_CHAIN_DEPTH = 16`, with up to `MAX_SELF_DEPT_CHAIN_SYNC = 3` levels seeded eagerly).
//! - **Layer 2 (on-demand & resumable paging)**: `directory.people.lookup`,
//!   `directory.departments.list`, `directory.department_members.list`, and
//!   `directory.people.search`, capped per page at `min(requested, spec.max_page_limit,
//!   MAX_DIRECTORY_PAGE_LIMIT)` and per background round at `MAX_DIRECTORY_PAGES_PER_ROUND = 10`.
//!
//! | Method | Params | Result | Notes |
//! |---|---|---|---|
//! | `directory.self_context` | `{}` | `DirectorySelfContext` | Gated by `directory.supports_self_context`. Returns tenant, self org profile, upward manager chain, and direct reports. |
//! | `directory.people.lookup` | `DirectoryLookupReq` | `DirectoryLookupRes` | Gated by `directory.supports_people_lookup`. Batch capped at `limits.max_ids_per_call`; returns `people[]` and `not_found[]`. |
//! | `directory.departments.list` | `DepartmentListReq` | `DepartmentListPage` | Gated by `directory.supports_department_list`. Deterministic resumable `cursor`/`next_cursor`/`has_more` pagination. |
//! | `directory.department_members.list` | `DepartmentMembersReq` | `OrgPersonPage` | Gated by `directory.supports_department_members`. Deterministic resumable `cursor`/`next_cursor`/`has_more` pagination. |
//! | `directory.people.search` | `DirectorySearchReq` | `OrgPersonPage` | Gated by `directory.supports_search`. On-demand read-only colleague search capped by `max_page_limit`. |
//!
//! When `directory` is `Unavailable` (e.g. `Personal` account with `PlatformUnsupported`, or
//! `Enterprise` missing a contact scope with `MissingPermission`), calling any `directory.*`
//! method MUST fail cleanly with `capability_unsupported` before any upstream request.
//!
//! ### 7.3 Media Transfer (Out-of-Band Only)
//!
//! Media bytes MUST NEVER be base64-inlined into JSON-RPC frames:
//! - **Local Unix socket plugins (`SMV2` binary media side-channel on the same Unix socket)**:
//!   The client opens a short-lived connection to the plugin's Unix socket and writes the 4-byte
//!   magic prefix `SMV2` (distinguishing it from `{...}` NDJSON control sessions), followed by
//!   one `\n`-terminated UTF-8 JSON `MediaStreamReqHeader` line (capped at 16 KiB):
//!   - Download: `{"op": "download", "req": MediaDownloadReq}\n`. Server replies with
//!     `{"status": "download_ok", "mime": "...", "size_bytes": <u64>, "sha256_hex": "..."}\n`
//!     followed by exactly `size_bytes` raw bytes (capped at `req.max_bytes` and SHA-256
//!     verified by the Hub), or `{"status": "err", "error": ChannelError}\n`.
//!   - Upload: `{"op": "upload", "expected_sender": "<PrincipalId>", "expected_mode": ..., "kind": ...,
//!     "name"?: ..., "mime": "...", "size_bytes": <u64>}\n` followed by exactly `size_bytes` raw
//!     bytes. Server replies with `{"status": "upload_ok", "res": MediaUploadRes}\n` or
//!     `{"status": "err", "error": ChannelError}\n`.
//! - **Remote gateways**: Same-origin HTTP with `Authorization: Bearer <token>`, zero redirects:
//!   - Download: `GET <origin>/v2/media/<url-escaped asset_id>?space_id=...&source_id=...&platform_id=...`
//!     with `X-Max-Bytes: <max>`. Returns `200` with `Content-Type`, optional `X-Content-Sha256`,
//!     and raw bytes (capped at `max_bytes`), or an HTTP error status (`413` if oversized) with a
//!     `ChannelError` JSON body.
//!   - Upload: `POST <origin>/v2/media` with raw body, `Content-Type`, `X-Media-Kind`,
//!     `X-Expected-Sender`, `X-Expected-Mode`, and optional `X-Media-Name`. Returns `200` with
//!     `{"asset_id": "...", "sha256_hex": "...", "size_bytes": <u64>}`, or an error status with
//!     `ChannelError` JSON body.
//!
//! ---
//!
//! ## 8. Structured Error Taxonomy (`ChannelError`)
//!
//! Every JSON-RPC error object carries a strongly-typed `data` payload conforming to
//! [`crate::ChannelError`]. Natural-language `message` strings are diagnostic only
//! and MUST NEVER drive Hub control flow or contain secrets.
//!
//! ```json
//! {
//!   "code": -32007,
//!   "message": "rate limited",
//!   "data": {
//!     "code": "rate_limited",
//!     "retry": { "kind": "after_ms", "delay_ms": 1500 },
//!     "scope": "operation",
//!     "detail": { "kind": "rate_limited", "retry_after_ms": 1500 },
//!     "platform_raw_code": "UPSTREAM_RATE_LIMIT"
//!   }
//! }
//! ```
//!
//! | `ChannelErrorCode` | JSON-RPC `code` | Default `retry` | `scope` |
//! |---|---|---|---|
//! | `invalid_request` | `-32602` | `never` | `operation` |
//! | `capability_unsupported` | `-32601` | `never` | `operation` |
//! | `internal_error` | `-32603` | `backoff` | `operation` |
//! | `not_ready` | `-32000` | `backoff` | `connection` |
//! | `unsupported_version` | `-32001` | `never` | `connection` |
//! | `auth_expired` | `-32002` | `never` | `connection` |
//! | `auth_revoked` | `-32003` | `never` | `connection` |
//! | `session_locked` | `-32004` | `never` | `connection` |
//! | `account_changed` | `-32005` | `never` | `connection` |
//! | `write_forbidden` | `-32006` | `never` | `connection` |
//! | `rate_limited` | `-32007` | `after_ms` / `backoff` | `operation` |
//! | `space_not_found` | `-32008` | `never` | `target_space` |
//! | `permission_denied` | `-32009` | `never` | `operation` / `connection` |
//! | `cursor_unknown` | `-32010` | `never` | `connection` |
//! | `cursor_too_old` | `-32011` | `never` | `connection` |
//! | `content_too_large` | `-32012` | `never` | `operation` |
//! | `idempotency_conflict` | `-32013` | `never` | `operation` |
//! | `upstream_unavailable` | `-32014` | `backoff` | `connection` |
//! | `network_timeout` | `-32015` | `backoff` | `operation` |
//! | `target_forbidden` | `-32016` | `never` | `target_space` |
//! | `thread_not_found` | `-32017` | `never` | `target_space` |
//! | `message_not_found` | `-32018` | `never` | `operation` |
//! | `message_not_editable` | `-32019` | `never` | `operation` |
//! | `not_space_member` | `-32020` | `never` | `target_space` |
//! | `space_archived` | `-32021` | `never` | `target_space` |
//! | `attachment_invalid` | `-32022` | `never` | `operation` |
//! | `unsupported_content` | `-32023` | `never` | `operation` |
//! | `callback_deadline_missed` | `-32024` | `never` | `operation` |
//!
//! ---
//!
//! ## 9. Operations, Health, Metrics, Disconnect, and Graceful Drain
//!
//! ### 9.1 Liveness (`ping`, `health.get`)
//!
//! - The Hub sends `ping {}` every 20 s (`{"time_ms": <i64>}`). Sixty seconds without any frame
//!   from the plugin drops and reconnects the transport.
//! - `health.get {}` returns `DriverHealth { auth_state, write_policy, upstream_state,
//!   since_ms, detail_code? }`.
//!
//! ### 9.2 Bounded Non-PII Metrics (`metrics.report`)
//!
//! Plugins periodically push `metrics.report` notifications carrying bounded counters and latency
//! summaries (`upstream_requests`, `upstream_errors`, `upstream_latency_ms[]`, `inbound_events`,
//! `outbound_events`, `inbound_queue_depth`, `upstream_connected`, `reconnects`,
//! `rate_limit_hits`). The Hub forwards these into the unified `steve_plugin_*` metric family
//! keyed solely by the Hub-trusted `plugin` label — NEVER by space IDs, message IDs, user IDs, or
//! message text.
//!
//! ### 9.3 Disconnect and Upstream Revocation (`session.disconnect`)
//!
//! Before deleting a connection, the Hub calls `session.disconnect {"revoke_upstream": true}`.
//! The plugin attempts to revoke its upstream credential/session and returns
//! `{"revoke_status": "revoked" | "unsupported" | "failed" | "skipped", "reason_code"?: "...", "manual_command"?: "..."}`.
//! An `"unsupported"` or `"failed"` result NEVER blocks local disconnection in the Hub; the Hub
//! renders localized guidance from `reason_code` and offers one-click copy of `manual_command`.
//!
//! ### 9.4 Graceful Drain
//!
//! On `stdin` EOF (local socket) or transport shutdown, the plugin SHOULD drain in-flight writes,
//! interaction acks, and idempotency/cursor flushes within a 5 s grace window before exiting `0`.
//!
//! ---
//!
//! ## 10. Multi-Profile Coexistence (`profiles[]`)
//!
//! A single provider plugin process MAY declare multiple profiles in `ChannelHello.profiles`
//! (for example `["channel.v2", "calendar.v1", "workspace_ops.v1"]`) sharing one process, one
//! credential, one `realm`, and one `self_principal`. Non-IM profile requests are dispatched via
//! `profile.call {"profile": "<id>", "method": "<name>", "arguments": {...}}` and MUST NOT be
//! exposed as unguarded agent tools around the owning Hub domain module.
//!
//! ---
//!
//! ## 11. Conformance Suite and Capability Certification
//!
//! Every `channel.v2` plugin MUST pass the Hub's conformance suite (`steve_channels::conformance`)
//! before release and before activation. The suite reads `ChannelHello` first, runs all mandatory
//! core groups (`G0`–`G6`), and dynamically runs every capability group (`T-*`) for which the
//! plugin declares `Available` (while verifying that `Unavailable` capabilities reject cleanly
//! with `capability_unsupported`):
//!
//! - **G0 Handshake & Honesty** (mandatory): exact `protocol_version == 2`, valid `ChannelHello`,
//!   honesty check between declared capabilities and actual error codes.
//! - **G1 Cursor, Ack & Gap** (mandatory): `from: now` watermark, strictly increasing `seq`,
//!   redelivery invariance, `max_unacked_batches` backpressure, `StreamGap` on loss.
//! - **G2 Idempotency & Identity Guard** (mandatory): 24h retry dedup, `idempotency_conflict`,
//!   `expected_sender` / `expected_mode` zero-side-effect `account_changed`.
//! - **G3 Three-Layer Content & Unknown Fidelity** (mandatory): zero raw mention placeholders,
//!   embedded rich-text media preservation, readable inbound card `plain_fallback`, structured
//!   `UnsupportedBlock` with zero generic placeholders.
//! - **G4 Echo Attribution** (mandatory): `self_via_plugin { idempotency_key }` vs `self_manual`
//!   vs `peer` attribution.
//! - **G5 Error Taxonomy & Rate Limits** (mandatory): exact `ChannelErrorCode` + `RetryDirective`
//!   mapping without connection crash or secret leaks.
//! - **G6 Ops & Graceful Drain** (mandatory): `ping`, health transitions, graceful drain, bounded
//!   non-PII metrics.
//! - **T-Thread / T-Reply** (gated by `threads` / `reply_quote`): four-quadrant orthogonality of
//!   `thread` (`main_timeline`, `existing`, `start_from_message`, `create_topic`) × `reply_to`
//!   (including quoting a child message inside an existing thread) and `source_id`-only locators.
//! - **T-Rich / T-Card / T-Media** (gated by `rich_text` / `cards` / `attachments`): rich inline
//!   styles (bold/italic/strikethrough/code/links) round-trip, attachment SHA-256 and oversize
//!   rejection, semantic card rendering and degradation receipts.
//! - **T-Lifecycle** (gated by `editing` / `deletion` / `reactions` / `read_state`): inbound and
//!   outbound edit, delete, reaction (with `ActorOrigin`), and read watermark contracts.
//! - **T-History / T-Audience** (gated by `history` / `audience`): space history, thread history,
//!   merged-forward expansion, member listing with `complete`, `external_boundary`, cross-app keys.
//! - **T-Interactive** (gated by `interactivity`): card button/form callbacks, `InteractionAck`
//!   within `ack_deadline_ms`, actor verification, in-place card update.
//! - **T-Directory** (mandatory tenant check + gated by `directory`): verifies `TenantInfo`
//!   classification invariants (Personal accounts never declare org name/domains/profile),
//!   honest `capability_unsupported` refusal when `directory` is unavailable, bounded
//!   `directory.self_context` (manager chain hops, direct report caps, dept chain depth),
//!   `directory.people.lookup` batch cap & `not_found`, and deterministic resumable pagination
//!   for `directory.departments.list`, `directory.department_members.list`, and
//!   `directory.people.search`.
//! - **T-LiveTurn** (gated by `live_turn`): verifies `turns.open` / `turns.event` /
//!   `turns.close` lifecycle, idempotent turn open/close, identity & mode guard refusal,
//!   long-answer continuation receipt, fail-closed `turns.prompt_approval` / `turns.settle_approval`
//!   and `turns.prompt_input` / `turns.settle_input` bounds validation, `turns.notify`
//!   idempotency and summary bounds, `InteractionAction` callback round-trip, and honest
//!   `ModeUnsupported` refusal on `DelegatedUser` accounts.
