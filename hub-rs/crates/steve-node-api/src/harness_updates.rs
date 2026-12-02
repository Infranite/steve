//! Optional, Node-owned component maintenance. No paths, packages, commands or credentials are
//! accepted from the Hub. A successful receipt means the requested versions were read back.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
pub use steve_types::devices::{
    ComponentInstallSource, ComponentUpdateReason, ComponentUpdateState, HarnessUpgradeBlockReason,
    UpgradeMethod,
};

use crate::{NodeId, Receipt, Timestamp};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessUpdateReport {
    pub node: NodeId,
    /// A single bounded registry check runs in the background. Poll without `fresh` to observe it.
    pub checking: bool,
    pub harnesses: Vec<HarnessUpdateInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessUpdateInfo {
    pub harness: String,
    pub name: String,
    pub components: Vec<HarnessComponentUpdate>,
    pub can_upgrade: bool,
    /// Whether all components with a known minimum version satisfy it (`None` when none applies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_met: Option<bool>,
    /// Active sessions currently running on this Node using this harness.
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<HarnessUpgradeBlockReason>,
    /// Last explicit maintenance receipt, including failure/unknown, from the Node's journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<Receipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessComponentUpdate {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub managed: bool,
    #[serde(default)]
    pub source: ComponentInstallSource,
    #[serde(default)]
    pub upgrade_method: UpgradeMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_command: Option<String>,
    #[serde(default)]
    pub can_upgrade: bool,
    pub state: ComponentUpdateState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
    /// Minimum version required by Steve or the harness's ACP adapter, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<String>,
    /// Whether `installed` satisfies `minimum` (`None` when no minimum is known or version is unreadable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_met: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ComponentUpdateReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpgradeHarness {
    pub harness: String,
    /// Component id → exact version from this Node's check; never npm package specifications.
    #[serde(default)]
    pub versions: BTreeMap<String, String>,
    /// Component ids whose verified official self-updater runs without a pre-checked registry version.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub self_update: Vec<String>,
}

/// Maximum semver token length accepted by [`parse_version`].
const MAX_VERSION_TOKEN_LEN: usize = 128;

/// Parse one semver token (`X.Y.Z[-(pre)][+(build)]`, optional leading `v`, optional trailing
/// punctuation such as `)`, `,`, `;`, `.`).
pub fn parse_version(raw: &str) -> Option<String> {
    let v = raw
        .trim()
        .split(',')
        .next()?
        .trim()
        .trim_start_matches(['v', 'V', '('])
        .trim_end_matches(|c: char| matches!(c, ')' | ',' | ';' | '.' | ':'));
    let core = v.split(['-', '+']).next()?;
    (v.len() < MAX_VERSION_TOKEN_LEN
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        && core.split('.').count() == 3
        && core
            .split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
    .then(|| v.to_string())
}

/// Extract the first semver token from free-form `--version` output (e.g. `2.1.326 (Claude Code)`).
pub fn parse_version_in_text(raw: &str) -> Option<String> {
    raw.split_whitespace().find_map(parse_version)
}

/// Semver comparison returning `true` iff `a` is strictly newer than `b`.
pub fn version_newer(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> (Vec<u64>, Option<&str>) {
        let no_build = v
            .trim()
            .trim_start_matches('v')
            .split('+')
            .next()
            .unwrap_or("");
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p)),
            Some((c, _)) => (c, None),
            None => (no_build, None),
        };
        (
            core.split('.').map(|n| n.parse().unwrap_or(0)).collect(),
            pre,
        )
    }
    fn cmp_pre(a: &str, b: &str) -> std::cmp::Ordering {
        let mut ai = a.split('.');
        let mut bi = b.split('.');
        loop {
            match (ai.next(), bi.next()) {
                (None, None) => return std::cmp::Ordering::Equal,
                (None, Some(_)) => return std::cmp::Ordering::Less,
                (Some(_), None) => return std::cmp::Ordering::Greater,
                (Some(x), Some(y)) => {
                    let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                        (Ok(nx), Ok(ny)) => nx.cmp(&ny),
                        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                        (Err(_), Err(_)) => x.cmp(y),
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
    let ((a, a_pre), (b, b_pre)) = (parts(a), parts(b));
    match a.cmp(&b) {
        std::cmp::Ordering::Equal => match (a_pre, b_pre) {
            (None, None) => false,
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (Some(ap), Some(bp)) => cmp_pre(ap, bp) == std::cmp::Ordering::Greater,
        },
        o => o == std::cmp::Ordering::Greater,
    }
}

/// Return the higher of two optional semver requirements.
pub fn max_version<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if version_newer(y, x) { y } else { x }),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Deterministic check of whether `installed` meets `minimum`.
/// Returns `None` when no minimum is specified or when `installed` cannot be parsed.
pub fn requirement_met(installed: Option<&str>, minimum: Option<&str>) -> Option<bool> {
    let min = minimum.and_then(parse_version)?;
    let inst = installed.and_then(parse_version_in_text)?;
    Some(!version_newer(&min, &inst))
}

/// Extract a required minimum semver version from an ACP adapter's version-too-old diagnostic
/// (e.g. `Update it to 2.1.328 or newer` or `>= 1.1.0 is required`).
/// Returns `None` for non-version errors such as auth failures, timeouts, or network errors.
pub fn parse_minimum_version_from_error(err: &str) -> Option<String> {
    const SIGNALS: &[&str] = &[
        "too old",
        "outdated",
        "minimum",
        "or newer",
        "or later",
        "is required",
        "requires >=",
        "upgrade to",
        "update to",
        "update it to",
    ];
    let lower = err.to_ascii_lowercase();
    if !SIGNALS.iter().any(|s| lower.contains(s)) {
        return None;
    }
    const PREFIXES: &[&str] = &[
        "update it to ",
        "update to ",
        "upgrade it to ",
        "upgrade to ",
        ">=",
        "at least ",
        "minimum version ",
        "minimum ",
        "requires ",
    ];
    for prefix in PREFIXES {
        let mut search = lower.as_str();
        let mut offset = 0usize;
        while let Some(pos) = search.find(prefix) {
            let start = offset + pos + prefix.len();
            let tail = err[start..].trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ':' | '=' | '(' | '[')
            });
            if let Some(tok) = tail.split_whitespace().next()
                && let Some(ver) = parse_version(tok)
            {
                return Some(ver);
            }
            let advance = pos + prefix.len();
            offset += advance;
            search = &search[advance..];
        }
    }
    for suffix in [" or newer", " or later"] {
        if let Some(pos) = lower.find(suffix)
            && let Some(tok) = err[..pos].split_whitespace().last()
            && let Some(ver) = parse_version(tok)
        {
            return Some(ver);
        }
    }
    None
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn parses_versions_and_compares_minimums() {
        assert_eq!(parse_version("v2.1.326"), Some("2.1.326".into()));
        assert_eq!(
            parse_version_in_text("2.1.326 (Claude Code)"),
            Some("2.1.326".into())
        );
        assert_eq!(
            parse_version_in_text("codex-cli 0.80.0"),
            Some("0.80.0".into())
        );
        assert_eq!(
            requirement_met(Some("2.1.326 (Claude Code)"), Some("2.1.328")),
            Some(false)
        );
        assert_eq!(
            requirement_met(Some("2.1.330 (Claude Code)"), Some("2.1.328")),
            Some(true)
        );
        assert_eq!(
            requirement_met(Some("2.1.328"), Some("2.1.328")),
            Some(true)
        );
        assert_eq!(requirement_met(None, Some("2.1.328")), None);
        assert_eq!(requirement_met(Some("2.1.328"), None), None);
        assert_eq!(max_version(Some("1.1.0"), Some("2.1.328")), Some("2.1.328"));
    }

    #[test]
    fn extracts_minimum_version_from_real_adapter_errors_only() {
        let real_err = "Internal error: The CLI at /opt/homebrew/bin/tool is too old: it cannot take a session's MCP servers and settings over stdin. Update it to 2.1.328 or newer, or unset the override.";
        assert_eq!(
            parse_minimum_version_from_error(real_err),
            Some("2.1.328".into())
        );
        let with_both = "CLI version 2.1.326 is too old; requires >= 2.1.328";
        assert_eq!(
            parse_minimum_version_from_error(with_both),
            Some("2.1.328".into())
        );
        let comp_err =
            "SDK >= 1.1.0 is required for MCP forwarding; upgrade the installed components";
        assert_eq!(
            parse_minimum_version_from_error(comp_err),
            Some("1.1.0".into())
        );
        assert_eq!(
            parse_minimum_version_from_error("adapter requires authentication"),
            None
        );
        assert_eq!(
            parse_minimum_version_from_error("HTTP 503 upstream 1.2.3 failed"),
            None
        );
    }
}
