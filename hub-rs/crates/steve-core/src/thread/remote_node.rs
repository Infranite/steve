//! Deterministic inspection, exact token matching, and Node-channel diagnosis for remote Nodes.
//! Remote machines always execute via the Steve Node channel (Bot sessions / Node operations),
//! never via SSH (tailcat SSH is only for initial remote Node installation).

use steve_node_api::ConfinementStatus;
use steve_types::devices::NodeOfflineReason;

use crate::runtime::RemoteNodeSnapshot;

/// Explicit diagnostic classification of a remote Node on the Node channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteNodeVerdict {
    Ready,
    Offline,
    Paused,
    UpgradeOnly,
    ExecDisabled,
    NoHarness,
}

impl RemoteNodeVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Offline => "offline",
            Self::Paused => "paused",
            Self::UpgradeOnly => "upgrade_only",
            Self::ExecDisabled => "exec_disabled",
            Self::NoHarness => "no_harness",
        }
    }
}

fn token_spans(haystack_lower: &str, needle_lower: &str) -> Vec<(usize, usize)> {
    if needle_lower.chars().count() < 2 {
        return Vec::new();
    }
    let ascii_only = needle_lower.is_ascii();
    let bytes = haystack_lower.as_bytes();
    let nlen = needle_lower.len();
    let mut spans = Vec::new();
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(needle_lower) {
        let abs = start + pos;
        let right = abs + nlen;
        let matched = if !ascii_only {
            true
        } else {
            let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
            let right_ok = right >= bytes.len() || !bytes[right].is_ascii_alphanumeric();
            left_ok && right_ok
        };
        if matched {
            spans.push((abs, right));
        }
        let step = haystack_lower[abs..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start = abs + step;
    }
    spans
}

fn strictly_contains(outer: (usize, usize), inner: (usize, usize)) -> bool {
    outer.0 <= inner.0 && outer.1 >= inner.1 && (outer.0 < inner.0 || outer.1 > inner.1)
}

/// Match an explicit remote Node mentioned in `text` via case-insensitive token match against
/// `node.id` or `node.name` (`len >= 2`), dropping shorter matches strictly contained inside
/// another Node's match and returning `None` when zero or multiple distinct Nodes match.
pub fn match_target_remote_node<'a>(
    text: &str,
    nodes: &'a [RemoteNodeSnapshot],
) -> Option<&'a RemoteNodeSnapshot> {
    if nodes.is_empty() {
        return None;
    }
    let lower = text.to_lowercase();
    let mut matched: Vec<(&'a RemoteNodeSnapshot, Vec<(usize, usize)>)> = Vec::new();

    for node in nodes {
        let id_lower = node.id.trim().to_lowercase();
        let name_lower = node.name.trim().to_lowercase();
        let mut spans = token_spans(&lower, &id_lower);
        if name_lower != id_lower {
            spans.extend(token_spans(&lower, &name_lower));
        }
        if !spans.is_empty() {
            matched.push((node, spans));
        }
    }

    let mut winners = matched.iter().enumerate().filter_map(|(i, (node, spans))| {
        let has_undominated_span = spans.iter().any(|&span| {
            !matched.iter().enumerate().any(|(j, (other, other_spans))| {
                j != i
                    && other.id != node.id
                    && other_spans
                        .iter()
                        .any(|&outer| strictly_contains(outer, span))
            })
        });
        has_undominated_span.then_some(*node)
    });

    let first = winners.next()?;
    if winners.next().is_some() {
        None
    } else {
        Some(first)
    }
}

/// Deterministically classify the operational state of a remote Node on the Node channel.
pub fn diagnose_remote_node(node: &RemoteNodeSnapshot) -> RemoteNodeVerdict {
    if node.paused {
        RemoteNodeVerdict::Paused
    } else if node.upgrade_only {
        RemoteNodeVerdict::UpgradeOnly
    } else if !node.online {
        RemoteNodeVerdict::Offline
    } else if node.exec_allowed == Some(false) {
        RemoteNodeVerdict::ExecDisabled
    } else if node.ready_harnesses.is_empty() {
        RemoteNodeVerdict::NoHarness
    } else {
        RemoteNodeVerdict::Ready
    }
}

