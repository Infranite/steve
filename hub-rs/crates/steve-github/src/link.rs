//! PRs and items: which item a PR belongs to, and what linking writes.
//!
//! Order, for a new PR or one that is not linked yet:
//! 1. a PR Steve opened is that item's (`steve`), set by [`crate::accept`];
//! 2. `head_ref` is an item's `branch` and the item is in the repo's project (`branch`);
//! 3. the title or body names an existing item of the workspace, `\b<prefix>-\d+\b` (`ref`);
//! 4. you link it by hand (`manual`), which overrides the rest; unlinking by hand sticks too
//!    (`item_id = NULL`, `link_source = manual`), so the next sync does not link it again.
//!
//! One PR, one item; an item can have many PRs. Linking writes `links(item, output, gh_pr, ghp)`,
//! the `PR` artifact the first time, and `steve sys 关联了 PR #<n>（<repo>）` on the timeline.

use axum::extract::Path;
use axum::routing::post;
use axum::{Extension, Json, Router};
use regex::Regex;
use serde_json::{Value, json};
use steve_modules::vault::VaultResult;
use steve_modules::{ApiError, Body, Caller, Modules};
use steve_store::base::ObjRef;
use steve_store::base::links::{LinkKey, NewLink};

use crate::GitHub;
use crate::repos::pr_out;
use steve_store::github::PrRow;
use steve_store::github::RepoRow;

/// `links.source` of the links this module writes.
pub const LINK_SOURCE: &str = "github";
/// Link predicate connecting a follow-up CI item to the ended item and/or source pull request.
pub(crate) const FOLLOWS_PREDICATE: &str = "follows";

/// All pull requests accessible to `item_id`: directly linked (`gh_prs.item_id = item_id`) plus
/// any pull requests followed by this item via `links(item, "follows", gh_pr)`, open first then
/// newest.
pub(crate) fn prs_for_item(
    c: &mut impl steve_store::Read,
    ws: &str,
    item_id: &str,
) -> steve_store::Result<Vec<PrRow>> {
    let mut prs = steve_store::github::prs(c, ws, None, false, Some(item_id))?;
    let followed_ids = steve_store::base::links::Links(c).destinations(
        ws,
        &item_ref(item_id),
        FOLLOWS_PREDICATE,
        "gh_pr",
    )?;
    for pr_id in followed_ids {
        if prs.iter().any(|p| p.id == pr_id) {
            continue;
        }
        if let Some(pr) = steve_store::github::pr_get(c, &pr_id)?
            && pr.workspace_id == ws
        {
            prs.push(pr);
        }
    }
    prs.sort_by_key(|p| (p.state != "open", -p.updated));
    Ok(prs)
}

/// Whether `pr` belongs to `item_id` directly (`gh_prs.item_id`) or via a `follows` PR link.
pub(crate) fn item_has_pr(
    c: &mut impl steve_store::Read,
    ws: &str,
    item_id: &str,
    pr: &PrRow,
) -> steve_store::Result<bool> {
    if pr.workspace_id != ws {
        return Ok(false);
    }
    if pr.item_id.as_deref() == Some(item_id) {
        return Ok(true);
    }
    Ok(steve_store::base::links::Links(c)
        .get(
            ws,
            &LinkKey {
                subject: item_ref(item_id),
                predicate: FOLLOWS_PREDICATE.into(),
                object: pr_ref(pr),
            },
        )?
        .is_some())
}

/// The item an unlinked PR belongs to, by branch (same-repo non-fork only), else by a
/// reference in its title or body (`ref`).
pub fn match_item(
    c: &mut impl steve_store::Read,
    repo: &RepoRow,
    pr: &PrRow,
    is_fork: bool,
) -> steve_store::Result<Option<(String, &'static str)>> {
    if !is_fork
        && let Some(project) = &repo.project_id
        && !pr.head_ref.is_empty()
        && let Some(item) =
            steve_store::item_repo::item_for_branch(c, &repo.workspace_id, &pr.head_ref, project)?
    {
        return Ok(Some((item, "branch")));
    }
    let prefix = steve_store::settings::item_prefix(c, &repo.workspace_id)?;
    let Ok(re) = Regex::new(&format!(r"\b{}-(\d{{1,9}})\b", regex::escape(&prefix))) else {
        return Ok(None);
    };
    for text in [&pr.title, &pr.body_excerpt] {
        for cap in re.captures_iter(text) {
            let id = format!("{prefix}-{}", &cap[1]);
            if steve_store::item_repo::item_brief(c, &repo.workspace_id, &id)?.is_some() {
                return Ok(Some((id, "ref")));
            }
        }
    }
    Ok(None)
}

fn pr_ref(pr: &PrRow) -> ObjRef {
    ObjRef::new("gh_pr", &pr.id)
}

fn item_ref(item: &str) -> ObjRef {
    ObjRef::new("item", item)
}

