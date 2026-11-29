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

/// A user can speak in any provider space of the chat. Match the workspace owner, their
/// merged contacts and the personal account of that space.
const OWNER_WORDS: &str = "EXISTS (
    WITH RECURSIVE mine(id) AS (
      SELECT p.id FROM parties p JOIN workspace_members wm ON wm.user_id = p.user_id
        WHERE p.workspace_id = decisions.workspace_id AND wm.workspace_id = decisions.workspace_id
          AND wm.role = 'owner'
      UNION SELECT a.party_id FROM connections c JOIN accounts a ON a.id = c.account_id
        JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE c.id = other.connection_id
      UNION SELECT p.id FROM parties p JOIN mine ON p.merged_into = mine.id
    )
    SELECT 1 FROM mine
      WHERE id = reply.sender_party_id
         OR id = (SELECT party_id FROM accounts WHERE id = reply.sender_account_id)
)";

/// Owner accounts across the workspace and personal channel spaces of the same chat.
const OWNER_REACTED: &str = "EXISTS (
    WITH RECURSIVE mine(id) AS (
      SELECT p.id FROM parties p JOIN workspace_members wm ON wm.user_id = p.user_id
        WHERE p.workspace_id = decisions.workspace_id AND wm.workspace_id = decisions.workspace_id
          AND wm.role = 'owner'
      UNION SELECT a.party_id FROM connections c JOIN accounts a ON a.id = c.account_id
        JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE c.id = other.connection_id
      UNION SELECT p.id FROM parties p JOIN mine ON p.merged_into = mine.id
    ),
    owner_accounts(id) AS (
      SELECT a.id FROM accounts a WHERE a.party_id IN (SELECT id FROM mine)
    ),
    scoped AS (
      SELECT r.*, row_number() OVER (
        PARTITION BY r.connection_id, r.actor_account_id, r.emoji
        ORDER BY (r.source_revision IS NOT NULL) DESC, r.source_revision DESC,
                 r.action_at DESC, r.removed DESC, (r.origin <> 'manual') DESC
      ) AS connection_rank
      FROM chan_message_reactions r
      WHERE r.message_id = target.id
    ),
    ranked AS (
      SELECT r.*, row_number() OVER (
        PARTITION BY r.actor_account_id, r.emoji
        ORDER BY r.action_at DESC, r.removed DESC, (r.origin <> 'manual') DESC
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
)";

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
        .and_where(Expr::cust(OWNER_WORDS));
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
        .and_where(Expr::cust(OWNER_REACTED));
        c.all(&rq, |r| {
            replied.insert(r.get(0)?);
            Ok(())
        })?;
    }
    Ok(replied)
}
