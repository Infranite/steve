//! Deterministic capability-domain classification, real linked-data aggregation, and bounded
//! private-data footprint calculation for `GET /api/plugins`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use super::index::CapabilityDecl;

/// Canonical capability domain order shared across Connections and Plugins views.
pub const DOMAIN_ORDER: [&str; 7] = [
    "im",
    "calendar",
    "docs",
    "directory",
    "mail",
    "repo",
    "tasks",
];

/// Hard cap on filesystem entries visited while measuring one plugin's private data directories so
/// `GET /api/plugins` stays bounded even on deep caches.
const MAX_DATA_WALK_ENTRIES: usize = 4_096;

/// Aggregated linked-data summary for one capability domain (per-connection or plugin-wide).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkedSummary {
    pub domain: &'static str,
    pub count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<i64>,
    pub href: String,
}

/// Real store facts resolved for one caller connection backing a plugin instance.
#[derive(Debug, Clone, Default)]
pub struct ConnectionFacts {
    pub account_name: Option<String>,
    pub linked: Vec<LinkedSummary>,
}

/// Map a declared capability id (e.g. `im.receive`, `calendar.read`, `docs.read`) to its
/// canonical capability domain id.
pub fn domain_of_capability_id(id: &str) -> Option<&'static str> {
    let prefix = id.split('.').next().unwrap_or(id).to_ascii_lowercase();
    match prefix.as_str() {
        "im" | "channel" | "msg" | "chat" | "messaging" => Some("im"),
        "calendar" | "cal" => Some("calendar"),
        "docs" | "doc" | "wiki" | "drive" | "search" | "sheets" | "knowledge" => Some("docs"),
        "directory" | "contacts" | "org" => Some("directory"),
        "mail" | "email" | "imap" => Some("mail"),
        "repo" | "git" | "github" => Some("repo"),
        "tasks" | "task" | "meetings" | "minutes" | "approvals" | "approval" | "okr" => {
            Some("tasks")
        }
        _ => None,
    }
}

/// Derive a plugin's ordered capability domains from its declared capabilities plus any domains
/// with real linked data across the caller's connections.
pub fn domains_of_plugin(
    capabilities: &[CapabilityDecl],
    linked_totals: &[LinkedSummary],
) -> Vec<&'static str> {
    let mut found = BTreeSet::new();
    for cap in capabilities {
        if let Some(domain) = domain_of_capability_id(&cap.id) {
            found.insert(domain);
        }
    }
    for link in linked_totals {
        if link.count > 0 || link.errors.unwrap_or(0) > 0 {
            found.insert(link.domain);
        }
    }
    DOMAIN_ORDER
        .into_iter()
        .filter(|d| found.contains(d))
        .collect()
}

/// Collect real linked-data counts and account display names for a set of connection ids in one
/// read transaction.
pub fn collect_connection_facts(
    store: &steve_store::Store,
    ws: &str,
    conn_ids: &[&str],
) -> BTreeMap<String, ConnectionFacts> {
    if conn_ids.is_empty() {
        return BTreeMap::new();
    }
    let unique: BTreeSet<&str> = conn_ids.iter().copied().collect();
    let res: steve_store::Result<BTreeMap<String, ConnectionFacts>> = store.read(|r| {
        let mut out = BTreeMap::new();
        for cid in &unique {
            let mut facts = ConnectionFacts::default();

            if let Ok(Some(src)) = steve_store::connections::Connections::new(r).source(ws, cid)
                && let Ok(Some(acct)) = steve_store::Accounts(r).get(&src.account_id)
            {
                let label = if !acct.display_name.trim().is_empty() {
                    acct.display_name
                } else if !acct.handle_display.trim().is_empty() {
                    acct.handle_display
                } else {
                    acct.handle
                };
                if !label.trim().is_empty() {
                    facts.account_name = Some(label);
                }
            }

            let spaces =
                steve_store::channel_spaces::active_for_connection(r, ws, cid).unwrap_or(0);
            if spaces > 0 {
                facts.linked.push(LinkedSummary {
                    domain: "im",
                    count: spaces,
                    active: None,
                    errors: None,
                    href: format!("#/channels/acc/{cid}"),
                });
            }

            if let Ok(cals) = steve_store::calendar::CalendarRepo::new(r).of_connection(cid)
                && !cals.is_empty()
            {
                let count = cals.len() as i64;
                let active = cals.iter().filter(|c| c.enabled).count() as i64;
                let errors = cals
                    .iter()
                    .filter(|c| c.enabled && c.sync_state == "error")
                    .count() as i64;
                facts.linked.push(LinkedSummary {
                    domain: "calendar",
                    count,
                    active: Some(active),
                    errors: (errors > 0).then_some(errors),
                    href: "#/calendar".to_string(),
                });
            }

            if let Ok(repos) = steve_store::github::repos_of_connection(r, cid)
                && !repos.is_empty()
            {
                let count = repos.len() as i64;
                let active = repos.iter().filter(|repo| repo.enabled).count() as i64;
                facts.linked.push(LinkedSummary {
                    domain: "repo",
                    count,
                    active: Some(active),
                    errors: None,
                    href: "#/github".to_string(),
                });
            }

            if let Ok(folders) = steve_store::mail::folders(r, cid)
                && !folders.is_empty()
            {
                let unread = steve_store::mail::unread_of(r, cid).unwrap_or(0);
                facts.linked.push(LinkedSummary {
                    domain: "mail",
                    count: folders.len() as i64,
                    active: (unread > 0).then_some(unread),
                    errors: None,
                    href: "#/mail".to_string(),
                });
            }

            if let Ok(teams) = steve_store::Teams(r).chart(ws, cid)
                && !teams.is_empty()
            {
                facts.linked.push(LinkedSummary {
                    domain: "directory",
                    count: teams.len() as i64,
                    active: None,
                    errors: None,
                    href: "#/orgs".to_string(),
                });
            }

            out.insert((*cid).to_string(), facts);
        }
        Ok(out)
    });
    res.unwrap_or_default()
}