/// What linking `pr` (already stored with its `item_id`) to `item` writes besides the row: the
/// `output` link, the artifact (once), the timeline line (`timeline`, unless `None`).
pub fn attach(
    tx: &mut steve_store::W<'_>,
    repo: &RepoRow,
    pr: &PrRow,
    item: &str,
    timeline: Option<&str>,
    now: i64,
) -> Result<(), ApiError> {
    let ws = &repo.workspace_id;
    steve_store::base::links::Links(tx).add(
        ws,
        &NewLink::new(item_ref(item), "output", pr_ref(pr), LINK_SOURCE),
    )?;
    steve_store::item_repo::add_artifact_once(
        tx,
        item,
        "PR",
        &format!("#{} {}", pr.number, pr.title),
        &pr.url,
        now,
    )?;
    if let Some(t) = timeline {
        steve_store::item_repo::add_timeline(tx, item, t, now)?;
    }
    tx.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Item {
            ws: ws.to_string().into(),
            id: {
                let value: String = item.into();
                steve_types::ItemId::from(value)
            },
        },
    ));
    Ok(())
}

/// The timeline line of a link made by matching or by hand.
pub fn linked_line(repo: &RepoRow, pr: &PrRow) -> String {
    format!("关联了 PR #{}（{}）", pr.number, repo.full_name)
}

/// Removes the `output` link of `pr` from `item` (the artifact stays, like on unlinking a repo).
fn detach(tx: &mut steve_store::W<'_>, ws: &str, pr: &PrRow, item: &str) -> Result<(), ApiError> {
    steve_store::base::links::Links(tx).remove(
        ws,
        &LinkKey {
            subject: item_ref(item),
            predicate: "output".into(),
            object: pr_ref(pr),
        },
    )?;
    tx.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Item {
            ws: ws.to_string().into(),
            id: {
                let value: String = item.into();
                steve_types::ItemId::from(value)
            },
        },
    ));
    Ok(())
}

impl GitHub {
    /// `POST /github/prs/:id/link {item_id: str|null}`: link by hand (`manual`), or unlink.
    pub fn link_pr(&self, who: &Caller, id: &str, item: Option<&str>) -> VaultResult<Value> {
        let ws = who.ws.clone();
        let now = self.now();
        let out = self.store().write(|tx| {
            let allowed =
                steve_store::approval::release_owner(tx, &ws, &who.me).map_err(ApiError::from)?;
            if !allowed {
                return Err(ApiError::forbidden(
                    "only hub admin/workspace owner can manually link or unlink PRs",
                )
                .into());
            }
            let mut pr = steve_store::github::pr_get(tx, id)
                .map_err(ApiError::from)?
                .filter(|p| p.workspace_id == ws)
                .ok_or_else(|| ApiError::not_found("PR"))?;
            let r = steve_store::github::repo_get(tx, &pr.repo_id)
                .map_err(ApiError::from)?
                .ok_or_else(|| ApiError::not_found("PR"))?;
            if let Some(i) = item
                && steve_store::item_repo::item_brief(tx, &ws, i)
                    .map_err(ApiError::from)?
                    .is_none()
            {
                return Err(ApiError::not_found("事项").into());
            }
            let before = pr.item_id.clone();
            if before.as_deref() != item
                && let Some(old) = &before
            {
                detach(tx, &ws, &pr, old)?;
            }
            pr.item_id = item.map(String::from);
            pr.link_source = Some("manual".into());
            pr.updated = pr.updated.max(now);
            steve_store::github::upsert_pr(tx, &pr).map_err(ApiError::from)?;
            if let Some(i) = item
                && before.as_deref() != Some(i)
            {
                attach(tx, &r, &pr, i, Some(&linked_line(&r, &pr)), now)?;
            }
            tx.audit(
                &ws,
                &who.me,
                "github.pr_link",
                &pr.id,
                &json!({"item": item, "before": before}),
            )
            .map_err(ApiError::from)?;
            crate::events::emit(tx, &ws, id);
            Ok::<_, steve_modules::vault::VaultError>(pr_out(tx, &r, &pr).map_err(ApiError::from)?)
        })?;
        Ok(out)
    }
}

#[derive(serde::Deserialize)]
struct LinkBody {
    item_id: Option<String>,
}

/// `POST /github/prs/{id}/link`, relative to `/api`, behind the `Caller` layer.
pub fn routes(gh: GitHub) -> Router<Modules> {
    Router::new()
        .route("/github/prs/{id}/link", post(link))
        .layer(Extension(gh))
}

async fn link(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Path(id): Path<String>,
    Body(b): Body<LinkBody>,
) -> VaultResult<Json<Value>> {
    let mut c = steve_modules::Check::new();
    c.opt_len("item_id", b.item_id.as_deref(), 1, 100);
    c.done()?;
    Ok(Json(gh.link_pr(&who, &id, b.item_id.as_deref())?))
}
