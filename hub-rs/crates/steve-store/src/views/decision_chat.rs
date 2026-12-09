//! Stored channel facts used by decision views. All reads run on the decision's read snapshot.

use std::collections::HashSet;
use std::sync::LazyLock;

use sea_query::{Alias, Expr, ExprTrait, JoinType, Query, SelectStatement};
use serde::Deserialize;

use super::CHUNK;
use crate::{Read, Result};

pub const PROXY_MARK: &str = "（由 Steve 代发）";

#[derive(Deserialize)]
struct AutomatedMarkers {
    starts_with: Vec<String>,
    contains: Vec<String>,
    pairs: Vec<[String; 2]>,
}

static AUTOMATED_MARKERS: LazyLock<AutomatedMarkers> = LazyLock::new(|| {
    serde_json::from_str(include_str!("automated_reply_markers.json"))
        .expect("valid automated_reply_markers.json")
});

/// Automated replies on the owner's account do not count as their own words.
pub fn looks_automated(text: &str) -> bool {
    let text = text.trim();
    let markers = &*AUTOMATED_MARKERS;
    markers.starts_with.iter().any(|p| text.starts_with(p))
        || markers.contains.iter().any(|p| text.contains(p))
        || markers
            .pairs
            .iter()
            .any(|[a, b]| text.contains(a) && text.contains(b))
}

/// The inbound message the card is about, including the source of a drafted reply.
pub(super) fn source() -> Expr {
    // Look up each linkage by its index before comparing the candidate messages.
    Expr::cust(
        "CASE m.direction
           WHEN 'in' THEN m.id
           WHEN 'out' THEN (
             SELECT t.id FROM (
               SELECT source_message_id AS id FROM chan_reply_sources WHERE out_message_id = m.id
               UNION ALL SELECT parent.id FROM chan_messages parent
                 WHERE parent.space_id = m.space_id AND parent.external_id = m.reply_to
               UNION ALL SELECT message_id FROM chan_reactions WHERE answer_id = m.id
               UNION ALL SELECT source_message_id FROM output_deliveries WHERE message_id = m.id
             ) matches
             CROSS JOIN chan_messages t ON t.id = matches.id
             WHERE t.workspace_id = decisions.workspace_id AND t.space_id = m.space_id AND t.direction = 'in'
             ORDER BY t.created DESC, t.id LIMIT 1)
         END",
    )
}

pub(super) fn starred() -> Expr {
    Expr::cust(
        "EXISTS (
           WITH RECURSIVE up(id, depth) AS (
             SELECT COALESCE(src.sender_party_id,
                    (SELECT a.party_id FROM accounts a WHERE a.id = src.sender_account_id)), 0
             UNION ALL SELECT p.merged_into, up.depth + 1 FROM parties p JOIN up ON p.id = up.id
               WHERE p.merged_into IS NOT NULL AND up.depth < 5
           )
           SELECT 1 FROM parties p JOIN up ON p.id = up.id
             WHERE p.workspace_id = decisions.workspace_id AND p.important = 1
               AND p.status = 'active' AND coalesce(p.contact_kind, '') <> 'bot' AND p.type <> 'bot'
         )",
    )
}

/// One stable representative space for chat copies seen by different accounts on a provider.
pub(super) fn conversation() -> Expr {
    Expr::cust(
        "(SELECT other.id FROM spaces other
          WHERE other.workspace_id = s.workspace_id
            AND (other.id = s.id OR (other.system_id = s.system_id AND other.external_id = s.external_id))
          ORDER BY other.created, other.id LIMIT 1)",
    )
}

pub(super) fn join_source(q: &mut SelectStatement) {
    q.join_as(
        JoinType::LeftJoin,
        Alias::new("chan_messages"),
        Alias::new("src"),
        Expr::col((Alias::new("src"), Alias::new("id"))).eq(source()),
    );
}

/// A user can speak or react in any provider space of the chat (via either `other.connection_id`
/// or `space_identities`). Match the workspace owner, their merged contacts and any personal
/// (`mode = 'self'`) account on that space.
fn decision_mine_cte() -> String {
    format!(
        "WITH RECURSIVE mine(id) AS (
      SELECT p.id FROM parties p JOIN workspace_members wm ON wm.user_id = p.user_id
        WHERE p.workspace_id = decisions.workspace_id AND wm.workspace_id = decisions.workspace_id
          AND wm.role = '{}'
      UNION SELECT a.party_id FROM connections c JOIN accounts a ON a.id = c.account_id
        JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE c.id = other.connection_id
      UNION SELECT a.party_id FROM space_identities si JOIN connections c ON c.id = si.connection_id
        JOIN accounts a ON a.id = c.account_id
        JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE si.space_id = other.id
      UNION SELECT p.id FROM parties p JOIN mine ON p.merged_into = mine.id
        WHERE p.merged_into IS NOT NULL
    )",
        crate::WORKSPACE_OWNER_ROLE
    )
}