/// Aggregate per-connection linked summaries into plugin-wide domain totals in canonical order.
pub fn aggregate_linked_totals<'a>(
    per_conn: impl IntoIterator<Item = &'a [LinkedSummary]>,
) -> Vec<LinkedSummary> {
    struct Acc {
        count: i64,
        active: Option<i64>,
        errors: Option<i64>,
        href: String,
        sources: usize,
    }
    let mut by_domain: BTreeMap<&'static str, Acc> = BTreeMap::new();
    for list in per_conn {
        for item in list {
            if item.count <= 0 && item.errors.unwrap_or(0) <= 0 {
                continue;
            }
            let entry = by_domain.entry(item.domain).or_insert_with(|| Acc {
                count: 0,
                active: None,
                errors: None,
                href: item.href.clone(),
                sources: 0,
            });
            entry.count += item.count;
            entry.sources += 1;
            if let Some(a) = item.active {
                entry.active = Some(entry.active.unwrap_or(0) + a);
            }
            if let Some(e) = item.errors {
                entry.errors = Some(entry.errors.unwrap_or(0) + e);
            }
        }
    }
    DOMAIN_ORDER
        .into_iter()
        .filter_map(|domain| {
            let acc = by_domain.remove(domain)?;
            let href = if domain == "im" && acc.sources > 1 {
                "#/channels".to_string()
            } else {
                acc.href
            };
            Some(LinkedSummary {
                domain,
                count: acc.count,
                active: acc.active,
                errors: acc.errors,
                href,
            })
        })
        .collect()
}

/// Measure the total regular-file bytes across a set of plugin private data directories without
/// following symlinks, capped at [`MAX_DATA_WALK_ENTRIES`] entries.
pub fn measure_private_data_bytes(dirs: &[&Path]) -> u64 {
    let mut total: u64 = 0;
    let mut visited: usize = 0;
    let mut stack: Vec<std::path::PathBuf> = dirs
        .iter()
        .filter(|d| d.is_dir())
        .map(|d| d.to_path_buf())
        .collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if visited >= MAX_DATA_WALK_ENTRIES {
                return total;
            }
            visited += 1;
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                total = total.saturating_add(meta.len());
            } else if ft.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::index::CapabilityRisk;

    fn cap(id: &str) -> CapabilityDecl {
        CapabilityDecl {
            id: id.to_string(),
            risk: CapabilityRisk::Read,
            label: None,
        }
    }

    #[test]
    fn domains_of_plugin_maps_declared_caps_and_linked_domains_in_canonical_order() {
        let caps = vec![
            cap("tasks.read"),
            cap("docs.read"),
            cap("im.receive"),
            cap("im.send"),
            cap("unknown.custom"),
        ];
        let linked = vec![LinkedSummary {
            domain: "calendar",
            count: 5,
            active: Some(3),
            errors: None,
            href: "#/calendar".to_string(),
        }];
        assert_eq!(
            domains_of_plugin(&caps, &linked),
            vec!["im", "calendar", "docs", "tasks"]
        );
    }

    #[test]
    fn aggregate_linked_totals_merges_multi_connection_counts_and_hrefs() {
        let c1 = vec![
            LinkedSummary {
                domain: "im",
                count: 10,
                active: None,
                errors: None,
                href: "#/channels/acc/c1".to_string(),
            },
            LinkedSummary {
                domain: "calendar",
                count: 12,
                active: Some(4),
                errors: Some(1),
                href: "#/calendar".to_string(),
            },
        ];
        let c2 = vec![
            LinkedSummary {
                domain: "im",
                count: 5,
                active: None,
                errors: None,
                href: "#/channels/acc/c2".to_string(),
            },
            LinkedSummary {
                domain: "calendar",
                count: 7,
                active: Some(2),
                errors: None,
                href: "#/calendar".to_string(),
            },
        ];
        let totals = aggregate_linked_totals([c1.as_slice(), c2.as_slice()]);
        assert_eq!(
            totals,
            vec![
                LinkedSummary {
                    domain: "im",
                    count: 15,
                    active: None,
                    errors: None,
                    href: "#/channels".to_string(),
                },
                LinkedSummary {
                    domain: "calendar",
                    count: 19,
                    active: Some(6),
                    errors: Some(1),
                    href: "#/calendar".to_string(),
                },
            ]
        );
    }

    #[test]
    fn measure_private_data_bytes_counts_nested_files_and_skips_missing_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("nested")).unwrap();
        std::fs::write(data.join("cursor.json"), b"12345").unwrap();
        std::fs::write(data.join("nested").join("cache.bin"), b"abcdef").unwrap();
        let missing = dir.path().join("does-not-exist");
        assert_eq!(
            measure_private_data_bytes(&[data.as_path(), missing.as_path()]),
            11
        );
    }
}
