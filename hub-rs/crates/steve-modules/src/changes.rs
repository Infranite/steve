//! Conversational configuration for the module targets: drafts stored in `changesets` as an
//! ordered list of operations `{"op":"<module>.<verb>", …}`, applied in one transaction, undoable for 24
//! hours in reverse order. Modules register a [`DraftTarget`] per `target.kind` and a [`ChangeOp`] per
//! operation; this file owns the flow around them.
//!
//! Operations can refer to what an earlier one in the same changeset created: an op with `"as": "org"`
//! whose apply calls `cx.bind("org", id)` lets a later op write `"$org"` for that id (`org.create` then
//! `job.open`). Values are substituted before `apply`, and the resolved op is what `undo` sees.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// Boxed future returned by async pre-transaction hooks on [`DraftTarget`] and [`ChangeOp`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

use serde::Serialize;
use serde_json::{Map, Value, json};
use steve_store::base::changesets::{ChangeSets, Changeset, NewChangeset};
use steve_store::base::{Change, Viewer};
use steve_store::now;

use crate::{ApiError, ApiResult, Caller, Modules};

/// Model timeout for drafts (smart tier, 90 s like changes.ts).
pub const DRAFT_TIMEOUT: Duration = Duration::from_secs(90);

/// The TS messages, verbatim.
pub const STALE: &str = "这份草稿已经失效，请重新说一次";
pub const NOT_UNDOABLE: &str = "这次改动已经不能撤销了";

/// [`STALE`] in the request's language, for an API answer.
pub fn stale() -> String {
    steve_i18n::t!("modules.changes.stale")
}

/// [`NOT_UNDOABLE`] in the request's language, for an API answer.
pub fn not_undoable() -> String {
    steve_i18n::t!("modules.changes.not_undoable")
}

/// Preview-card formatter: empty -> localized `(empty)` / `（空）`, longer than 40 UTF-16 units -> cut with `…`.
pub fn show(v: &str) -> String {
    if v.is_empty() {
        return steve_i18n::t!("modules.changes.empty");
    }
    // JS counts UTF-16 units; for the CJK and Latin text shown here that is the char count.
    if v.encode_utf16().count() > 40 {
        let mut out = String::new();
        let mut n = 0;
        for ch in v.chars() {
            n += ch.len_utf16();
            if n > 40 {
                break;
            }
            out.push(ch);
        }
        out.push('…');
        return out;
    }
    v.into()
}

/// A field the model may change (`FieldSpec`): `type` is `text | enum | list | ref`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldSpec {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    /// Shown in Chinese, as the user sees it.
    pub current: Value,
}

impl FieldSpec {
    pub fn new(key: &str, label: &str, ty: &str, current: Value) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            ty: ty.into(),
            values: None,
            current,
        }
    }
    pub fn values(mut self, v: &[&str]) -> Self {
        self.values = Some(v.iter().map(|s| s.to_string()).collect());
        self
    }
}

/// An operation the model may emit for this target: name and a one-line parameter description.
#[derive(Debug, Clone, PartialEq)]
pub struct OpSpec {
    pub op: String,
    pub params: String,
}

impl OpSpec {
    pub fn new(op: &str, params: &str) -> Self {
        Self {
            op: op.into(),
            params: params.into(),
        }
    }
}

/// What a target gives the draft flow, after its ownership check.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub target_id: Option<String>,
    /// The target's `revision` now; apply refuses (409) if it changed.
    pub revision: Option<i64>,
    /// Card title (“Sarah Chen 的资料”) and link (`#/contacts/ct_…`).
    pub title: String,
    pub href: String,
    /// How the prompt names the target (`the contact "Sarah Chen"`).
    pub subject: String,
    pub fields: Vec<FieldSpec>,
    pub ops: Vec<OpSpec>,
    /// The key of the free-text field unplaceable content is appended to (“（追加）”).
    pub free_text: Option<String>,
    /// Anything else the target wants back in `plan` (names → ids, …).
    pub context: Value,
}

/// The checked result of a draft: operations to store and the preview lines.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    pub ops: Vec<Value>,
    pub changes: Vec<Change>,
}

