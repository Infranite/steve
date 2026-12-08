//! Deterministic Node-channel operational classification for remote Nodes.
//! Remote machines always execute via the Steve Node channel (Bot sessions / Node operations),
//! never via SSH (tailcat SSH is only for initial remote Node installation).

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

#[cfg(test)]
mod tests {
    use super::*;
    use steve_node_api::ConfinementStatus;
    use steve_types::devices::NodeOfflineReason;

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
        no_harness.unavailable_harnesses = vec!["codex (not_installed)".into()];
        assert_eq!(
            diagnose_remote_node(&no_harness),
            RemoteNodeVerdict::NoHarness
        );
    }
}