static OWNER_WORDS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "EXISTS (
    {}
    SELECT 1 FROM mine
      WHERE id = reply.sender_party_id
         OR id = (SELECT party_id FROM accounts WHERE id = reply.sender_account_id)
)",
        decision_mine_cte()
    )
});

/// Owner accounts across the workspace and personal channel spaces of the same chat.
static OWNER_REACTED: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "EXISTS (
    {},
    owner_accounts(id) AS (
      SELECT a.id FROM accounts a
       WHERE a.workspace_id = decisions.workspace_id
         AND a.party_id IN (SELECT id FROM mine)
    ),
    scoped AS (
      SELECT r.*, row_number() OVER (
        PARTITION BY r.connection_id, r.actor_account_id, r.emoji
        ORDER BY (r.source_revision IS NOT NULL) DESC, r.source_revision DESC,
                 (r.time_source = 'observed' AND r.removed = 0 AND r.action_at <= target.created) ASC,
                 r.action_at DESC, r.removed DESC,
                 CASE r.origin WHEN 'automated' THEN 2 WHEN 'manual' THEN 1 ELSE 0 END DESC,
                 r.message_external_id DESC, r.message_source_id DESC
      ) AS connection_rank
      FROM chan_message_reactions r
      WHERE r.message_id = target.id
    ),
    ranked AS (
      SELECT r.*, row_number() OVER (
        PARTITION BY r.actor_account_id, r.emoji
        ORDER BY (r.time_source = 'observed' AND r.removed = 0 AND r.action_at <= target.created) ASC,
                 r.action_at DESC, r.removed DESC,
                 CASE r.origin WHEN 'automated' THEN 2 WHEN 'manual' THEN 1 ELSE 0 END DESC,
                 r.message_external_id DESC, r.message_source_id DESC
      ) AS rank
      FROM scoped r WHERE r.connection_rank = 1
    )
    SELECT 1 FROM ranked r
     WHERE r.rank = 1
       AND r.removed = 0
       AND r.origin IN ('manual', 'unknown')
       AND r.actor_account_id IN (SELECT id FROM owner_accounts)
       AND NOT EXISTS (
         SELECT 1 FROM chan_reactions cr
          WHERE cr.message_id = target.id AND cr.as_user = 1 AND cr.emoji = r.emoji
       )
)",
        decision_mine_cte()
    )
});

/// Maximum DM burst window (10 messages × 60 s gap) checked for owner reactions.
const DM_REACTION_BURST_SPAN_MS: i64 = 600_000;

