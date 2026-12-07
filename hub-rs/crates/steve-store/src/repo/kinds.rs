//! Item categories (ST-34): every task item carries exactly one of six fixed tags of category
//! [`KIND_CAT`] — bug, feat, doc, refactor, ops, chore — and any number of other tags,
//! including optional multi-select [`DELIVERY_CAT`] tags for the handover's nature.
//! They are ordinary `tags` rows, so everything that shows an item's tags shows its category and a
//! TS Hub still reads them. [`ensure`] seeds them per workspace; renaming, recategorising, deleting
//! or merging them is refused, and every write of an item's tags goes through [`checked`].

use rusqlite::{Connection, params};

use super::{Cached, must, one};
use crate::{Result, StoreConflict, StoreError, Tag, WriteConn as W, now, uid};

/// The tag category the six item categories live in, and only they.
pub const KIND_CAT: &str = "kind";

/// Optional, multi-select tags describing what an item hands over. They do not decide
/// whether a particular output belongs in Git or in the item's output directory.
pub const DELIVERY_CAT: &str = "delivery";
pub const DELIVERIES: [(&str, &str); 6] = [
    ("方案", "设计稿、原型或实施方案"),
    ("代码", "Git 管理的代码、配置或脚本"),
    ("报告", "调研、审计、测试或分析结论"),
    ("内容", "手册、图片、演示稿等成品内容"),
    ("数据", "表格、数据集或导出结果"),
    ("操作", "部署、升级或配置变更等实际操作"),
];

/// Actual outputs can add deliverable tags without changing the item's purpose category.
pub(crate) fn output_deliveries(
    kind: &str,
    title: &str,
    location: Option<&str>,
    role: Option<&str>,
) -> Vec<&'static str> {
    if role == Some("record") || crate::is_delivery_body_title(title) {
        return vec![];
    }
    let kind_buf = crate::canonical_output_kind(kind);
    let kind = kind_buf.as_ref();
    let loc = location.unwrap_or_default().trim().to_ascii_lowercase();
    let ext_in = |exts: &[&str]| exts.iter().any(|ext| loc.ends_with(ext));
    let mut labels = Vec::new();
    if matches!(kind, "design" | "plan") {
        labels.push("方案");
    }
    if matches!(kind, "commit" | "branch" | "pr")
        || ext_in(&[
            ".rs", ".ts", ".tsx", ".js", ".mjs", ".py", ".go", ".swift", ".sh", ".sql",
        ])
    {
        labels.push("代码");
    }
    if kind == "report" {
        labels.push("报告");
    }
    if matches!(kind, "document" | "file")
        || ext_in(&[
            ".md", ".pdf", ".docx", ".png", ".jpg", ".jpeg", ".webp", ".svg", ".mp4", ".pptx",
        ])
    {
        labels.push("内容");
    }
    if kind == "data" || ext_in(&[".csv", ".tsv", ".xlsx", ".parquet"]) {
        labels.push("数据");
    }
    if matches!(kind, "operation" | "deploy" | "release") {
        labels.push("操作");
    }
    labels
}

pub(crate) fn add_delivery_labels(
    c: &Connection,
    ws: &str,
    item: &str,
    labels: &[&str],
) -> Result<()> {
    for label in labels {
        c.prepare_cached("INSERT OR IGNORE INTO item_tags (item_id, tag_id) SELECT ?, id FROM tags WHERE workspace_id = ? AND cat = ? AND name = ?")?
            .execute(params![item, ws, DELIVERY_CAT, label])?;
    }
    Ok(())
}

/// The item categories with what each is for, including the router's guidance.
pub const KINDS: [(&str, &str); 6] = [
    ("bug", "Fixing errors, failures or unexpected behavior"),
    (
        "feat",
        "New capabilities, interactions or feature improvements",
    ),
    (
        "doc",
        "Writing and updating docs, proposals and explanations",
    ),
    (
        "refactor",
        "Code restructuring that doesn't change external behavior",
    ),
    (
        "ops",
        "Deployment, upgrades, operations and environment setup",
    ),
    (
        "chore",
        "Dependency upkeep, tool configuration and other chores",
    ),
];

pub fn is_kind(name: &str) -> bool {
    KINDS.iter().any(|(k, _)| *k == name)
}

/// Seeds the six categories in `ws` and returns them in [`KINDS`] order. Existing category
/// tags keep their ids and descriptions. A reserved name in another category is refused before
/// any seeding; an operator must explicitly rename that tag first. Delivery tags are seeded
/// only when the workspace is created, never by this recurring category check.
pub(crate) fn ensure(w: &W, ws: &str) -> Result<Vec<Tag>> {
    ensure_on(w.c, &mut |e| w.publish(e), ws)
}

