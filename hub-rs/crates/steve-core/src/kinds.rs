//! Item categories: a task item holds at most one optional category (`kind`).
//!
//! No category is guessed when none is named; an uncategorized item has zero category tags until
//! someone sets one.

use steve_store::kinds::KINDS;

use crate::Result;
use crate::repo::Db;

/// A new item's tags made whole: tags of other workspaces dropped, duplicates once, at most one
/// optional category (the first category given), put first.
pub(crate) fn settle(db: &Db, ws: &str, ids: &[String]) -> Result<Vec<String>> {
    let kinds = db.kinds(ws)?;
    let mut kind: Option<String> = None;
    let mut rest: Vec<String> = vec![];
    for id in ids {
        if kinds.iter().any(|k| &k.id == id) {
            kind.get_or_insert_with(|| id.clone());
        } else if !rest.contains(id) && db.tag(id)?.is_some_and(|t| t.workspace_id == ws) {
            rest.push(id.clone());
        }
    }
    Ok(kind.into_iter().chain(rest).collect())
}

/// The category lines for a prompt: `  bug: 修复错误…`.
pub fn prompt_lines() -> Vec<String> {
    KINDS.iter().map(|(k, d)| format!("  {k}: {d}")).collect()
}