/// One `global` candidate for `pickTarget`: `code` like `contact:ct_…` or `team:new`, label after the dash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub code: String,
    pub label: String,
}

impl Candidate {
    /// The option line changes.ts shows the router: `<code> — <label>`.
    pub fn line(&self) -> String {
        format!("{} — {}", self.code, self.label)
    }
}

/// A `target.kind` of `POST /api/config/draft`, implemented by the module that owns the object.
pub trait DraftTarget: Send + Sync {
    /// Loads the target (`id` from the request; `None` for creating targets like `team:new`), checks
    /// ownership (404), and describes its fields and operations.
    fn prepare(
        &self,
        _store: &steve_store::Store,
        c: &mut steve_store::R<'_>,
        viewer: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared>;

    /// Async pre-planning hook executed *before* opening the SQLite read transaction for
    /// [`Self::plan_with_context`]. Targets that perform external I/O or Node RPCs override this so
    /// network waits never run inside `store.read` or block an async worker.
    fn pre_plan<'a>(
        &'a self,
        _prepared: &'a Prepared,
        _raw: &'a [Value],
    ) -> BoxFuture<'a, ApiResult<Value>> {
        Box::pin(async { Ok(Value::Null) })
    }

    /// Turns the model's raw operations into checked ones with preview lines, using any
    /// pre-transaction context collected by [`Self::pre_plan`]. Defaults to [`Self::plan`].
    fn plan_with_context(
        &self,
        store: &steve_store::Store,
        c: &mut steve_store::R<'_>,
        viewer: &Viewer,
        prepared: &Prepared,
        raw: Vec<Value>,
        _pre: Value,
    ) -> ApiResult<Plan> {
        self.plan(store, c, viewer, prepared, raw)
    }

    /// Turns the model's raw operations into checked ones with preview lines. Names resolve to ids only by
    /// exact name or alias; anything unrecognized becomes a “（没认出：X）” line, never a guess.
    fn plan(
        &self,
        _store: &steve_store::Store,
        c: &mut steve_store::R<'_>,
        viewer: &Viewer,
        prepared: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan>;

    /// The target's current revision in the write applying the draft; `None` if it is gone.
    fn revision(
        &self,
        _store: &steve_store::Store,
        c: &mut steve_store::W<'_>,
        ws: &str,
        id: &str,
    ) -> ApiResult<Option<i64>>;

    /// `global` candidates for `pickTarget`.
    fn candidates(
        &self,
        _store: &steve_store::Store,
        c: &mut steve_store::R<'_>,
        viewer: &Viewer,
    ) -> ApiResult<Vec<Candidate>> {
        let _ = (c, viewer);
        Ok(Vec::new())
    }
}

/// Context of one operation run.
pub struct OpCx<'a> {
    pub ws: &'a str,
    pub actor: &'a str,
    pub changeset_id: &'a str,
    vars: &'a RefCell<BTreeMap<String, Value>>,
    kept: &'a RefCell<Vec<String>>,
    extra: &'a RefCell<Map<String, Value>>,
    prepared: &'a RefCell<Value>,
    post_commit: &'a RefCell<Vec<PostCommitHook>>,
}

impl OpCx<'_> {
    /// Makes `"$name"` in later operations of this changeset stand for `value`.
    pub fn bind(&self, name: &str, value: Value) {
        self.vars.borrow_mut().insert(name.into(), value);
    }

    /// An undo left the field `label` as it is: it was changed again since this changeset wrote it.
    pub fn keep(&self, label: String) {
        self.kept.borrow_mut().push(label);
    }

    /// Adds an extra top-level field to the `apply` response JSON (e.g. `bot` for a newly created bot).
    pub fn set_result(&self, key: &str, value: Value) {
        self.extra.borrow_mut().insert(key.into(), value);
    }

    /// The pre-transaction payload returned by [`ChangeOp::prepare`] for the current operation.
    pub fn prepared(&self) -> Value {
        self.prepared.borrow().clone()
    }

    /// Schedules `hook` to run once strictly after the enclosing changeset write transaction
    /// commits; dropped without running if the transaction rolls back or returns stale.
    pub fn after_commit(&self, hook: impl FnOnce() + 'static) {
        self.post_commit.borrow_mut().push(Box::new(hook));
    }
}