pub fn format_link_summary(node: &RemoteNodeSnapshot) -> String {
    let transport = node
        .transport
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("node");
    match node.rtt_ms {
        Some(rtt) => format!("{transport}, {rtt}ms"),
        None => transport.to_string(),
    }
}

fn format_confinement(confinement: Option<&ConfinementStatus>) -> String {
    match confinement {
        Some(ConfinementStatus::Confined { backend }) => format!("sandbox={backend}"),
        Some(ConfinementStatus::Unconfined { reason }) => {
            if reason.trim().is_empty() {
                "unconfined".to_string()
            } else {
                format!("unconfined: {reason}")
            }
        }
        None => steve_i18n::t!("core.thread.remote_node_not_reported"),
    }
}

fn format_offline_reason(reason: Option<NodeOfflineReason>) -> String {
    match reason {
        Some(NodeOfflineReason::AwaitingConfirmation) => {
            steve_i18n::t!("core.node.offline_reason.awaiting_confirmation")
        }
        Some(NodeOfflineReason::Revoked) => steve_i18n::t!("core.node.offline_reason.revoked"),
        Some(NodeOfflineReason::ProtocolMismatch) => {
            steve_i18n::t!("core.node.offline_reason.protocol_mismatch")
        }
        Some(NodeOfflineReason::HandshakeFailed) => {
            steve_i18n::t!("core.node.offline_reason.handshake_failed")
        }
        Some(NodeOfflineReason::NeverConnected) => {
            steve_i18n::t!("core.node.offline_reason.never_connected")
        }
        Some(NodeOfflineReason::Unreachable) | None => {
            steve_i18n::t!("core.node.offline_reason.unreachable")
        }
    }
}

fn display_name(node: &RemoteNodeSnapshot) -> &str {
    let trimmed = node.name.trim();
    if trimmed.is_empty() {
        &node.id
    } else {
        trimmed
    }
}

/// Format plain-language diagnostic copy for `verdict` on the Node channel.
pub fn format_remote_node_diagnostic(
    node: &RemoteNodeSnapshot,
    verdict: RemoteNodeVerdict,
) -> String {
    let name = display_name(node);
    let link = format_link_summary(node);
    let transport = node
        .transport
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| steve_i18n::t!("core.thread.remote_node_not_reported"));
    match verdict {
        RemoteNodeVerdict::Ready => steve_i18n::t!(
            "core.thread.remote_node_no_bot",
            name = name,
            id = &node.id,
            link = &link,
            harnesses = &node.ready_harnesses.join(", "),
            item = "-"
        ),
        RemoteNodeVerdict::Offline => steve_i18n::t!(
            "core.thread.remote_node_offline",
            name = name,
            id = &node.id,
            reason = &format_offline_reason(node.offline_reason),
            transport = &transport
        ),
        RemoteNodeVerdict::Paused => {
            steve_i18n::t!("core.thread.remote_node_paused", name = name, id = &node.id)
        }
        RemoteNodeVerdict::UpgradeOnly => steve_i18n::t!(
            "core.thread.remote_node_upgrade_only",
            name = name,
            id = &node.id
        ),
        RemoteNodeVerdict::ExecDisabled => steve_i18n::t!(
            "core.thread.remote_node_exec_disabled",
            name = name,
            id = &node.id,
            link = &link,
            confinement = &format_confinement(node.confinement.as_ref())
        ),
        RemoteNodeVerdict::NoHarness => {
            let unavailable = if node.unavailable_harnesses.is_empty() {
                steve_i18n::t!("core.thread.remote_node_not_reported")
            } else {
                node.unavailable_harnesses.join(", ")
            };
            steve_i18n::t!(
                "core.thread.remote_node_no_harness",
                name = name,
                id = &node.id,
                link = &link,
                unavailable = &unavailable
            )
        }
    }
}

