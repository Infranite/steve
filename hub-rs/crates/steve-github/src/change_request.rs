//! GitHub implementation of the platform-neutral [`steve_flow::change_request::ChangeRequestHost`]
//! plugin contract.

use async_trait::async_trait;
use serde_json::json;
use steve_flow::change_request::{
    BranchCiHealth, BranchComparison, ChangeRequestComment, ChangeRequestError, ChangeRequestHost,
    LinkedItemInfo, LiveChangeRequest, MAX_PRE_MERGE_FILE_BYTES, MergeOutcome, MergeRequest,
    PostedComment, RepoReviewConfig, UpdateBranchOutcome,
};
use steve_modules::vault::VaultError;
use steve_store::base::ObjRef;
use steve_store::base::links::{Links, NewLink};
use steve_store::change_requests::ChangeRequests;
use steve_store::github::{PrRow, RepoRow, pr_get, repo_get, upsert_pr};

use crate::GitHub;
use crate::api::{GhError, percent_encode};
use crate::link;
use crate::repos::Settings;

/// GitHub hosting adapter plugged into `steve-flow`'s `ChangeRequestHosts` registry.
#[derive(Clone)]
pub struct GitHubHost {
    gh: GitHub,
}

fn host_metric(op: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_github_cr_host_ops_total",
        "op" => op,
        "outcome" => outcome
    )
    .increment(1);
}

impl GitHubHost {
    pub fn new(gh: GitHub) -> Self {
        Self { gh }
    }

    fn load_repo(&self, ws: &str, repo_id: &str) -> Result<RepoRow, ChangeRequestError> {
        let ws = ws.to_string();
        let repo_id = repo_id.to_string();
        let repo = self
            .gh
            .store()
            .read::<_, steve_store::StoreError>(|r| {
                Ok(repo_get(r, &repo_id)?.filter(|row| row.workspace_id == ws))
            })
            .map_err(ChangeRequestError::from)?;
        repo.ok_or_else(|| ChangeRequestError::NotFound(format!("github repo {repo_id}")))
    }

    fn load_pr_and_repo(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<(RepoRow, PrRow), ChangeRequestError> {
        let ws = ws.to_string();
        let cr_id = cr_id.to_string();
        let loaded = self
            .gh
            .store()
            .read::<_, steve_store::StoreError>(|r| {
                let Some(pr) = pr_get(r, &cr_id)?.filter(|p| p.workspace_id == ws) else {
                    return Ok(None);
                };
                let Some(repo) = repo_get(r, &pr.repo_id)?.filter(|rp| rp.workspace_id == ws)
                else {
                    return Ok(None);
                };
                Ok(Some((repo, pr)))
            })
            .map_err(ChangeRequestError::from)?;
        loaded.ok_or_else(|| ChangeRequestError::NotFound(format!("github pr {cr_id}")))
    }

    fn resolve_non_review_item(
        &self,
        ws: &str,
        item_id: &str,
        link_source: Option<String>,
    ) -> Result<Option<LinkedItemInfo>, ChangeRequestError> {
        let ws_owned = ws.to_string();
        let item_owned = item_id.to_string();
        let is_review = self
            .gh
            .store()
            .read(|r| ChangeRequests(r).is_review_item(&ws_owned, &item_owned))
            .map_err(ChangeRequestError::from)?;
        if is_review {
            return Ok(None);
        }
        let Some(item) = self
            .gh
            .store()
            .items()
            .get(item_id)
            .map_err(ChangeRequestError::from)?
        else {
            return Ok(None);
        };
        if item.workspace_id != ws {
            return Ok(None);
        }
        let harness = match item.bot_id.as_deref() {
            Some(bot_id) => self
                .gh
                .store()
                .bots()
                .get(bot_id)
                .map_err(ChangeRequestError::from)?
                .map(|b| b.harness),
            None => None,
        };
        Ok(Some(LinkedItemInfo {
            item_id: item.id,
            bot_id: item.bot_id,
            harness,
            project_id: item.project_id,
            link_source,
        }))
    }
}

fn map_vault_err(err: VaultError) -> ChangeRequestError {
    match err {
        VaultError::StaleLogin => ChangeRequestError::Unauthorized(err.to_string()),
        VaultError::Api(api) if api.status() == 404 => {
            ChangeRequestError::NotFound(api.to_string())
        }
        VaultError::Api(api) if matches!(api.status(), 401 | 403) => {
            ChangeRequestError::Unauthorized(api.to_string())
        }
        VaultError::Api(api) => ChangeRequestError::Provider(api.to_string()),
        other => ChangeRequestError::Unauthorized(other.to_string()),
    }
}

fn map_gh_err(err: GhError) -> ChangeRequestError {
    match err {
        GhError::Unauthorized => ChangeRequestError::Unauthorized(err.to_string()),
        GhError::Status { status: 404, .. } => ChangeRequestError::NotFound(err.to_string()),
        GhError::Status {
            status: 405 | 409 | 422,
            ..
        } => ChangeRequestError::Conflict(err.to_string()),
        GhError::Status {
            status: 401 | 403, ..
        } => ChangeRequestError::Unauthorized(err.to_string()),
        other => ChangeRequestError::Provider(other.to_string()),
    }
}

#[async_trait]
impl ChangeRequestHost for GitHubHost {
    fn platform(&self) -> &'static str {
        "github"
    }