/// The fields of `before` an undo may put back: those whose value `now` is still what the apply
/// wrote (`written`); the others are reported to `cx` by `label`.
pub fn still_ours(
    cx: &OpCx,
    before: &Map<String, Value>,
    written: &Map<String, Value>,
    now: &Map<String, Value>,
    label: impl Fn(&str) -> String,
) -> Map<String, Value> {
    let mut back = Map::new();
    for (k, v) in before {
        match written.get(k) {
            Some(w) if now.get(k).unwrap_or(&Value::Null) != w => cx.keep(label(k)),
            _ => {
                back.insert(k.clone(), v.clone());
            }
        }
    }
    back
}

/// One operation kind (`party.patch`, `org.create`, …).
pub trait ChangeOp: Send + Sync {
    /// Performs external I/O or RPC validation *before* opening the SQLite write transaction.
    /// The returned value is exposed to [`Self::validate`] and [`Self::apply`] via [`OpCx::prepared`].
    fn prepare(&self, op: &Value) -> ApiResult<Value> {
        let _ = op;
        Ok(Value::Null)
    }
    /// Native async counterpart to [`Self::prepare`], run by [`apply_async`] *before* opening the
    /// SQLite write transaction so external I/O / Node RPCs never block a Tokio worker or tie up a
    /// blocking pool thread. Defaults to calling [`Self::prepare`].
    fn prepare_async<'a>(&'a self, op: &'a Value) -> BoxFuture<'a, ApiResult<Value>> {
        Box::pin(async move { self.prepare(op) })
    }
    /// Checks the parameters against the data as it is now (references still exist and are visible).
    fn validate(&self, c: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<()> {
        let _ = (c, cx, op);
        Ok(())
    }
    /// Applies it and returns what `undo` needs to put things back (`before`).
    fn apply(&self, tx: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value>;
    /// Puts back `before`. Runs in reverse order of apply, in one transaction.
    fn undo(
        &self,
        tx: &mut steve_store::W<'_>,
        cx: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()>;
}

/// Creator values that do not identify a user account: the empty creator of a draft stored without an
/// actor, and Steve's own system identities. Such drafts fail closed and require a workspace owner to drop.
const UNATTRIBUTED_CREATORS: &[&str] = &["", "steve", "Steve"];

/// The response of `POST /api/config/draft`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Proposal {
    pub id: String,
    pub title: String,
    pub target: Value,
    pub href: String,
    pub changes: Vec<Change>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<Map<String, Value>>,
}

impl Proposal {
    fn of(cs: &Changeset) -> Self {
        let mut target = Map::new();
        target.insert("kind".into(), json!(cs.target_type));
        if let Some(id) = &cs.target_id {
            target.insert("id".into(), json!(id));
        }
        Self {
            id: cs.id.clone(),
            title: cs.title.clone(),
            target: Value::Object(target),
            href: cs.href.clone(),
            changes: cs.changes.clone(),
            created_by: (!cs.created_by.is_empty()).then(|| cs.created_by.clone()),
            patch: None,
        }
    }

    /// Attaches the drafted field patch (used by bot prompt/rules editor drafts).
    pub fn with_patch(mut self, patch: Map<String, Value>) -> Self {
        self.patch = Some(patch);
        self
    }
}

/// Where a draft came from and why (stored on the changeset).
#[derive(Debug, Clone)]
pub struct Origin {
    /// `me` | `steve` | `plugin:<id>` | `signal`
    pub origin: String,
    pub basis: String,
}

impl Default for Origin {
    fn default() -> Self {
        Self {
            origin: "me".into(),
            basis: String::new(),
        }
    }
}

/// The prompt for a target: fields, operations, the rules (exact names only, append free text).
pub fn prompt(p: &Prepared, request: &str) -> String {
    let mut lines = vec![
        format!(
            "You configure {} in Steve, a personal assistant app. Turn the user's request into operations. Change only what the request asks for.",
            p.subject
        ),
        "Fields (key · label · type · allowed values · current value):".to_string(),
    ];
    for f in &p.fields {
        let vals = f
            .values
            .as_ref()
            .map(|v| format!(" · {}", v.join("|")))
            .unwrap_or_default();
        lines.push(format!(
            "  {} · {} · {}{} · {}",
            f.key, f.label, f.ty, vals, f.current
        ));
    }
    lines.push("Operations (op · parameters):".into());
    lines.push(
        "  set · {\"key\": <field key>, \"value\": <new value; for list fields the full new list>}"
            .into(),
    );
    for o in &p.ops {
        lines.push(format!("  {} · {}", o.op, o.params));
    }
    lines.push("Refer to people, teams and organizations by the exact name the user used; never guess who is meant.".into());
    if let Some(k) = &p.free_text {
        lines.push(format!("Anything that fits no field or operation: append it to \"{k}\" (op set, the full new text)."));
    }
    lines.push("Never put passwords, tokens or other secret values into operations.".into());
    lines.push(format!(
        "Request: {}",
        serde_json::to_string(request).unwrap_or_default()
    ));
    lines.push("Reply with ONLY JSON: {\"ops\":[{\"op\":\"\", ...}]}".into());
    lines.join("\n")
}

/// `POST /api/config/draft` for a module target: prepare → model → plan → stored draft. A model reply
/// without usable JSON gives a draft with `changes: []`, like the old drafts.
pub async fn draft(
    m: &Modules,
    caller: &Caller,
    kind: &str,
    id: Option<&str>,
    request: &str,
    origin: Origin,
) -> ApiResult<Proposal> {
    if !m.registry.targets.contains_key(kind) {
        return Err(ApiError::invalid("target.kind"));
    }
    let (kind_s, id_s, caller_c) = (kind.to_string(), id.map(String::from), caller.clone());
    let (viewer, prepared) = m
        .blocking(move |m| {
            let viewer = m.viewer(&caller_c)?;
            let t = &m.registry.targets[&kind_s];
            let p = m.store.read::<_, steve_store::StoreError>(|c| {
                Ok(t.prepare(&m.store, c, &viewer, id_s.as_deref()))
            })??;
            Ok((viewer, p))
        })
        .await?;
    let reply = crate::gateway::tagged(
        "draft",
        &caller.ws,
        m.gateway.smart(&prompt(&prepared, request), DRAFT_TIMEOUT),
    )
    .await
    .map_err(|e| ApiError::Internal(format!("draft model call: {e}")))?;
    let raw = steve_runtime::json::first_json_opt(&reply)
        .and_then(|v| v.get("ops").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let pre = {
        let t = &m.registry.targets[kind];
        t.pre_plan(&prepared, &raw).await?
    };
    let (kind_s, request, caller_c) = (kind.to_string(), request.to_string(), caller.clone());
    m.blocking(move |m| {
        let t = &m.registry.targets[&kind_s];
        let plan = m.store.read::<_, steve_store::StoreError>(|c| {
            Ok(t.plan_with_context(&m.store, c, &viewer, &prepared, raw.clone(), pre.clone()))
        })??;
        for op in &plan.ops {
            let name = op.get("op").and_then(Value::as_str).unwrap_or("");
            if !m.registry.ops.contains_key(name) {
                return Err(ApiError::Internal(format!(
                    "target {kind_s} planned unknown op {name}"
                )));
            }
        }
        let cs = m.store.write(|tx| {
            ChangeSets(tx).create(
                &caller_c.ws,
                &NewChangeset {
                    target_type: kind_s.clone(),
                    target_id: prepared.target_id.clone(),
                    target_revision: prepared.revision,
                    title: prepared.title.clone(),
                    href: prepared.href.clone(),
                    changes: plan.changes,
                    ops: plan.ops,
                    origin: origin.origin,
                    request,
                    basis: origin.basis,
                    created_by: caller_c.me.clone(),
                },
            )
        })?;
        Ok(Proposal::of(&cs))
    })
    .await
}

/// Stores an already planned changeset (one-click corrections, signal suggestions, core drafts)
/// and returns it as a draft; the caller may [`apply`] it right away.
pub fn store_plan(
    m: &Modules,
    caller: &Caller,
    kind: &str,
    prepared: &Prepared,
    plan: Plan,
    origin: Origin,
) -> ApiResult<Proposal> {
    store_plan_with_request(m, caller, kind, prepared, plan, origin, "")
}

/// [`store_plan`] recording the user's original request text on the stored changeset.
pub fn store_plan_with_request(
    m: &Modules,
    caller: &Caller,
    kind: &str,
    prepared: &Prepared,
    plan: Plan,
    origin: Origin,
    request: &str,
) -> ApiResult<Proposal> {
    let cs = m.store.write(|tx| {
        ChangeSets(tx).create(
            &caller.ws,
            &NewChangeset {
                target_type: kind.into(),
                target_id: prepared.target_id.clone(),
                target_revision: prepared.revision,
                title: prepared.title.clone(),
                href: prepared.href.clone(),
                changes: plan.changes,
                ops: plan.ops,
                origin: origin.origin,
                request: request.into(),
                basis: origin.basis,
                created_by: caller.me.clone(),
            },
        )
    })?;
    Ok(Proposal::of(&cs))
}

/// Replaces `"$name"` strings anywhere in `v` with bound values.
fn substitute(v: &Value, vars: &BTreeMap<String, Value>) -> Value {
    match v {
        Value::String(s) if s.starts_with('$') => {
            vars.get(&s[1..]).cloned().unwrap_or_else(|| v.clone())
        }
        Value::Array(xs) => Value::Array(xs.iter().map(|x| substitute(x, vars)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute(x, vars)))
                .collect(),
        ),
        _ => v.clone(),
    }
}

fn op_of<'a>(m: &'a Modules, op: &Value) -> ApiResult<&'a dyn ChangeOp> {
    let name = op.get("op").and_then(Value::as_str).unwrap_or("");
    m.registry
        .ops
        .get(name)
        .map(|b| b.as_ref())
        .ok_or_else(|| ApiError::Internal(format!("unknown change op {name}")))
}