/// Format plain-language copy when the remote Node is ready over the Node channel and a
/// `NO_EXECUTOR` decision card has been opened for joining or creating a Bot.
pub fn format_remote_node_no_bot_reply(node: &RemoteNodeSnapshot, item_id: &str) -> String {
    let harnesses = if node.ready_harnesses.is_empty() {
        steve_i18n::t!("core.thread.remote_node_not_reported")
    } else {
        node.ready_harnesses.join(", ")
    };
    steve_i18n::t!(
        "core.thread.remote_node_no_bot",
        name = display_name(node),
        id = &node.id,
        link = &format_link_summary(node),
        harnesses = &harnesses,
        item = item_id
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, name: &str) -> RemoteNodeSnapshot {
        RemoteNodeSnapshot {
            id: id.into(),
            name: name.into(),
            online: true,
            paused: false,
            upgrade_only: false,
            offline_reason: None,
            transport: Some("tailcat".into()),
            rtt_ms: Some(355),
            exec_allowed: Some(true),
            confinement: Some(ConfinementStatus::Confined {
                backend: "bubblewrap".into(),
            }),
            ready_harnesses: vec!["claude-code".into(), "codex".into()],
            unavailable_harnesses: vec![],
        }
    }

    #[test]
    fn matches_explicit_remote_node_tokens_and_breaks_ties_safely() {
        let nodes = vec![
            node("n_remote_1", "dev-box"),
            node("n_remote_2", "build-box"),
        ];
        assert_eq!(
            match_target_remote_node("看看 dev-box 上的会话记录", &nodes).map(|n| n.id.as_str()),
            Some("n_remote_1")
        );
        assert_eq!(
            match_target_remote_node("check build-box logs", &nodes).map(|n| n.id.as_str()),
            Some("n_remote_2")
        );
        assert_eq!(
            match_target_remote_node("compare dev-box and build-box", &nodes),
            None
        );
        assert_eq!(match_target_remote_node("今天写一份设计方案", &nodes), None);

        let short_id = vec![node("dev", "dev")];
        assert_eq!(match_target_remote_node("device settings", &short_id), None);
        assert_eq!(
            match_target_remote_node("check dev status", &short_id).map(|n| n.id.as_str()),
            Some("dev")
        );

        let overlapping = vec![node("n_a", "dev"), node("n_b", "dev-box")];
        assert_eq!(
            match_target_remote_node("check dev-box logs", &overlapping).map(|n| n.id.as_str()),
            Some("n_b")
        );
        assert_eq!(
            match_target_remote_node("check dev and dev-box", &overlapping),
            None
        );
    }

    #[test]
    fn diagnoses_distinct_remote_node_verdicts_and_copy() {
        let base = node("n_remote_1", "dev-box");
        assert_eq!(diagnose_remote_node(&base), RemoteNodeVerdict::Ready);

        let mut paused = base.clone();
        paused.paused = true;
        assert_eq!(diagnose_remote_node(&paused), RemoteNodeVerdict::Paused);

        let mut upgrade_only = base.clone();
        upgrade_only.upgrade_only = true;
        upgrade_only.online = false;
        assert_eq!(
            diagnose_remote_node(&upgrade_only),
            RemoteNodeVerdict::UpgradeOnly
        );

        let mut offline = base.clone();
        offline.online = false;
        offline.offline_reason = Some(NodeOfflineReason::Unreachable);
        assert_eq!(diagnose_remote_node(&offline), RemoteNodeVerdict::Offline);

        let mut no_exec = base.clone();
        no_exec.exec_allowed = Some(false);
        assert_eq!(
            diagnose_remote_node(&no_exec),
            RemoteNodeVerdict::ExecDisabled
        );

        let mut no_harness = base.clone();
        no_harness.ready_harnesses.clear();
        no_harness.unavailable_harnesses = vec!["codex (not_installed)".into()];
        assert_eq!(
            diagnose_remote_node(&no_harness),
            RemoteNodeVerdict::NoHarness
        );

        let mut distinct = std::collections::HashSet::new();
        for (snap, verdict) in [
            (base, RemoteNodeVerdict::Ready),
            (paused, RemoteNodeVerdict::Paused),
            (upgrade_only, RemoteNodeVerdict::UpgradeOnly),
            (offline, RemoteNodeVerdict::Offline),
            (no_exec, RemoteNodeVerdict::ExecDisabled),
            (no_harness, RemoteNodeVerdict::NoHarness),
        ] {
            let text = format_remote_node_diagnostic(&snap, verdict);
            assert!(text.contains("Node"), "{text}");
            distinct.insert(text);
        }
        assert_eq!(distinct.len(), 6);
    }
}