pub(super) fn replied(c: &mut impl Read, ids: &[&str]) -> Result<HashSet<String>> {
    let mut replied = HashSet::new();
    for ids in ids.chunks(CHUNK) {
        let mut q = Query::select();
        q.expr(Expr::cust("decisions.id"))
            .expr(Expr::cust("coalesce(reply.text, '')"))
            .from(Alias::new("decisions"))
            .join_as(
                JoinType::InnerJoin,
                Alias::new("chan_messages"),
                Alias::new("m"),
                Expr::cust(
                    "m.id = decisions.subject_id AND m.workspace_id = decisions.workspace_id",
                ),
            );
        join_source(&mut q);
        q.join_as(
            JoinType::InnerJoin,
            Alias::new("spaces"),
            Alias::new("s"),
            Expr::cust("s.id = src.space_id AND s.workspace_id = decisions.workspace_id"),
        )
        .join_as(
            JoinType::InnerJoin,
            Alias::new("spaces"),
            Alias::new("other"),
            Expr::cust(
                "other.workspace_id = s.workspace_id AND
                  (other.id = s.id OR (other.system_id = s.system_id AND other.external_id = s.external_id))",
            ),
        )
        .join_as(
            JoinType::InnerJoin,
            Alias::new("chan_messages"),
            Alias::new("reply"),
            Expr::cust(
                "reply.space_id = other.id AND reply.direction = 'in' AND reply.created > src.created
                    AND reply.purged IS NULL
                    AND (s.kind = 'dm' OR reply.reply_to = src.external_id
                         OR (src.thread_key IS NOT NULL AND reply.thread_key = src.thread_key))",
            ),
        )
        .and_where(Expr::cust("decisions.id").is_in(ids.iter().copied()))
        .and_where(Expr::cust(&*OWNER_WORDS));
        c.all(&q, |r| {
            let text: String = r.get(1)?;
            if !looks_automated(&text) {
                replied.insert(r.get(0)?);
            }
            Ok(())
        })?;

        // Owner emoji reactions (#277) also settle open cards for the exact reacted message
        // (and, in DMs, earlier uninterrupted messages of the same sender's burst).
        let mut rq = Query::select();
        rq.expr(Expr::cust("decisions.id"))
            .from(Alias::new("decisions"))
            .join_as(
                JoinType::InnerJoin,
                Alias::new("chan_messages"),
                Alias::new("m"),
                Expr::cust(
                    "m.id = decisions.subject_id AND m.workspace_id = decisions.workspace_id",
                ),
            );
        join_source(&mut rq);
        rq.join_as(
            JoinType::InnerJoin,
            Alias::new("spaces"),
            Alias::new("s"),
            Expr::cust("s.id = src.space_id AND s.workspace_id = decisions.workspace_id"),
        )
        .join_as(
            JoinType::InnerJoin,
            Alias::new("spaces"),
            Alias::new("other"),
            Expr::cust(
                "other.workspace_id = s.workspace_id AND
                  (other.id = s.id OR (other.system_id = s.system_id AND other.external_id = s.external_id))",
            ),
        )
        .join_as(
            JoinType::InnerJoin,
            Alias::new("chan_messages"),
            Alias::new("target"),
            Expr::cust(format!(
                "target.space_id = other.id AND target.direction = 'in'
                 AND (target.id = src.id
                      OR (s.kind = 'dm'
                          AND target.created >= src.created
                          AND target.created <= src.created + {DM_REACTION_BURST_SPAN_MS}
                          AND coalesce(target.sender_party_id, target.sender_account_id, '')
                            = coalesce(src.sender_party_id, src.sender_account_id, '')
                          AND NOT EXISTS (
                            SELECT 1 FROM chan_messages mid
                             WHERE mid.space_id = target.space_id AND mid.direction = 'in'
                               AND mid.created > src.created AND mid.created < target.created
                               AND coalesce(mid.sender_party_id, mid.sender_account_id, '')
                                <> coalesce(src.sender_party_id, src.sender_account_id, '')
                          )))"
            )),
        )
        .and_where(Expr::cust("decisions.id").is_in(ids.iter().copied()))
        .and_where(Expr::cust(&*OWNER_REACTED));
        c.all(&rq, |r| {
            replied.insert(r.get(0)?);
            Ok(())
        })?;
    }
    Ok(replied)
}

#[cfg(test)]
mod tests {
    use steve_channel_api::EmojiRef;

    use super::*;
    use crate::channel_message_repo::v2::{UpsertReactionV2, upsert_v2_reaction};
    use crate::{NoPublisher, Store};