type PostCommitHook = Box<dyn FnOnce() + 'static>;

enum Outcome {
    Applied(Map<String, Value>, Vec<PostCommitHook>),
    Stale,
}

/// Native async counterpart to [`apply`] for HTTP handlers and async tasks: reads the changeset
/// in a short blocking section, awaits each [`ChangeOp::prepare_async`] off any SQLite lock or
/// blocking thread, and commits the write transaction in a short blocking section.
pub async fn apply_async(m: &Modules, caller: &Caller, id: &str) -> ApiResult<Value> {
    let (id_s, caller_c) = (id.to_string(), caller.clone());
    let ops = m
        .blocking(move |m| {
            let cs = m
                .store
                .read(|c| ChangeSets(c).get(&id_s))?
                .ok_or_else(|| ApiError::conflict(stale()))?;
            if cs.workspace_id != caller_c.ws || cs.status != "draft" {
                return Err(ApiError::conflict(stale()));
            }
            Ok(cs.ops)
        })
        .await?;
    let mut prepared_ops = Vec::with_capacity(ops.len());
    for raw in &ops {
        let h = op_of(m, raw)?;
        prepared_ops.push(h.prepare_async(raw).await?);
    }
    let (id_s, caller_c) = (id.to_string(), caller.clone());
    m.blocking(move |m| apply_prepared(m, &caller_c, &id_s, prepared_ops))
        .await
}

