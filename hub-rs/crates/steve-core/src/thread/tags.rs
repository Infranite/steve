//! Conservative tag filtering and anti-bug-misclassification guards for chat-created items (#671).
//!
//! Avoids guessing tags when confidence is below [`MIN_TAG_CONFIDENCE`] and prevents non-defect
//! work (`is_defect_fix == Some(false)`) from being mislabeled as `bug` purely via typed fields.

use crate::repo::Tag;
use std::collections::HashMap;

/// Minimum tag confidence required before attaching an inferred category (`kind`) tag.
pub const MIN_TAG_CONFIDENCE: f64 = 0.8;

/// Filters proposed `tag_ids` conservatively using typed classification metadata:
/// - Drops inferred `kind` category tags whenever `tag_confidence < MIN_TAG_CONFIDENCE`.
/// - Strips `bug` when `is_defect_fix == Some(false)`.
pub fn guard_item_tags(
    tag_ids: Vec<String>,
    tags: &[Tag],
    tag_confidence: Option<f64>,
    is_defect_fix: Option<bool>,
) -> Vec<String> {
    if tag_ids.is_empty() {
        return tag_ids;
    }
    let kind_by_id: HashMap<&str, &str> = tags
        .iter()
        .filter(|t| t.cat == steve_store::kinds::KIND_CAT)
        .map(|t| (t.id.as_str(), t.name.as_str()))
        .collect();

    let low_confidence = tag_confidence.is_some_and(|c| c < MIN_TAG_CONFIDENCE);
    let block_bug = is_defect_fix == Some(false);

    let mut out = Vec::with_capacity(tag_ids.len());
    for id in tag_ids {
        if let Some(&kind_name) = kind_by_id.get(id.as_str()) {
            if low_confidence {
                metrics::counter!(
                    "steve_thread_tag_guards_total",
                    "action" => "stripped_low_confidence"
                )
                .increment(1);
                continue;
            }
            if kind_name == "bug" && block_bug {
                metrics::counter!(
                    "steve_thread_tag_guards_total",
                    "action" => "stripped_bug_on_design"
                )
                .increment(1);
                continue;
            }
        }
        out.push(id);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tags() -> Vec<Tag> {
        vec![
            Tag {
                id: "tag_bug".into(),
                workspace_id: "default".into(),
                name: "bug".into(),
                cat: "kind".into(),
                description: "fix".into(),
                created_by: "steve".into(),
                created: 0,
            },
            Tag {
                id: "tag_feat".into(),
                workspace_id: "default".into(),
                name: "feat".into(),
                cat: "kind".into(),
                description: "feature".into(),
                created_by: "steve".into(),
                created: 0,
            },
            Tag {
                id: "tag_web".into(),
                workspace_id: "default".into(),
                name: "web".into(),
                cat: "domain".into(),
                description: "frontend".into(),
                created_by: "steve".into(),
                created: 0,
            },
        ]
    }

    #[test]
    fn strips_bug_on_non_defect_or_low_confidence() {
        let tags = sample_tags();

        // Non-defect work (`is_defect_fix == Some(false)`) strips `bug` while preserving domain tags.
        assert_eq!(
            guard_item_tags(
                vec!["tag_bug".into(), "tag_web".into()],
                &tags,
                Some(0.95),
                Some(false),
            ),
            vec!["tag_web"]
        );

        // Low confidence strips inferred kind tags, including `feat`.
        assert_eq!(
            guard_item_tags(vec!["tag_feat".into()], &tags, Some(0.65), Some(false)),
            Vec::<String>::new()
        );

        // Real defect fix keeps `bug` when confidence >= MIN_TAG_CONFIDENCE.
        assert_eq!(
            guard_item_tags(vec!["tag_bug".into()], &tags, Some(0.92), Some(true)),
            vec!["tag_bug"]
        );
    }
}
