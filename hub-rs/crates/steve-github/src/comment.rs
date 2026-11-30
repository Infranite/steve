//! Comments on PRs and issues.
//!
//! - Yours (`POST /github/comments`): posted directly, audited `github.comment`.
//! - An agent's (`steve_github_comment`): posted directly only while an open
//!   `grants(capability="github.comment", subject=bot, resource_type="repo", resource_id=<ghr>)`
//!   covers it; otherwise a `gh_comment` decision (`yes` / `no` / `grant_8h`) and END. The answer
//!   is handled like G3's: the handler records it (and the grant) in the answer's transaction and
//!   queues an effect; the effect posts after the commit and tells the session how it went.
//!
//! Every agent's body passes B1's outbound check (v1: every repo's readers count as external).

use steve_store::W;

use axum::routing::post;
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use steve_modules::contacts::mcp::McpCx;
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::outbound::{self, Audience, CheckCx, Verdict};
use steve_modules::vault::VaultResult;
use steve_modules::vault::mcp::ToolOut;
use steve_modules::vault::r#use::END;
use steve_modules::{ApiError, ApiResult, Body, Caller, Modules};
use steve_store::base::DecisionKind;
use steve_store::{Decision, NewDecision};

use crate::GitHub;
use crate::accept::Slot;
use crate::effects::{self, Fail, Ran};
use steve_store::github::RepoRow;

/// `subject_type` of “may this bot post this comment” (subject = the `ghp_…` or `ghi_…`).
pub const COMMENT: &str = "gh_comment";
pub const OPTIONS: [&str; 3] = ["yes", "no", "grant_8h"];
/// Hours of the grant `grant_8h` writes.
pub const GRANT_HOURS: i64 = 8;
/// Longest comment, in characters (GitHub allows 65536 bytes).
pub const BODY_MAX: usize = 20_000;
const HOUR_MS: i64 = 3_600_000;

/// What a comment goes on.
#[derive(Debug, Clone)]
pub struct Target {
    pub repo: RepoRow,
    /// `ghp_…` or `ghi_…`.
    pub subject: String,
    pub number: i64,
    pub is_pr: bool,
}

impl Target {
    /// `PR #12` / `Issue #7`.
    pub fn label(&self) -> String {
        let kind = if self.is_pr { "PR" } else { "Issue" };
        format!("{kind} #{}", self.number)
    }
}