/// `POST /api/config/:id/apply` for stored drafts. Missing, not a draft any more, another
/// workspace, or the target's revision moved since drafting →
/// `409 这份草稿已经失效，请重新说一次` (a moved target also marks the draft `stale`). Otherwise every
/// operation is validated and applied in order in one transaction; `{ok:true, undo:id, ...}`.
pub fn apply(m: &Modules, caller: &Caller, id: &str) -> ApiResult<Value> {
    let cs = m
        .store
        .read(|c| ChangeSets(c).get(id))?
        .ok_or_else(|| ApiError::conflict(stale()))?;
    if cs.workspace_id != caller.ws || cs.status != "draft" {
        return Err(ApiError::conflict(stale()));
    }
    let mut prepared_ops = Vec::with_capacity(cs.ops.len());
    for raw in &cs.ops {
        let h = op_of(m, raw)?;
        prepared_ops.push(h.prepare(raw)?);
    }
    apply_prepared(m, caller, id, prepared_ops)
}

fn apply_prepared(
    m: &Modules,
    caller: &Caller,
    id: &str,
    prepared_ops: Vec<Value>,
) -> ApiResult<Value> {
    let outcome = m.store.write(|tx| {
        let cs = ChangeSets(tx)
            .get(id)?
            .ok_or_else(|| ApiError::conflict(stale()))?;
        if cs.workspace_id != caller.ws || cs.status != "draft" {
            return Err(ApiError::conflict(stale()));
        }
        if let (Some(tid), Some(rev)) = (&cs.target_id, cs.target_revision) {
            let t = m
                .registry
                .targets
                .get(&cs.target_type)
                .ok_or_else(|| ApiError::conflict(stale()))?;
            if t.revision(&m.store, tx, &cs.workspace_id, tid)? != Some(rev) {
                ChangeSets(tx).close_draft(&cs, "stale")?;
                return Ok(Outcome::Stale);
            }
        }
        let vars = RefCell::new(BTreeMap::new());
        let kept = RefCell::new(Vec::new());
        let extra = RefCell::new(Map::new());
        let prepared = RefCell::new(Value::Null);
        let post_commit = RefCell::new(Vec::new());
        let cx = OpCx {
            ws: &cs.workspace_id,
            actor: &caller.me,
            changeset_id: &cs.id,
            vars: &vars,
            kept: &kept,
            extra: &extra,
            prepared: &prepared,
            post_commit: &post_commit,
        };
        let mut before = Vec::with_capacity(cs.ops.len());
        for (idx, raw) in cs.ops.iter().enumerate() {
            let op = substitute(raw, &vars.borrow());
            let h = op_of(m, &op)?;
            *prepared.borrow_mut() = prepared_ops.get(idx).cloned().unwrap_or(Value::Null);
            h.validate(tx, &cx, &op)?;
            let b = h.apply(tx, &cx, &op)?;
            before.push(json!({ "op": op, "before": b }));
        }
        if !ChangeSets(tx).mark_applied(&cs, &before)? {
            return Err(ApiError::conflict(stale()));
        }
        tx.audit(
            &cs.workspace_id,
            &caller.me,
            "config.apply",
            &cs.id,
            &json!({ "target": { "kind": cs.target_type, "id": cs.target_id }, "ops": cs.ops.len() }),
        )?;
        Ok(Outcome::Applied(
            extra.into_inner(),
            post_commit.into_inner(),
        ))
    })?;
    match outcome {
        Outcome::Applied(extra, hooks) => {
            for hook in hooks {
                hook();
            }
            let mut r = Map::new();
            r.insert("ok".into(), Value::Bool(true));
            r.insert("undo".into(), json!(id));
            r.extend(extra);
            Ok(Value::Object(r))
        }
        Outcome::Stale => Err(ApiError::conflict(stale())),
    }
}