pub(crate) fn ensure_on(
    c: &Connection,
    emit: &mut impl FnMut(steve_types::BusEvent),
    ws: &str,
) -> Result<Vec<Tag>> {
    let mut pending = Vec::with_capacity(KINDS.len());
    for (name, desc) in KINDS {
        let existing = one(
            c,
            "SELECT * FROM tags WHERE workspace_id = ? AND name = ?",
            [ws, name],
            Tag::from_row,
        )?;
        if let Some(tag) = existing.as_ref().filter(|tag| tag.cat != KIND_CAT) {
            return Err(StoreError::TypedConflict(StoreConflict::KindSeedConflict {
                id: format!("{:?}", tag.id),
                name: format!("{:?}", tag.name),
                cat: format!("{:?}", tag.cat),
            }));
        }
        pending.push((name, desc, existing));
    }
    let mut out = vec![];
    for (name, desc, existing) in pending {
        match existing {
            Some(tag) => out.push(tag),
            None => {
                let id = uid("tag");
                c.run(
                    "INSERT INTO tags (id, workspace_id, name, cat, description, created_by, created) VALUES (?, ?, ?, ?, ?, 'Steve', ?)",
                    params![id, ws, name, KIND_CAT, desc, now()],
                )?;
                emit(
                    steve_types::DomainEvent::from(steve_types::ConfigEvent::Tag {
                        ws: ws.into(),
                        id: id.clone().into(),
                    })
                    .into(),
                );
                out.push(must(one(
                    c,
                    "SELECT * FROM tags WHERE id = ?",
                    [&id],
                    Tag::from_row,
                )?)?);
            }
        }
    }
    Ok(out)
}

/// Initial optional delivery tags for a newly inserted workspace. Never call on an existing
/// workspace: deleting or renaming these editable tags must not make them reappear.
pub(crate) fn seed_deliveries(w: &W, ws: &str) -> Result<()> {
    // Preserve any existing names without recategorizing user tags.
    for (name, desc) in DELIVERIES {
        if w.c
            .prepare_cached("SELECT 1 FROM tags WHERE workspace_id = ? AND name = ?")?
            .exists([ws, name])?
        {
            continue;
        }
        let id = uid("tag");
        w.c.run(
            "INSERT INTO tags (id, workspace_id, name, cat, description, created_by, created) VALUES (?, ?, ?, ?, ?, 'Steve', ?)",
            params![id, ws, name, DELIVERY_CAT, desc, now()],
        )?;
        w.publish(steve_types::DomainEvent::from(
            steve_types::ConfigEvent::Tag {
                ws: ws.into(),
                id: id.into(),
            },
        ));
    }
    Ok(())
}

/// Whether `id` is one of the six reserved categories.
pub(crate) fn is_kind_tag(c: &Connection, id: &str) -> Result<bool> {
    Ok(one(
        c,
        "SELECT name FROM tags WHERE id = ? AND cat = ?",
        [id, KIND_CAT],
        |r| r.get::<_, String>(0),
    )?
    .is_some_and(|name| is_kind(&name)))
}

/// An item's tag ids made valid for `ws`: ids that are not tags of `ws` dropped, duplicates once, the
/// optional category first. Refused (`Conflict`, user-facing) when more than one is a category.
pub(crate) fn checked(c: &Connection, ws: &str, ids: &[String]) -> Result<Vec<String>> {
    let (mut kinds, mut rest): (Vec<(String, String)>, Vec<String>) = (vec![], vec![]);
    for id in ids {
        if kinds.iter().any(|(k, _)| k == id) || rest.contains(id) {
            continue;
        }
        let t = one(
            c,
            "SELECT * FROM tags WHERE id = ? AND workspace_id = ?",
            [id, ws],
            Tag::from_row,
        )?;
        match t {
            Some(t) if t.cat == KIND_CAT && is_kind(&t.name) => kinds.push((t.id, t.name)),
            Some(t) => rest.push(t.id),
            None => {}
        }
    }
    match kinds.len() {
        0 | 1 => Ok(kinds.into_iter().map(|(id, _)| id).chain(rest).collect()),
        _ => Err(StoreError::TypedConflict(StoreConflict::KindsSeveral {
            tags: kinds.into_iter().map(|(_, n)| n).collect(),
        })),
    }
}

/// `bug/feat/doc/refactor/ops/chore`
pub fn names() -> String {
    KINDS.map(|(k, _)| k).join("/")
}
