//! Durable, non-Git deliverables in an item's working directory. The Git worktree may be
//! removed after a merge; `<home>/workspaces/<item>/outputs` is not part of that cleanup.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use serde::Deserialize;

fn item_component(item: &str) -> io::Result<&str> {
    let mut parts = Path::new(item).components();
    if !item.is_empty()
        && item
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
    {
        Ok(item)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid item id",
        ))
    }
}

pub fn directory(home: &Path, item: &str) -> io::Result<PathBuf> {
    Ok(home
        .join("workspaces")
        .join(item_component(item)?)
        .join("outputs"))
}

#[derive(Deserialize)]
struct SummaryMarkers {
    starts_with: Vec<String>,
    contains: Vec<String>,
    prefixed_contains: Vec<[String; 2]>,
    report_goal_markers: Vec<String>,
}

static SUMMARY_MARKERS: LazyLock<SummaryMarkers> = LazyLock::new(|| {
    serde_json::from_str(include_str!("summary_reference_markers.json"))
        .expect("valid summary_reference_markers.json")
});

fn contains_ascii_word(lower_haystack: &str, word: &str) -> bool {
    let bytes = lower_haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower_haystack[start..].find(word) {
        let idx = start + pos;
        let end = idx + word.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Returns whether the item's goal asks for a report/analysis whose body belongs in `report.md`.
pub fn report_goal(goal: &str) -> bool {
    let lower = goal.to_ascii_lowercase();
    SUMMARY_MARKERS.report_goal_markers.iter().any(|marker| {
        if marker.is_ascii() {
            contains_ascii_word(&lower, marker)
        } else {
            goal.contains(marker.as_str())
        }
    })
}

/// Agents sometimes use the prose label of their delivery as a file location.
pub fn summary_reference(location: Option<&str>) -> bool {
    let Some(location) = location.map(str::trim) else {
        return false;
    };
    let markers = &*SUMMARY_MARKERS;
    markers.starts_with.iter().any(|p| location.starts_with(p))
        || markers.contains.iter().any(|p| location.contains(p))
        || markers
            .prefixed_contains
            .iter()
            .any(|[prefix, part]| location.starts_with(prefix) && location.contains(part))
}

/// Rejects paths inside dependency, build or embedded checkout trees that should never be copied into outputs/.
pub fn polluted_output_path(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".git" | "node_modules" | "target" | "review-source" | ".next" | "dist")
        )
    })
}