/// `POST /api/config/:id/undo` for stored changesets. Missing, not applied, another
/// workspace, or applied more than 24 hours ago → `409 这次改动已经不能撤销了`. Undoes in reverse order
/// in one transaction; a field changed again since keeps its value and is named in `kept`;
/// `{ok:true, kept?}`.
pub fn undo(m: &Modules, caller: &Caller, id: &str) -> ApiResult<Value> {
    undo_at(m, caller, id, now())
}

/// [`undo`] with an explicit clock (tests of the 24-hour window).
pub fn undo_at(m: &Modules, caller: &Caller, id: &str, at: i64) -> ApiResult<Value> {
    let cs = m
        .store
        .read(|c| ChangeSets(c).get(id))?
        .ok_or_else(|| ApiError::conflict(not_undoable()))?;
    if cs.workspace_id != caller.ws || !cs.undoable(at) {
        return Err(ApiError::conflict(not_undoable()));
    }
    let (r, hooks) = m.store.write(|tx| {
        let cs = ChangeSets(tx)
            .get(id)?
            .filter(|c| c.undoable(at))
            .ok_or_else(|| ApiError::conflict(not_undoable()))?;
        let vars = RefCell::new(BTreeMap::new());
        let kept = RefCell::new(Vec::new());
        let extra = RefCell::new(Map::new());
        let prepared = RefCell::new(Value::Null);
        let post_commit = RefCell::new(Vec::new());
        let cx = OpCx {
            ws: &cs.workspace_id,
            actor: &caller.me,
            changeset_id: &cs.id,
            vars: &vars,
            kept: &kept,
            extra: &extra,
            prepared: &prepared,
            post_commit: &post_commit,
        };
        for entry in cs.before.iter().flatten().rev() {
            let op = entry.get("op").cloned().unwrap_or(Value::Null);
            let before = entry.get("before").cloned().unwrap_or(Value::Null);
            op_of(m, &op)?.undo(tx, &cx, &op, &before)?;
        }
        if !ChangeSets(tx).mark_undone(&cs)? {
            return Err(ApiError::conflict(not_undoable()));
        }
        let kept = kept.into_inner();
        tx.audit(
            &cs.workspace_id,
            &caller.me,
            "config.undo",
            &cs.id,
            &json!({ "kept": kept }),
        )?;
        let mut r = json!({ "ok": true });
        if !kept.is_empty() {
            r["kept"] = json!(kept);
        }
        Ok::<_, ApiError>((r, post_commit.into_inner()))
    })?;
    for hook in hooks {
        hook();
    }
    Ok(r)
}