/// The PR or issue `subject` (`ghp_…` / `ghi_…`) of workspace `ws`, with its repo.
pub fn target(
    c: &mut impl steve_store::Read,
    ws: &str,
    subject: &str,
) -> ApiResult<Option<Target>> {
    let (repo_id, number, is_pr) = if subject.starts_with("ghp_") {
        match steve_store::github::pr_get(c, subject)?.filter(|p| p.workspace_id == ws) {
            Some(p) => (p.repo_id, p.number, true),
            None => return Ok(None),
        }
    } else if subject.starts_with("ghi_") {
        match steve_store::github::issue_get(c, subject)?.filter(|i| i.workspace_id == ws) {
            Some(i) => (i.repo_id, i.number, false),
            None => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    Ok(
        steve_store::github::repo_get(c, &repo_id)?.map(|repo| Target {
            repo,
            subject: subject.into(),
            number,
            is_pr,
        }),
    )
}

/// The message to the session after a `no`, verbatim.
pub const DENIED: &str =
    "用户没有批准这条评论，没有发出。不要换个方式再发；需要的话用 steve_ask 问用户。";

/// The message to the session after the comment went out.
pub fn posted_message(t: &Target, url: &str, granted: bool) -> String {
    let mut s = format!("用户批准了这条评论，已发到 {}：{url}", t.label());
    if granted {
        s.push_str(&format!(
            "。接下来 {GRANT_HOURS} 小时内你在 {} 的评论不用再等批准",
            t.repo.full_name
        ));
    }
    s
}

impl GitHub {
    /// `POST /repos/{o}/{r}/issues/{n}/comments` (PRs are issues here); the comment's URL and id.
    pub(crate) async fn post_comment(
        &self,
        ws: &str,
        t: &Target,
        body: &str,
    ) -> Result<(String, i64), Fail> {
        let conn = self.comment_conn(ws, t, false)?;
        self.post_on(&conn, t, body).await
    }

    async fn post_on(
        &self,
        conn: &crate::api::GhConn,
        t: &Target,
        body: &str,
    ) -> Result<(String, i64), Fail> {
        let v = conn
            .post(
                &format!("/repos/{}/issues/{}/comments", t.repo.full_name, t.number),
                &json!({ "body": body }),
            )
            .await?;
        match comment_ref(&v) {
            // GitHub said yes without a comment id in it: it may be there
            (_, 0) => Err(Fail::unknown("GitHub 的回答里没有评论编号")),
            r => Ok(r),
        }
    }

    /// `effect`: for an approved write, a connection that waits is [`effects::Why::Wait`].
    fn comment_conn(&self, ws: &str, t: &Target, effect: bool) -> Result<crate::api::GhConn, Fail> {
        if !t.repo.enabled {
            return Err(Fail::definite("GitHub App 不再能访问这个仓库"));
        }
        if effect {
            return self.effect_conn(ws, &t.repo.connection_id);
        }
        self.conn_for_write(ws, &t.repo.connection_id)
            .map_err(|e| Fail::definite(e.to_string()))
    }

    /// The comment an earlier try posted: exactly `body`, not another effect's (two approvals of
    /// the same text are two comments), and the only such one. None found is no evidence (it may
    /// have been deleted), and neither are several: stuck, not posted again by itself.
    async fn posted_before(
        &self,
        conn: &crate::api::GhConn,
        t: &Target,
        body: &str,
    ) -> Result<(String, i64), Fail> {
        let all = conn
            .get_all_complete(
                &format!(
                    "/repos/{}/issues/{}/comments?per_page=100",
                    t.repo.full_name, t.number
                ),
                None,
            )
            .await?;
        let mut found = Vec::new();
        for c in all.iter().filter(|c| c["body"].as_str() == Some(body)) {
            let (url, id) = comment_ref(c);
            let claimed = self
                .store()
                .read(|db| steve_store::github::comment_claimed(db, id).map_err(ApiError::from))
                .map_err(|e| Fail::unknown(e.to_string()))?;
            if !claimed {
                found.push((url, id));
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(Fail::stuck(
                "GitHub 上没有找到这条评论：可能没发出，也可能被删掉了；不会自动重发",
            )),
            n => Err(Fail::stuck(format!(
                "GitHub 上有 {n} 条一样的评论，不知道哪条是这次发的"
            ))),
        }
    }

    /// `audit(github.comment)`: who, where, how it was allowed. Never the body.
    fn audit_comment(&self, ws: &str, actor: &str, t: &Target, detail: Value) {
        let mut d = json!({"repo": t.repo.full_name, "number": t.number, "pr": t.is_pr});
        if let (Some(m), Value::Object(extra)) = (d.as_object_mut(), detail) {
            m.extend(extra);
        }
        let r = self.store().write(|tx| {
            tx.audit(ws, actor, "github.comment", &t.subject, &d)?;
            if d["by"] == "me" {
                crate::events::emit(tx, ws, &t.subject);
            }
            Ok::<_, ApiError>(())
        });
        if let Err(e) = r {
            tracing::warn!(error = %e, "github comment not audited");
        }
    }

    /// `POST /github/comments {target, id, body}`: your own comment, posted now.
    pub async fn user_comment(
        &self,
        who: &Caller,
        kind: &str,
        id: &str,
        body: &str,
    ) -> VaultResult<Value> {
        let noun = if kind == "pr" { "PR" } else { "Issue" };
        let t = self
            .store()
            .read(|c| target(c, &who.ws, id))?
            .filter(|t| t.is_pr == (kind == "pr"))
            .ok_or_else(|| ApiError::not_found(noun))?;
        let (url, _) = self
            .post_comment(&who.ws, &t, body)
            .await
            .map_err(|e| ApiError::rule(not_posted(&e)))?;
        self.audit_comment(&who.ws, &who.me, &t, json!({"by": "me"}));
        Ok(json!({ "url": url }))
    }

    /// An agent's comment (`steve_github_comment`): posted now under a grant, otherwise asked.
    pub(crate) async fn agent_comment(
        &self,
        m: &Modules,
        cx: &McpCx,
        t: Target,
        body: &str,
    ) -> Result<ToolOut, String> {
        let ws = cx.ws.clone();
        let check = outbound::check(
            m,
            &CheckCx {
                ws: ws.clone(),
                actor: cx.bot_id.clone(),
                draft_model: None,
                audience_said: None,
                skip_model: false,
                internal_skip: false,
                ..Default::default()
            },
            &Audience {
                external: true,
                description: format!("GitHub 仓库 {} 的读者，外部", t.repo.full_name),
                ..Default::default()
            },
            &body,
            &[],
        )
        .await;
        let now = self.now();
        let (grant, bot_name, pat) = self
            .store()
            .read(|c| {
                let g = if cx.bot_id.is_empty() {
                    None
                } else {
                    steve_store::grants::comment_grant(c, &ws, &cx.bot_id, &t.repo.id, now)?
                };
                let name = steve_store::bots::bot_name(c, &cx.bot_id)?;
                let (adapter, account, _) =
                    steve_store::connections::connection_label(c, &t.repo.connection_id)?
                        .unwrap_or_default();
                let pat = (adapter == crate::adapters::github_pat::ID).then_some(account);
                Ok::<_, ApiError>((g, name, pat))
            })
            .map_err(|e| e.to_string())?;
        // a check whose model gave no answer (unchecked, with a span saying so) is not a pass: the
        // grant does not cover it; only no check installed at all (unchecked, nothing said) is as before
        let cleared = match check.verdict {
            Verdict::Pass => true,
            Verdict::Unchecked => check.spans.is_empty(),
            Verdict::Leak => false,
        };
        if let Some(g) = grant.filter(|_| cleared) {
            let (url, _) = self
                .post_comment(&ws, &t, &body)
                .await
                .map_err(|e| not_posted(&e))?;
            self.audit_comment(&ws, &cx.bot_id, &t, json!({"by": "bot", "grant": g}));
            return Ok(ToolOut {
                text: format!("Commented: {url}"),
                awaiting_approval: false,
            });
        }
        let bot = bot_name.unwrap_or_else(|| "Bot".into());
        let mut question = format!("{bot} 想在 {} 评论", t.label());
        // through a PAT the comment, and every one the 8-hour grant lets through, is yours on GitHub
        if let Some(login) = &pat {
            question.push_str(&crate::accept::pat_note(login));
        }
        if check.verdict == Verdict::Leak {
            question.push_str("（披露检查提示可能泄露内部信息）");
        } else if !cleared {
            question.push_str("（披露检查没跑完）");
        }
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(body.as_bytes()));
        let mut body_md = format!("- **发起方**：{bot}\n- **目标位置**：`{}`", t.label());
        if let Some(login) = &pat {
            body_md.push_str(&format!("\n- **发送身份**：通过 `{login}` 的 PAT 发布"));
        }
        if check.verdict == Verdict::Leak {
            body_md.push_str("\n- **风险提醒**：披露检查提示可能包含内部信息");
        } else if !cleared {
            body_md.push_str("\n- **风险提醒**：披露检查尚未完成");
        }
        body_md.push_str(&format!("\n\n{body}"));
        let mut sources = vec![steve_types::CardSource {
            kind: steve_types::CardSourceKind::PullRequest,
            label: t.label(),
            href: Some(format!("https://github.com/{}", t.repo.full_name)),
        }];
        if let Some(ref item_id) = cx.item_id {
            sources.push(steve_types::CardSource {
                kind: steve_types::CardSourceKind::Item,
                label: format!("事项 {item_id}"),
                href: Some(format!("#/items/{item_id}")),
            });
        }
        let mut terms = Vec::new();
        if pat.is_some() {
            terms.push(steve_types::CardTerm {
                term: "PAT".into(),
                plain: "个人访问令牌：代表你本人身份在 GitHub 公开操作的授权凭证".into(),
            });
        }
        let comment_card = steve_types::build_template_card(&steve_types::TemplateCardInput {
            title: format!(
                "发 GitHub 评论到 {}？",
                steve_types::clip_display_chars(&t.label(), 8)
            ),
            impact: "同意后，这条评论内容将公开发布在 GitHub 页面上".into(),
            body: body_md,
            sources,
            options: vec![
                steve_types::CardOption {
                    id: "yes".into(),
                    label: "批准发布评论".into(),
                    effect: "公开提交这条 GitHub 评论并通知执行器".into(),
                    recommended: false,
                },
                steve_types::CardOption {
                    id: "no".into(),
                    label: "不发评论".into(),
                    effect: "取消发布，不在 GitHub 上留下这条评论".into(),
                    recommended: false,
                },
            ],
            terms,
            allow_free_text: true,
            fallback_used: false,
        });
        let mut d = NewDecision {
            workspace_id: ws.clone(),
            kind: DecisionKind::Approve.code().into(),
            subject_type: COMMENT.into(),
            subject_id: t.subject.clone(),
            item_id: cx.item_id.clone(),
            session_id: cx.session_id.clone(),
            question,
            draft: Some(body.to_string()),
            options: Some(OPTIONS.map(String::from).to_vec()),
            requested_by: if cx.bot_id.is_empty() {
                "bot".into()
            } else {
                cx.bot_id.clone()
            },
            question_template: None,
            source: None,
            wait: None,
            card: Some(comment_card),
        };
        let session_ref = cx.session_id.as_deref().unwrap_or("");
        self.store()
            .write(|tx| {
                let settled = steve_store::decision_repo::settled_count(
                    tx,
                    &ws,
                    COMMENT,
                    &t.subject,
                    DecisionKind::Approve.code(),
                )?;
                d.source = Some(steve_store::DecisionSource::Revision {
                    revision: format!("comment:{session_ref}:{digest}:{settled}"),
                });
                steve_store::DecisionRows(tx)
                    .open(&d)
                    .map_err(ApiError::from)
            })
            .map_err(|e| e.to_string())?;
        Ok(ToolOut {
            text: format!("Approval requested. {END}"),
            awaiting_approval: true,
        })
    }

    /// After a `gh_comment` answer: post (yes, grant_8h) or not (no), and tell the session.
    /// `reconcile`: an earlier try may have posted it, so GitHub is asked first.
    pub(crate) async fn comment_answered(&self, d: &Decision, reconcile: bool) -> Ran {
        let ws = d.workspace_id.clone();
        let (item, session) = (d.item_id.as_deref(), d.session_id.as_deref());
        if d.result["choice"] == "no" {
            self.tell_session(&ws, item, session, DENIED).await;
            return Ran::Done(json!({}));
        }
        if d.requested_by == crate::automation::APPROVAL_ACTOR && d.result["choice"] != "yes" {
            return Ran::Failed("没有逐条批准这条分析评论".into());
        }
        let t = match self.store().read(|c| target(c, &ws, &d.subject_id)) {
            Ok(Some(t)) => t,
            _ => {
                let m = "评论没有发出：PR 或 Issue 不在了";
                self.tell_session(&ws, item, session, m).await;
                return Ran::Failed(m.into());
            }
        };
        let text = d.result["text"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&d.draft);
        let body = text;
        let granted = d.result.get("grant").is_some();
        let conn = match self.comment_conn(&ws, &t, true) {
            Ok(c) => c,
            Err(f) => {
                if let Some(r) = f.ran() {
                    return r;
                }
                self.tell_session(&ws, item, session, &not_posted(&f)).await;
                return Ran::Failed(f.message);
            }
        };
        let posted = if reconcile {
            self.posted_before(&conn, &t, &body).await
        } else {
            async {
                if d.requested_by == crate::automation::APPROVAL_ACTOR {
                    crate::automation::check_before_send(self, d, &conn, &t).await?;
                }
                self.effect_sending(&d.id)?;
                self.post_on(&conn, &t, &body).await
            }
            .await
        };
        match posted {
            Ok((url, id)) => {
                self.audit_comment(
                    &ws,
                    &d.requested_by,
                    &t,
                    json!({"by": "bot", "decision": d.id}),
                );
                self.tell_session(&ws, item, session, &posted_message(&t, &url, granted))
                    .await;
                Ran::Done(json!({ "comment": id, "url": url }))
            }
            Err(f) => match f.ran() {
                Some(r) => r,
                None => {
                    tracing::warn!(decision = %d.id, error = %f, "github comment not posted");
                    self.tell_session(&ws, item, session, &not_posted(&f)).await;
                    Ran::Failed(f.message)
                }
            },
        }
    }
}

/// `(html_url, id)` of a comment.
fn comment_ref(v: &Value) -> (String, i64) {
    (
        v["html_url"].as_str().unwrap_or_default().to_string(),
        v["id"].as_i64().unwrap_or_default(),
    )
}

/// What to say when a comment did not (certainly) go out.
fn not_posted(f: &Fail) -> String {
    if f.maybe() {
        format!("GitHub 没有回应，评论可能已经发出，先到 GitHub 上看一下再决定是否重发：{f}")
    } else {
        format!("评论没有发出：{f}")
    }
}

/// `gh_comment`: `yes` posts once, `grant_8h` also lets the bot comment in this repo for 8 hours,
/// `no` posts nothing.
pub(crate) struct CommentDecisions(pub(crate) Slot);

impl DecisionHandler for CommentDecisions {
    fn retain_on_completed_item_recovery(&self, d: &Decision) -> bool {
        d.kind == "approve" && d.requested_by == crate::automation::APPROVAL_ACTOR
    }

    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let gh = self.0.need()?;
        let t = target(tx, cx.ws, &d.subject_id)?.ok_or_else(|| ApiError::not_found("PR"))?;
        let mut out = choice_result(cx);
        if d.requested_by == crate::automation::APPROVAL_ACTOR {
            if !matches!(cx.choice, "yes" | "no") {
                return Err(ApiError::invalid("choice"));
            }
            if cx.choice == "yes" {
                crate::automation::check_approval(tx, d)?;
            }
            out.as_object_mut().expect("choice result").remove("text");
        }
        if cx.choice == "grant_8h" {
            let now = gh.now();
            let id = steve_store::uid("gr");
            steve_store::grants::insert_comment_grant(
                tx,
                &id,
                cx.ws,
                &d.requested_by,
                &t.repo.id,
                now + GRANT_HOURS * HOUR_MS,
                cx.actor,
                Some(&d.id),
                now,
            )?;
            steve_store::audit_repo::record(
                tx,
                cx.ws,
                cx.actor,
                "grant.add",
                &t.repo.id,
                &json!({"grant": id, "capability": steve_store::grants::COMMENT_CAP, "bot": d.requested_by,
                    "hours": GRANT_HOURS, "decision": d.id}),
            )?;
            out["grant"] = json!(id);
        }
        effects::queue(tx, &gh, cx.ws, &d.id, effects::COMMENT)?;
        Ok(out.into())
    }

    /// The comment may be out by now; there is nothing to take back.
    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!("github.decision.no_undo")))
    }
}

#[derive(serde::Deserialize)]
struct CommentBody {
    target: String,
    id: String,
    body: String,
}

/// `POST /github/comments`, relative to `/api`, behind the `Caller` layer.
pub fn routes(gh: GitHub) -> Router<Modules> {
    Router::new()
        .route("/github/comments", post(user_comment))
        .layer(Extension(gh))
}

async fn user_comment(
    Extension(gh): Extension<GitHub>,
    who: Caller,
    Body(b): Body<CommentBody>,
) -> VaultResult<Json<Value>> {
    let mut c = steve_modules::Check::new();
    c.one_of("target", &b.target, &["pr", "issue"]);
    c.len("id", &b.id, 1, 100);
    c.that(
        "body",
        !b.body.trim().is_empty() && b.body.chars().count() <= BODY_MAX,
    );
    c.done()?;
    Ok(Json(
        gh.user_comment(&who, &b.target, &b.id, &b.body).await?,
    ))
}