    #[test]
    fn replied_recognizes_self_mode_space_identity_on_bot_held_space() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Store::open(dir.path().join("decision_chat.db"), NoPublisher).expect("open store");
        store
            .write_locked(|conn| {
                let tx = conn.unchecked_transaction()?;
                tx.execute(
                    "INSERT INTO workspaces (id, name, created) VALUES ('w1', 'Default', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO users (id, workspace_id, subject, name, role, created)
                     VALUES ('u_owner', 'w1', 's_owner', 'WorkspaceOwner', 'owner', 1)",
                    [],
                )?;
                // `p_self_si` has `user_id = NULL`, so it is recognized ONLY through `space_identities`
                // on `sp_shared` (whose `spaces.connection_id` is held by `c_bot`).
                tx.execute(
                    "INSERT INTO parties (id, workspace_id, type, name, user_id, created_by, created, updated)
                     VALUES
                       ('p_bot', 'w1', 'bot', 'GroupBot', NULL, 'u_owner', 1, 1),
                       ('p_self_si', 'w1', 'person', 'OwnerSelfConn', NULL, 'u_owner', 1, 1),
                       ('p_peer', 'w1', 'person', 'Peer', NULL, 'u_owner', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
                     VALUES
                       ('a_bot', 'w1', 'feishu', 'feishu', 'p_bot', 'bot', 'cli_bot', 'cli_bot', 'manual', 1, 1),
                       ('a_self_si', 'w1', 'feishu', 'feishu', 'p_self_si', 'personal', 'ou_self', 'ou_self', 'manual', 1, 1),
                       ('a_peer', 'w1', 'feishu', 'feishu', 'p_peer', 'personal', 'ou_peer', 'ou_peer', 'manual', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated)
                     VALUES
                       ('c_bot', 'w1', 'a_bot', 'ext_ws', 'none', '{}', 'u_owner', 1, 1),
                       ('c_self', 'w1', 'a_self_si', 'ext_ws', 'none', '{}', 'u_owner', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO channel_settings (connection_id, workspace_id, mode, rules, updated)
                     VALUES
                       ('c_bot', 'w1', 'bot', '{}', 1),
                       ('c_self', 'w1', 'self', '{}', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated)
                     VALUES ('sp_shared', 'w1', 'feishu', 'c_bot', 'group', 'oc_shared', 'Shared Bot Space', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, platform, joined)
                     VALUES
                       ('sp_shared', 'c_bot', 'w1', 'feishu', 1),
                       ('sp_shared', 'c_self', 'w1', 'feishu', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, sender_party_id, sender_account_id, text, status, created)
                     VALUES
                       ('m_rx_unknown', 'w1', 'sp_shared', 'om_1', 'in', 'p_peer', 'a_peer', 'Question 1?', 'received', 1000),
                       ('m_rx_manual', 'w1', 'sp_shared', 'om_2', 'in', 'p_peer', 'a_peer', 'Question 2?', 'received', 1500),
                       ('m_words', 'w1', 'sp_shared', 'om_3', 'in', 'p_peer', 'a_peer', 'Question 3?', 'received', 2000)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, question, status, requested_by, created)
                     VALUES
                       ('d_rx_unknown', 'w1', 'ask', 'chan_message', 'm_rx_unknown', 'reply?', 'open', 'steve', 1000),
                       ('d_rx_manual', 'w1', 'ask', 'chan_message', 'm_rx_manual', 'reply?', 'open', 'steve', 1500),
                       ('d_words', 'w1', 'ask', 'chan_message', 'm_words', 'reply?', 'open', 'steve', 2000)",
                    [],
                )?;
                tx.commit()?;
                Ok(())
            })
            .expect("seed fixture");

        // 1. Peer reaction + `automated` self reaction must NOT mark any decision as replied.
        store
            .write(|w| {
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c_self",
                        space_ext_id: "oc_shared",
                        message_ext_id: "om_1",
                        message_source_id: "7001",
                        message_id: Some("m_rx_unknown"),
                        actor_account_id: "a_peer",
                        emoji: &EmojiRef::unicode("👍"),
                        origin: "manual",
                        removed: false,
                        at: 1100,
                        time_source: "provider",
                        revision: None,
                    },
                )?;
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c_self",
                        space_ext_id: "oc_shared",
                        message_ext_id: "om_2",
                        message_source_id: "7002",
                        message_id: Some("m_rx_manual"),
                        actor_account_id: "a_self_si",
                        emoji: &EmojiRef::unicode("👀"),
                        origin: "automated",
                        removed: false,
                        at: 1600,
                        time_source: "provider",
                        revision: None,
                    },
                )
            })
            .expect("seed peer and automated reactions");

        let before = store
            .read(|r| replied(r, &["d_rx_unknown", "d_rx_manual", "d_words"]))
            .expect("replied before");
        assert!(
            before.is_empty(),
            "peer/automated reactions must not settle: {before:?}"
        );

        // 2. Owner `unknown` and `manual` reactions via `c_self` (`space_identities`) + owner reply
        //    words (`OWNER_WORDS`) MUST all settle via `replied`.
        store
            .write(|w| {
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c_self",
                        space_ext_id: "oc_shared",
                        message_ext_id: "om_1",
                        message_source_id: "7001",
                        message_id: Some("m_rx_unknown"),
                        actor_account_id: "a_self_si",
                        emoji: &EmojiRef::unicode("👌"),
                        origin: "unknown",
                        removed: false,
                        at: 1200,
                        time_source: "observed",
                        revision: None,
                    },
                )?;
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c_self",
                        space_ext_id: "oc_shared",
                        message_ext_id: "om_2",
                        message_source_id: "7002",
                        message_id: Some("m_rx_manual"),
                        actor_account_id: "a_self_si",
                        emoji: &EmojiRef::unicode("👍"),
                        origin: "manual",
                        removed: false,
                        at: 1700,
                        time_source: "provider",
                        revision: None,
                    },
                )
            })
            .expect("seed owner reactions");
        store
            .write_locked(|conn| {
                conn.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, reply_to, direction, sender_party_id, sender_account_id, text, status, created)
                     VALUES ('m_words_reply', 'w1', 'sp_shared', 'om_4', 'om_3', 'in', 'p_self_si', 'a_self_si', 'Handled it.', 'received', 2100)",
                    [],
                )?;
                Ok(())
            })
            .expect("seed owner reply words");

        let after = store
            .read(|r| replied(r, &["d_rx_unknown", "d_rx_manual", "d_words"]))
            .expect("replied after");
        assert!(
            after.contains("d_rx_unknown"),
            "unknown reaction on space_identities self account must settle: {after:?}"
        );
        assert!(
            after.contains("d_rx_manual"),
            "manual reaction on space_identities self account must settle: {after:?}"
        );
        assert!(
            after.contains("d_words"),
            "reply words from space_identities self account must settle: {after:?}"
        );
    }
}