/// Throws a draft away (`dropped`). Check order: `409` if missing or another workspace; `403`
/// unless `caller.me` is the non-sentinel drafter (`changesets.created_by`) or an owner of
/// `caller.ws`; `409` if no longer a draft.
pub fn drop_draft(m: &Modules, caller: &Caller, id: &str) -> ApiResult<Value> {
    m.store.write(|tx| {
        let cs = ChangeSets(tx)
            .get(id)?
            .ok_or_else(|| ApiError::conflict(stale()))?;
        if cs.workspace_id != caller.ws {
            return Err(ApiError::conflict(stale()));
        }
        let is_drafter =
            !UNATTRIBUTED_CREATORS.contains(&cs.created_by.as_str()) && cs.created_by == caller.me;
        let is_ws_owner = steve_store::Members::new(tx)
            .role(&caller.ws, &caller.me)?
            .as_deref()
            == Some("owner");
        if !is_drafter && !is_ws_owner {
            metrics::counter!(
                "steve_security_refusals_total",
                "boundary" => "config_draft",
                "reason" => "drafter_or_workspace_owner_required"
            )
            .increment(1);
            return Err(ApiError::forbidden(steve_i18n::t!(
                "modules.changes.drop_owner_only"
            )));
        }
        if !ChangeSets(tx).close_draft(&cs, "dropped")? {
            return Err(ApiError::conflict(stale()));
        }
        Ok(json!({ "ok": true }))
    })
}

/// A module target as it is now (fields with their current values), after the ownership check; no
/// model call and nothing stored. For a request that only asks how something is set.
pub async fn prepared(
    m: &Modules,
    caller: &Caller,
    kind: &str,
    id: Option<&str>,
) -> ApiResult<Prepared> {
    if !m.registry.targets.contains_key(kind) {
        return Err(ApiError::invalid("target.kind"));
    }
    let (kind, id, caller) = (kind.to_string(), id.map(String::from), caller.clone());
    m.blocking(move |m| {
        let viewer = m.viewer(&caller)?;
        let t = &m.registry.targets[&kind];
        m.store.read::<_, steve_store::StoreError>(|c| {
            Ok(t.prepare(&m.store, c, &viewer, id.as_deref()))
        })?
    })
    .await
}