    async fn repo_config(
        &self,
        ws: &str,
        repo_id: &str,
    ) -> Result<RepoReviewConfig, ChangeRequestError> {
        let repo = self.load_repo(ws, repo_id)?;
        let s = Settings::of(&repo.settings);
        host_metric("repo_config", "ok");
        Ok(RepoReviewConfig {
            enabled: repo.enabled,
            auto_review_merge: s.auto_review_merge,
            required_checks: s.required_checks,
            reviewer_bot_id: s.reviewer_bot_id,
            project_id: repo.project_id,
            default_branch: repo.default_branch,
            allow_external_pr_review: s.allow_external_pr_review,
        })
    }

    async fn get_live_cr(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<LiveChangeRequest, ChangeRequestError> {
        let (repo, pr) = self.load_pr_and_repo(ws, cr_id)?;
        let conn = self
            .gh
            .conn(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let live = conn
            .get(&format!("/repos/{}/pulls/{}", repo.full_name, pr.number))
            .await
            .map_err(map_gh_err)?;

        let state = live["state"].as_str().unwrap_or(&pr.state).to_string();
        let merged = live["merged"].as_bool().unwrap_or(false) || live["merged_at"].is_string();
        let is_draft = live["draft"].as_bool().unwrap_or(pr.draft);
        let head_sha = live["head"]["sha"]
            .as_str()
            .unwrap_or(&pr.head_sha)
            .to_string();
        let head_branch = live["head"]["ref"]
            .as_str()
            .unwrap_or(&pr.head_ref)
            .to_string();
        let base_branch = live["base"]["ref"]
            .as_str()
            .unwrap_or(&pr.base_ref)
            .to_string();
        let default_branch = live["base"]["repo"]["default_branch"]
            .as_str()
            .unwrap_or(&repo.default_branch)
            .to_string();
        let title = live["title"].as_str().unwrap_or(&pr.title).to_string();
        let url = live["html_url"].as_str().unwrap_or(&pr.url).to_string();
        let base_repo_id = live["base"]["repo"]["id"].as_i64();
        let head_repo_id = live["head"]["repo"]["id"].as_i64();
        let is_fork = live["head"]["repo"].is_null()
            || base_repo_id.is_none()
            || head_repo_id != base_repo_id;
        let author_login = live["user"]["login"].as_str().map(str::to_string);
        let author_association =
            steve_flow::change_request::ChangeRequestAuthorAssociation::parse_github(
                live["author_association"].as_str(),
            );

        let s = Settings::of(&repo.settings);
        let required = crate::ci_triage::effective_required_checks(
            &repo.poll_state,
            &s.required_checks,
            &base_branch,
        );
        let (ci_state, _healthy, required_check_detail, _detail) = conn
            .commit_ci_health(&repo.full_name, &head_sha, &required)
            .await
            .map_err(map_gh_err)?;

        host_metric("get_live_cr", "ok");
        Ok(LiveChangeRequest {
            cr_id: pr.id,
            repo_id: repo.id,
            repo_name: repo.full_name,
            number: pr.number,
            title,
            url,
            state,
            merged,
            is_draft,
            head_sha,
            head_branch,
            base_branch,
            default_branch,
            ci_state,
            required_check_detail,
            project_id: repo.project_id,
            is_fork,
            author_login,
            author_association,
        })
    }

    async fn get_target_branch_ci(
        &self,
        ws: &str,
        repo_id: &str,
        branch: &str,
    ) -> Result<BranchCiHealth, ChangeRequestError> {
        let repo = self.load_repo(ws, repo_id)?;
        let conn = self
            .gh
            .conn(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let s = Settings::of(&repo.settings);
        let required = crate::ci_triage::effective_required_checks(
            &repo.poll_state,
            &s.required_checks,
            branch,
        );

        let branch_path: String = branch
            .split('/')
            .map(|seg| percent_encode(seg, false))
            .collect::<Vec<_>>()
            .join("/");
        let head_sha = match conn
            .get(&format!("/repos/{}/branches/{branch_path}", repo.full_name))
            .await
        {
            Ok(b) => b["commit"]["sha"].as_str().map(str::to_string),
            Err(GhError::Status { status: 404, .. }) => None,
            Err(e) => return Err(map_gh_err(e)),
        };

        let check_ref = head_sha.as_deref().unwrap_or(branch);
        let (state, healthy, _req_detail, detail) = conn
            .commit_ci_health(&repo.full_name, check_ref, &required)
            .await
            .map_err(map_gh_err)?;

        host_metric(
            "get_target_branch_ci",
            if healthy { "healthy" } else { "unhealthy" },
        );
        Ok(BranchCiHealth {
            branch: branch.to_string(),
            head_sha,
            healthy,
            state,
            detail,
        })
    }

    async fn compare_with_target(
        &self,
        ws: &str,
        repo_id: &str,
        base_branch: &str,
        head_sha: &str,
    ) -> Result<BranchComparison, ChangeRequestError> {
        let repo = self.load_repo(ws, repo_id)?;
        let conn = self
            .gh
            .conn(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let v = conn
            .compare(&repo.full_name, base_branch, head_sha)
            .await
            .map_err(map_gh_err)?;
        let behind_by = v["behind_by"].as_u64().unwrap_or(0);
        let ahead_by = v["ahead_by"].as_u64().unwrap_or(0);
        let changed_files = v["files"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|f| f["filename"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        host_metric("compare_with_target", "ok");
        Ok(BranchComparison {
            behind_by,
            ahead_by,
            changed_files,
        })
    }

    async fn read_repo_file(
        &self,
        ws: &str,
        repo_id: &str,
        git_ref: &str,
        path: &str,
    ) -> Result<Option<String>, ChangeRequestError> {
        let repo = self.load_repo(ws, repo_id)?;
        let conn = self
            .gh
            .conn(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let res = conn
            .get_content(&repo.full_name, path, git_ref, MAX_PRE_MERGE_FILE_BYTES)
            .await
            .map_err(map_gh_err);
        host_metric("read_repo_file", if res.is_ok() { "ok" } else { "err" });
        res
    }

    async fn list_comments(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<Vec<ChangeRequestComment>, ChangeRequestError> {
        let (repo, pr) = self.load_pr_and_repo(ws, cr_id)?;
        let conn = self
            .gh
            .conn(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let items = conn
            .list_issue_comments(&repo.full_name, pr.number)
            .await
            .map_err(map_gh_err)?;
        host_metric("list_comments", "ok");
        Ok(items
            .into_iter()
            .map(|v| ChangeRequestComment {
                id: v["id"]
                    .as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v["id"].as_str().map(str::to_string))
                    .unwrap_or_default(),
                author: v["user"]["login"].as_str().unwrap_or("unknown").to_string(),
                body: v["body"].as_str().unwrap_or_default().to_string(),
                created_at: v["created_at"].as_str().unwrap_or_default().to_string(),
            })
            .collect())
    }

    async fn post_comment(
        &self,
        ws: &str,
        cr_id: &str,
        body: &str,
    ) -> Result<PostedComment, ChangeRequestError> {
        let (repo, pr) = self.load_pr_and_repo(ws, cr_id)?;
        let conn = self
            .gh
            .conn_for_write(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let created = conn
            .post(
                &format!("/repos/{}/issues/{}/comments", repo.full_name, pr.number),
                &json!({ "body": body }),
            )
            .await
            .map_err(map_gh_err)?;
        let id = created["id"]
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| created["id"].as_str().map(str::to_string))
            .unwrap_or_default();
        let url = created["html_url"].as_str().unwrap_or(&pr.url).to_string();

        let ws_owned = ws.to_string();
        let repo_name = repo.full_name.clone();
        let cr_id_owned = pr.id.clone();
        let comment_id = id.clone();
        let _ = self.gh.store().write(|tx| {
            tx.audit(
                &ws_owned,
                "steve",
                "github.cr.comment",
                &repo_name,
                &json!({
                    "cr_id": cr_id_owned,
                    "number": pr.number,
                    "comment_id": comment_id,
                }),
            )
        });
        host_metric("post_comment", "ok");
        Ok(PostedComment { id, url })
    }

    async fn update_branch(
        &self,
        ws: &str,
        cr_id: &str,
        expected_head_sha: &str,
    ) -> Result<UpdateBranchOutcome, ChangeRequestError> {
        let (repo, pr) = self.load_pr_and_repo(ws, cr_id)?;
        let conn = self
            .gh
            .conn_for_write(ws, &repo.connection_id)
            .map_err(map_vault_err)?;
        let res = conn
            .update_branch(&repo.full_name, pr.number, expected_head_sha)
            .await
            .map_err(map_gh_err)?;
        let new_head_sha = res["head_sha"].as_str().map(str::to_string);
        let message = res["message"]
            .as_str()
            .unwrap_or("Updating pull request branch.")
            .to_string();

        let ws_owned = ws.to_string();
        let repo_name = repo.full_name.clone();
        let cr_id_owned = pr.id.clone();
        let expected_sha = expected_head_sha.to_string();
        let next_sha = new_head_sha.clone();
        let _ = self.gh.store().write(|tx| {
            tx.audit(
                &ws_owned,
                "steve",
                "github.cr.update_branch",
                &repo_name,
                &json!({
                    "cr_id": cr_id_owned,
                    "number": pr.number,
                    "expected_head_sha": expected_sha,
                    "new_head_sha": next_sha,
                }),
            )
        });

        host_metric("update_branch", "ok");
        Ok(UpdateBranchOutcome {
            updated: true,
            new_head_sha,
            message,
        })
    }

    async fn merge(
        &self,
        ws: &str,
        cr_id: &str,
        req: MergeRequest,
    ) -> Result<MergeOutcome, ChangeRequestError> {
        let (repo, mut pr) = self.load_pr_and_repo(ws, cr_id)?;
        let conn = self
            .gh
            .conn_for_write(ws, &repo.connection_id)
            .map_err(map_vault_err)?;

        let mut body = json!({
            "sha": req.expected_head_sha,
            "merge_method": req.method.as_str(),
        });
        if let Some(title) = req.commit_title.as_deref().filter(|s| !s.trim().is_empty()) {
            body["commit_title"] = json!(title);
        }
        if let Some(msg) = req
            .commit_message
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            body["commit_message"] = json!(msg);
        }

        let res = conn
            .put(
                &format!("/repos/{}/pulls/{}/merge", repo.full_name, pr.number),
                &body,
            )
            .await;

        let v = match res {
            Ok(v) => v,
            Err(GhError::Status {
                status: 405 | 409 | 422,
                message,
            }) => {
                host_metric("merge", "conflict");
                return Ok(MergeOutcome {
                    merged: false,
                    sha: None,
                    conflict: Some(message),
                });
            }
            Err(e) => return Err(map_gh_err(e)),
        };

        let merged = v["merged"].as_bool().unwrap_or(true);
        let sha = v["sha"].as_str().map(str::to_string);
        if !merged {
            host_metric("merge", "refused");
            return Ok(MergeOutcome {
                merged: false,
                sha,
                conflict: v["message"].as_str().map(str::to_string),
            });
        }

        let now = self.gh.now();
        let ws_owned = ws.to_string();
        let repo_name = repo.full_name.clone();
        let sha_clone = sha.clone();
        self.gh
            .store()
            .write(|tx| {
                pr.state = "merged".into();
                pr.merged_at = Some(pr.merged_at.unwrap_or(now));
                pr.updated = now;
                upsert_pr(tx, &pr)?;
                tx.audit(
                    &ws_owned,
                    "steve",
                    "github.cr.merge",
                    &repo_name,
                    &json!({
                        "cr_id": pr.id,
                        "number": pr.number,
                        "expected_head_sha": req.expected_head_sha,
                        "method": req.method.as_str(),
                        "merge_sha": sha_clone,
                    }),
                )
            })
            .map_err(ChangeRequestError::from)?;

        host_metric("merge", "merged");
        Ok(MergeOutcome {
            merged: true,
            sha,
            conflict: None,
        })
    }

    async fn find_linked_item(
        &self,
        ws: &str,
        cr_id: &str,
    ) -> Result<Option<LinkedItemInfo>, ChangeRequestError> {
        let ws_owned = ws.to_string();
        let cr_id_owned = cr_id.to_string();
        let (pr_item, link_source, link_items): (Option<String>, Option<String>, Vec<String>) =
            self.gh
                .store()
                .read::<_, steve_store::StoreError>(|r| {
                    let Some(pr) = pr_get(r, &cr_id_owned)?.filter(|p| p.workspace_id == ws_owned)
                    else {
                        return Ok((None, None, Vec::new()));
                    };
                    if !matches!(
                        pr.link_source.as_deref(),
                        None | Some("steve" | "rework" | "branch" | "manual")
                    ) {
                        return Ok((None, pr.link_source, Vec::new()));
                    }
                    let links = Links(r).to(
                        &ws_owned,
                        &ObjRef::new("gh_pr", &cr_id_owned),
                        Some("output"),
                    )?;
                    let ids = links.into_iter().map(|l| l.subject_id).collect();
                    Ok((pr.item_id, pr.link_source, ids))
                })
                .map_err(ChangeRequestError::from)?;

        if let Some(ref item_id) = pr_item
            && matches!(
                link_source.as_deref(),
                Some("steve" | "rework" | "branch" | "manual")
            )
            && let Some(info) = self.resolve_non_review_item(ws, item_id, link_source.clone())?
        {
            host_metric("find_linked_item", "found");
            return Ok(Some(info));
        }
        if link_source.is_none() {
            for item_id in link_items {
                if let Some(info) =
                    self.resolve_non_review_item(ws, &item_id, Some("steve".into()))?
                {
                    host_metric("find_linked_item", "found");
                    return Ok(Some(info));
                }
            }
        }
        host_metric("find_linked_item", "none");
        Ok(None)
    }

    async fn link_item(
        &self,
        ws: &str,
        cr_id: &str,
        item_id: &str,
        role: &str,
    ) -> Result<(), ChangeRequestError> {
        let (repo, mut pr) = self.load_pr_and_repo(ws, cr_id)?;
        let ws_owned = ws.to_string();
        let item_owned = item_id.to_string();
        let role_owned = role.to_string();
        let now = self.gh.now();
        self.gh
            .store()
            .write::<_, steve_modules::ApiError>(|tx| {
                if role_owned == "review" {
                    Links(tx).add(
                        &ws_owned,
                        &NewLink::new(
                            ObjRef::new("item", &item_owned),
                            "reviews",
                            ObjRef::new("gh_pr", &pr.id),
                            link::LINK_SOURCE,
                        ),
                    )?;
                } else {
                    pr.item_id = Some(item_owned.clone());
                    pr.link_source = Some(role_owned.clone());
                    pr.updated = now;
                    upsert_pr(tx, &pr)?;
                    link::attach(
                        tx,
                        &repo,
                        &pr,
                        &item_owned,
                        Some(&link::linked_line(&repo, &pr)),
                        now,
                    )?;
                }
                Ok(())
            })
            .map_err(|e| ChangeRequestError::Provider(e.to_string()))?;
        host_metric("link_item", "ok");
        Ok(())
    }
}
