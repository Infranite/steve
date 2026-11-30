//! Deterministic inspection, matching, and Node-channel diagnosis for remote Nodes.
//! Remote machines always execute via the Steve Node channel (Bot sessions / Node operations),
//! never via SSH (tailcat SSH is only for initial remote Node installation).

use std::sync::LazyLock;

use regex::Regex;
use steve_node_api::ConfinementStatus;
use steve_types::devices::NodeOfflineReason;

use crate::runtime::RemoteNodeSnapshot;
use crate::thread::decide;

fn compile_multilingual(mut pattern_for: impl FnMut(&'static str) -> String) -> Regex {
    let joined = steve_i18n::LOCALES
        .into_iter()
        .map(|locale| pattern_for(locale))
        .filter(|p| !p.trim().is_empty())
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!("(?i)(?:{joined})")).expect("valid localized remote_node matcher regex")
}

/// Implicit references to a remote development machine or Node when the workspace has a unique
/// visible remote Node.
static IMPLICIT_REMOTE_MACHINE: LazyLock<Regex> = LazyLock::new(|| {
    compile_multilingual(|locale| {
        steve_i18n::with(locale, || steve_i18n::t!("core.remote_node.match_machine"))
    })
});

/// Verbs/nouns indicating the user wants Steve/Bot to act on projects, sessions, files, or logs
/// on a remote Node rather than merely asking its status.
static REMOTE_WORK_INTENT: LazyLock<Regex> = LazyLock::new(|| {
    compile_multilingual(|locale| {
        steve_i18n::with(locale, || steve_i18n::t!("core.remote_node.match_work"))
    })
});

/// Verbs indicating strictly read-only inspection or summarization (used to recommend `plan` mode
/// while keeping `ask` as the default permission tier for new Bots).
static READONLY_VERB: LazyLock<Regex> = LazyLock::new(|| {
    compile_multilingual(|locale| {
        steve_i18n::with(locale, || steve_i18n::t!("core.remote_node.match_readonly"))
    })
});

/// Verbs indicating workspace/code/repo mutations. Any match suppresses the `plan` recommendation.
static MUTATING_VERB: LazyLock<Regex> = LazyLock::new(|| {
    compile_multilingual(|locale| {
        steve_i18n::with(locale, || steve_i18n::t!("core.remote_node.match_mutating"))
    })
});

/// Maintenance actions best served directly over coordinator Node-channel tools (harness login,
/// harness install/upgrade, and node_audit maintenance log reads) rather than dispatching a Bot item.
static COORDINATOR_NODE_MAINTENANCE: LazyLock<Regex> = LazyLock::new(|| {
    compile_multilingual(|locale| {
        steve_i18n::with(locale, || {
            steve_i18n::t!("core.remote_node.match_maintenance")
        })
    })
});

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

/// Returns `true` when `title`/`goal` requests read-only inspection without mutating actions.
pub fn is_readonly_task(title: &str, goal: &str) -> bool {
    (READONLY_VERB.is_match(title) || READONLY_VERB.is_match(goal))
        && !MUTATING_VERB.is_match(title)
        && !MUTATING_VERB.is_match(goal)
}

/// Returns `true` when `text` asks for direct Node-channel harness sign-in, install/upgrade, or
/// maintenance log inspection handled by coordinator `steve_node_*` tools.
pub fn is_coordinator_node_maintenance(text: &str) -> bool {
    COORDINATOR_NODE_MAINTENANCE.is_match(text)
}

/// Returns `true` when `text` asks to work on or inspect projects/sessions/files/logs on a remote
/// machine, as opposed to purely asking a Node's link status.
pub fn wants_remote_node_work(text: &str) -> bool {
    REMOTE_WORK_INTENT.is_match(text)
        || decide::names_work(text)
        || decide::needs_machine_tools(text)
}