/// Every registered target's `global` candidates, for steve-core's `pickTarget` option list.
pub fn candidates(m: &Modules, caller: &Caller) -> ApiResult<Vec<Candidate>> {
    let viewer = m.viewer(caller)?;
    let mut out = Vec::new();
    for t in m.registry.targets.values() {
        out.extend(
            m.store
                .read::<_, steve_store::StoreError>(|c| Ok(t.candidates(&m.store, c, &viewer)))??,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::show;

    #[test]
    fn show_localizes_empty_and_truncates_at_forty_units() {
        assert_eq!(steve_i18n::with(steve_i18n::ZH_CN, || show("")), "（空）");
        assert_eq!(steve_i18n::with(steve_i18n::EN, || show("")), "(empty)");
        assert_eq!(show("短"), "短");
        let long = "一".repeat(41);
        assert_eq!(show(&long), format!("{}…", "一".repeat(40)));
        assert_eq!(show(&"a".repeat(40)), "a".repeat(40));
    }

    #[test]
    fn after_commit_runs_only_after_apply_and_undo_commit_and_drops_on_rollback() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use serde_json::{Value, json};
        use steve_store::base::changesets::{ChangeSets, NewChangeset};

        use super::{ChangeOp, OpCx, apply, undo};
        use crate::{
            ApiError, ApiResult,
            testkit::{ME, TestEnv, WS, caller},
        };

        struct HookOp(Arc<AtomicUsize>);
        impl ChangeOp for HookOp {
            fn apply(
                &self,
                tx: &mut steve_store::W<'_>,
                cx: &OpCx,
                op: &Value,
            ) -> ApiResult<Value> {
                let c = self.0.clone();
                // Must still be 0 inside the active write tx even if an earlier op queued a hook.
                assert_eq!(c.load(Ordering::SeqCst), 0);
                cx.after_commit(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                });
                let _ = tx;
                if op["fail"].as_bool() == Some(true) {
                    return Err(ApiError::conflict("abort tx"));
                }
                Ok(Value::Null)
            }

            fn undo(
                &self,
                _tx: &mut steve_store::W<'_>,
                cx: &OpCx,
                op: &Value,
                _before: &Value,
            ) -> ApiResult<()> {
                let c = self.0.clone();
                cx.after_commit(move || {
                    c.fetch_add(10, Ordering::SeqCst);
                });
                if op["fail_undo"].as_bool() == Some(true) {
                    return Err(ApiError::conflict("abort undo tx"));
                }
                Ok(())
            }
        }

        let fired = Arc::new(AtomicUsize::new(0));
        let fired_reg = fired.clone();
        let env = TestEnv::new(move |r| {
            r.op("hook.test", Box::new(HookOp(fired_reg.clone())));
        });
        let who = caller(WS, ME);

        let fail_id = env
            .store()
            .write(|tx| {
                ChangeSets(tx).create(
                    WS,
                    &NewChangeset {
                        target_type: "test".into(),
                        target_id: None,
                        target_revision: None,
                        title: "rollback".into(),
                        href: "#/".into(),
                        changes: vec![],
                        ops: vec![
                            json!({"op": "hook.test"}),
                            json!({"op": "hook.test", "fail": true}),
                        ],
                        origin: "test".into(),
                        request: String::new(),
                        basis: String::new(),
                        created_by: ME.into(),
                    },
                )
            })
            .unwrap()
            .id;
        assert!(apply(&env.modules, &who, &fail_id).is_err());
        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "rolled-back apply must drop post-commit hooks"
        );

        let ok_id = env
            .store()
            .write(|tx| {
                ChangeSets(tx).create(
                    WS,
                    &NewChangeset {
                        target_type: "test".into(),
                        target_id: None,
                        target_revision: None,
                        title: "commit".into(),
                        href: "#/".into(),
                        changes: vec![],
                        ops: vec![json!({"op": "hook.test"})],
                        origin: "test".into(),
                        request: String::new(),
                        basis: String::new(),
                        created_by: ME.into(),
                    },
                )
            })
            .unwrap()
            .id;
        apply(&env.modules, &who, &ok_id).unwrap();
        assert_eq!(fired.load(Ordering::SeqCst), 1);

        undo(&env.modules, &who, &ok_id).unwrap();
        assert_eq!(fired.load(Ordering::SeqCst), 11);
    }
}