fn contains_token(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.chars().count() < 2 {
        return false;
    }
    let ascii_only = needle_lower.is_ascii();
    let bytes = haystack_lower.as_bytes();
    let nlen = needle_lower.len();
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(needle_lower) {
        let abs = start + pos;
        if !ascii_only {
            return true;
        }
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right = abs + nlen;
        let right_ok = right >= bytes.len() || !bytes[right].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        let step = haystack_lower[abs..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start = abs + step;
    }
    false
}

/// Match the target remote Node mentioned in `text`.
///
/// 1. Explicit case-insensitive match against `node.id` or `node.name` (`len >= 2`), preferring
///    the longest match and returning `None` if two distinct Nodes tie for the longest match.
/// 2. If no Node matched explicitly and the workspace sees exactly one remote Node, match implicit
///    remote-machine references such as `"那台机器"` or `"remote machine"`.
pub fn match_target_remote_node<'a>(
    text: &str,
    nodes: &'a [RemoteNodeSnapshot],
) -> Option<&'a RemoteNodeSnapshot> {
    if nodes.is_empty() {
        return None;
    }
    let lower = text.to_lowercase();
    let mut best_len = 0usize;
    let mut best: Option<&'a RemoteNodeSnapshot> = None;
    let mut tied = false;

    for node in nodes {
        let id_lower = node.id.trim().to_lowercase();
        let name_lower = node.name.trim().to_lowercase();
        let matched_len = [id_lower, name_lower]
            .into_iter()
            .filter(|cand| contains_token(&lower, cand))
            .map(|cand| cand.chars().count())
            .max()
            .unwrap_or(0);
        if matched_len == 0 {
            continue;
        }
        if matched_len > best_len {
            best_len = matched_len;
            best = Some(node);
            tied = false;
        } else if matched_len == best_len && best.is_some_and(|prev| prev.id != node.id) {
            tied = true;
        }
    }

    if let Some(hit) = best {
        return (!tied).then_some(hit);
    }

    if nodes.len() == 1 && IMPLICIT_REMOTE_MACHINE.is_match(text) {
        return Some(&nodes[0]);
    }

    None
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

/// Format plain-language diagnostic copy for non-`Ready` verdicts on the Node channel.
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
    fn matches_explicit_or_single_implicit_remote_node() {
        let single = vec![node("n_remote_1", "dev-box")];
        assert_eq!(
            match_target_remote_node("读那台机器上的项目", &single).map(|n| n.id.as_str()),
            Some("n_remote_1")
        );
        assert_eq!(
            match_target_remote_node("看看 dev-box 上的会话记录", &single).map(|n| n.id.as_str()),
            Some("n_remote_1")
        );
        assert_eq!(
            match_target_remote_node("今天写一份设计方案", &single),
            None
        );

        let multi = vec![
            node("n_remote_1", "dev-box"),
            node("n_remote_2", "build-box"),
        ];
        assert_eq!(match_target_remote_node("读那台机器上的项目", &multi), None);
        assert_eq!(
            match_target_remote_node("check build-box logs", &multi).map(|n| n.id.as_str()),
            Some("n_remote_2")
        );

        let short_id = vec![node("dev", "dev")];
        assert_eq!(match_target_remote_node("device settings", &short_id), None);
    }

    #[test]
    fn readonly_detection_handles_readonly_vs_mutating_tasks() {
        assert!(is_readonly_task(
            "读那台机器上的项目",
            "读那台机器上的项目和会话记录"
        ));
        assert!(is_readonly_task("inspect repo history", ""));
        assert!(!is_readonly_task(
            "修改那台机器上的构建脚本",
            "读取日志后修改脚本并提交"
        ));
        assert!(!is_readonly_task("fix build error", "read log and fix bug"));
    }

    #[test]
    fn diagnoses_distinct_remote_node_verdicts() {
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
        no_harness.unavailable_harnesses = vec!["codex (missing)".into()];
        assert_eq!(
            diagnose_remote_node(&no_harness),
            RemoteNodeVerdict::NoHarness
        );
    }

    #[test]
    fn coordinator_maintenance_matcher_separates_login_install_log_from_project_reads() {
        assert!(is_coordinator_node_maintenance(
            "帮我在 dev-box 上登录 codex"
        ));
        assert!(is_coordinator_node_maintenance("install codex on dev-box"));
        assert!(is_coordinator_node_maintenance("把那台机器的 cli 升级一下"));
        assert!(is_coordinator_node_maintenance(
            "查看 dev-box 的维护与自动记录"
        ));
        assert!(is_coordinator_node_maintenance(
            "check remote maintenance log"
        ));

        assert!(!is_coordinator_node_maintenance("读那台机器上的项目"));
        assert!(!is_coordinator_node_maintenance(
            "看看 dev-box 上的会话记录和仓库"
        ));
        assert!(!is_coordinator_node_maintenance(
            "read logs on dev-box repo"
        ));
    }
}
