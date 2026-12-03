//! Conversational configuration of the knowledge base.
//!
//! Draft targets:
//! - `kb_source:<id>`: fields `name`, `paused`, `visibility`, `level` and, for folders, `include` /
//!   `exclude`; planned into one `kb.source.patch`. A built-in source's visibility or level is only
//!   changed by the workspace owner (the same rule as `PATCH /kb/sources/:id`).
//! - `kb_source:new` and `knowledge:new`: `kb_source.create` (folder path checked while
//!   planning: a refused path gives exactly one line with the reason and no operation), and on
//!   `knowledge` also `mem.add` (the user said it, so it is `confirmed`), `note.create`,
//!   `doc.patch` (document by exact title).
//!
//! The model is shown the spec's names (`mem.add`, `kb_source.create` …); stored operations carry a
//! `kb.` prefix (`kb.mem.add`, `kb.source.create` …) because contacts already registers `mem.add`.
//! Names resolve only by exact name or alias; anything else is a “（没认出：X）” line.
//!
//! Integration (integrator): `steve_knowledge::drafts::register(&mut registry, kb.clone())` with the
//! same [`Knowledge`] given to the routes and to [`crate::spawn_scans`] (which runs the first scan of
//! a folder a draft added, right after the changeset commits).

use serde_json::{Map, Value, json};
use steve_modules::changes::{
    Candidate, ChangeOp, DraftTarget, FieldSpec, OpCx, OpSpec, Plan, Prepared, show,
};
use steve_modules::contacts::repo::{self as people, ContactQuery, Party};
use steve_modules::{ApiError, ApiResult, Caller, Check, Registry};
use steve_store::base::mems::NewMem;
use steve_store::base::{Change, Level, ObjRef, Viewer, Visibility};
use steve_store::knowledge::{Documents, Memories};
use steve_store::{Read, References, W, now};

use crate::index;
use crate::notes::{self, NewNote};
use crate::service::own_doc;
use crate::sources::folder::{self, SourceBody, SourcePatch};
use crate::sources::{self, is_builtin};
use crate::state::Knowledge;
use crate::sync;
use steve_store::knowledge::{DocFilter, DocRow, SourceRow};

pub const KIND_SOURCE: &str = "kb_source";
pub const KIND_KNOWLEDGE: &str = "knowledge";

pub const OP_SOURCE_PATCH: &str = "kb.source.patch";
pub const OP_SOURCE_CREATE: &str = "kb.source.create";
pub const OP_MEM_ADD: &str = "kb.mem.add";
pub const OP_NOTE_CREATE: &str = "kb.note.create";
pub const OP_DOC_PATCH: &str = "kb.doc.patch";

const MEM_KINDS: [(&str, &str); 4] = [
    ("fact", "事实"),
    ("preference", "偏好"),
    ("rule", "规则"),
    ("event", "事件"),
];
const LEVELS: [(Level, &str); 4] = [
    (Level::Public, "公开"),
    (Level::Conclusion, "可转述结论"),
    (Level::Reasoning, "仅用于推理"),
    (Level::Never, "不可使用"),
];
const PRIVATE: &str = "只有我";
const WORKSPACE: &str = "工作空间";
const SYNCING: &str = "同步中";
const PAUSED: &str = "已暂停";

/// Registers both targets and the five operations.
pub fn register(r: &mut Registry, kb: Knowledge) {
    r.target(KIND_SOURCE, Box::new(SourceTarget(kb.clone())))
        .target(KIND_KNOWLEDGE, Box::new(KnowledgeTarget(kb.clone())))
        .op(OP_SOURCE_PATCH, Box::new(SourcePatchOp(kb.clone())))
        .op(OP_SOURCE_CREATE, Box::new(SourceCreateOp(kb.clone())))
        .op(OP_MEM_ADD, Box::new(MemAddOp))
        .op(OP_NOTE_CREATE, Box::new(NoteCreateOp))
        .op(OP_DOC_PATCH, Box::new(DocPatchOp));
}

// ---------------------------------------------------------------- labels and parsing

pub fn level_label(l: Level) -> &'static str {
    LEVELS
        .iter()
        .find(|(x, _)| *x == l)
        .map(|(_, s)| *s)
        .unwrap_or("可转述结论")
}

fn parse_level(s: &str) -> Option<Level> {
    let s = s.trim();
    Level::parse(&s.to_ascii_lowercase()).or(match s {
        "公开" | "可以引用" | "可引用" => Some(Level::Public),
        "可转述结论" | "可转述" | "只说结论" | "结论" => Some(Level::Conclusion),
        "仅用于推理" | "只用于推理" | "仅推理" | "推理" => Some(Level::Reasoning),
        "不可使用" | "不能使用" | "不使用" => Some(Level::Never),
        _ => None,
    })
}

fn paused_label(p: bool) -> &'static str {
    if p { PAUSED } else { SYNCING }
}

/// The card's text for the model-facing labels above, in the request's language. The Chinese labels
/// stay as they are for the field specs (the model reads them and writes them back).
fn level_text(l: Level) -> String {
    match l {
        Level::Public => steve_i18n::t!("knowledge.level.public"),
        Level::Conclusion => steve_i18n::t!("knowledge.level.conclusion"),
        Level::Reasoning => steve_i18n::t!("knowledge.level.reasoning"),
        Level::Never => steve_i18n::t!("knowledge.level.never"),
    }
}

fn paused_text(p: bool) -> String {
    if p {
        steve_i18n::t!("knowledge.source.paused")
    } else {
        steve_i18n::t!("knowledge.source.syncing")
    }
}

fn mem_kind_text(code: &str) -> String {
    match code {
        "decision" => steve_i18n::t!("knowledge.mem_kind.decision"),
        "preference" => steve_i18n::t!("knowledge.mem_kind.preference"),
        "rule" => steve_i18n::t!("knowledge.mem_kind.rule"),
        "event" => steve_i18n::t!("knowledge.mem_kind.event"),
        _ => steve_i18n::t!("knowledge.mem_kind.fact"),
    }
}

/// A field a preview line is about.
#[derive(Clone, Copy)]
enum Field {
    Name,
    Paused,
    Visibility,
    Level,
    Include,
    Exclude,
    Kind,
}

impl Field {
    fn list(key: &str) -> Self {
        if key == "include" {
            Self::Include
        } else {
            Self::Exclude
        }
    }

    fn label(self) -> String {
        match self {
            Self::Name => steve_i18n::t!("knowledge.draft.field.name"),
            Self::Paused => steve_i18n::t!("knowledge.draft.field.paused"),
            Self::Visibility => steve_i18n::t!("knowledge.draft.field.visibility"),
            Self::Level => steve_i18n::t!("knowledge.draft.field.level"),
            Self::Include => steve_i18n::t!("knowledge.draft.field.include"),
            Self::Exclude => steve_i18n::t!("knowledge.draft.field.exclude"),
            Self::Kind => steve_i18n::t!("knowledge.draft.field.kind"),
        }
    }

    /// “没有改<field>”.
    fn unchanged(self) -> String {
        match self {
            Self::Name => steve_i18n::t!("knowledge.draft.unchanged.name"),
            Self::Paused => steve_i18n::t!("knowledge.draft.unchanged.paused"),
            Self::Visibility => steve_i18n::t!("knowledge.draft.unchanged.visibility"),
            Self::Level => steve_i18n::t!("knowledge.draft.unchanged.level"),
            Self::Include => steve_i18n::t!("knowledge.draft.unchanged.include"),
            Self::Exclude => steve_i18n::t!("knowledge.draft.unchanged.exclude"),
            Self::Kind => steve_i18n::t!("knowledge.draft.unchanged.kind"),
        }
    }
}

fn unrecognized() -> String {
    steve_i18n::t!("knowledge.draft.unrecognized")
}

fn list_text(xs: &[String]) -> String {
    show(&xs.join(&steve_i18n::t!("knowledge.list_sep")))
}

fn parse_paused(s: &str) -> Option<bool> {
    match s.trim() {
        "已暂停" | "暂停" | "true" | "是" | "停" | "停止" | "paused" => Some(true),
        "同步中" | "恢复" | "继续" | "false" | "否" | "同步" | "syncing" => Some(false),
        _ => None,
    }
}

fn same(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn named(p: &Party, n: &str) -> bool {
    same(&p.name, n) || p.aliases.iter().any(|a| same(a, n))
}

fn teams(c: &mut impl steve_store::Read, viewer: &Viewer) -> ApiResult<Vec<Party>> {
    Ok(steve_store::Teams(c)
        .list(viewer)?
        .into_iter()
        .map(|(p, _)| p)
        .collect())
}

fn scope_name(r: &mut impl Read, kind: &str, id: &str) -> String {
    References(r)
        .name(&ObjRef::new(kind, id))
        .ok()
        .flatten()
        .unwrap_or_else(|| id.to_owned())
}

/// “只有我”, “工作空间”, a team's or a space's name.
fn vis_label(r: &mut impl Read, v: &Visibility) -> String {
    match v {
        Visibility::Private => PRIVATE.into(),
        Visibility::Workspace => WORKSPACE.into(),
        Visibility::Team(id) => format!("团队「{}」", scope_name(r, "party", id)),
        Visibility::Space(id) => format!("空间「{}」", scope_name(r, "space", id)),
    }
}

/// [`vis_label`] for the card, in the request's language.
fn vis_text(r: &mut impl Read, v: &Visibility) -> String {
    match v {
        Visibility::Private => steve_i18n::t!("knowledge.vis.private"),
        Visibility::Workspace => steve_i18n::t!("knowledge.vis.workspace"),
        Visibility::Team(id) => {
            steve_i18n::t!("knowledge.vis.team", name = scope_name(r, "party", id))
        }
        Visibility::Space(id) => {
            steve_i18n::t!("knowledge.vis.space", name = scope_name(r, "space", id))
        }
    }
}

/// A visibility by code, label or exact team name; `None` = not recognized (never guessed).
fn parse_vis(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    s: &str,
) -> ApiResult<Option<Visibility>> {
    let s = s.trim();
    match s {
        "只有我" | "仅我" | "我" | "只我" | "私有" | "自己" | "private" => {
            return Ok(Some(Visibility::Private));
        }
        "工作空间" | "所有人" | "大家" | "全员" | "workspace" => {
            return Ok(Some(Visibility::Workspace));
        }
        _ => {}
    }
    if let Some(v) = Visibility::parse(s) {
        return Ok(References(r).scope_exists(&viewer.ws, &v)?.then_some(v));
    }
    let n = s
        .trim_start_matches("团队")
        .trim_matches(|ch| ch == '「' || ch == '」' || ch == ' ');
    let found: Vec<Party> = teams(r, viewer)?
        .into_iter()
        .filter(|t| named(t, n))
        .collect();
    Ok(match found.as_slice() {
        [t] => Some(Visibility::Team(t.id.clone())),
        _ => None,
    })
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn list_of(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(xs) => xs.iter().map(text_of).collect(),
        Value::String(s) => Some(
            s.split([',', '，', '、', '\n'])
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(String::from)
                .collect(),
        ),
        _ => None,
    }
}

fn unrecognized_said(said: &str) -> String {
    steve_i18n::t!("knowledge.draft.unrecognized_said", said = said.trim())
}

fn unknown(what: Field, said: &str) -> Change {
    Change::new(unrecognized_said(said), "—", what.unchanged())
}

/// The operation name as the model wrote it, without the optional `kb.` prefix.
fn op_name(op: &Value) -> String {
    let n = op.get("op").and_then(Value::as_str).unwrap_or("").trim();
    let n = n.strip_prefix("kb.").unwrap_or(n);
    match n {
        "source.create" => "kb_source.create".into(),
        "source.patch" => "kb_source.patch".into(),
        n => n.into(),
    }
}

fn caller_of(viewer: &Viewer) -> Caller {
    Caller {
        ws: viewer.ws.clone(),
        me: viewer.user.clone(),
    }
}

fn cx_caller(cx: &OpCx) -> Caller {
    Caller {
        ws: cx.ws.into(),
        me: cx.actor.into(),
    }
}

/// Sources the viewer can see (built-ins always; folders by their visibility).
fn visible_sources(r: &mut impl Read, viewer: &Viewer) -> ApiResult<Vec<SourceRow>> {
    Ok(Documents(r)
        .sources(&viewer.ws)?
        .into_iter()
        .filter(|s| is_builtin(&s.kind) || viewer.sees(&s.visibility, &s.created_by))
        .collect())
}

// ---------------------------------------------------------------- kb_source:<id>

struct SourceTarget(Knowledge);

fn source_href(id: &str) -> String {
    format!("#/knowledge?tab=sources&id={id}")
}

impl DraftTarget for SourceTarget {
    fn prepare(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared> {
        let id = match id {
            None | Some("new") => return Ok(create_prepared()),
            Some(id) => id,
        };
        let s = folder::own_source_in(r, &caller_of(viewer), id)?;
        let mut vis_values = vec![PRIVATE.to_string(), WORKSPACE.to_string()];
        vis_values.extend(teams(r, viewer)?.into_iter().map(|t| t.name));
        let levels: Vec<&str> = LEVELS.iter().map(|(_, l)| *l).collect();
        let mut fields = vec![
            FieldSpec::new("name", "名字", "text", json!(s.name)),
            FieldSpec::new("paused", "状态", "enum", json!(paused_label(s.paused)))
                .values(&[SYNCING, PAUSED]),
            FieldSpec {
                values: Some(vis_values),
                ..FieldSpec::new(
                    "visibility",
                    "新文档的可见范围（只有我 / 工作空间 / 团队名）",
                    "enum",
                    json!(vis_label(r, &s.visibility)),
                )
            },
            FieldSpec::new(
                "level",
                "新文档的披露级别",
                "enum",
                json!(level_label(s.level)),
            )
            .values(&levels),
        ];
        if s.kind == "folder" {
            for (key, label) in [("include", "包含（glob）"), ("exclude", "排除（glob）")] {
                let cur = s.config.get(key).cloned().unwrap_or(json!([]));
                fields.push(FieldSpec::new(key, label, "list", cur));
            }
        }
        Ok(Prepared {
            target_id: Some(s.id.clone()),
            revision: Some(s.revision),
            title: steve_i18n::t!("knowledge.draft.source_title", name = s.name),
            href: source_href(&s.id),
            subject: format!("the knowledge source \"{}\"", s.name),
            fields,
            ops: vec![],
            free_text: None,
            context: Value::Null,
        })
    }

    fn pre_plan<'a>(
        &'a self,
        p: &'a Prepared,
        raw: &'a [Value],
    ) -> steve_modules::changes::BoxFuture<'a, ApiResult<Value>> {
        Box::pin(async move {
            if p.target_id.is_some() {
                return Ok(Value::Null);
            }
            pre_plan_folder_creates(&self.0, raw, &["kb_source.create"]).await
        })
    }

    fn plan_with_context(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        p: &Prepared,
        raw: Vec<Value>,
        pre: Value,
    ) -> ApiResult<Plan> {
        if p.target_id.is_none() {
            let parsed = parse_pre_plan_folder_checks(pre)?;
            return plan_ops(
                &self.0,
                r,
                viewer,
                raw,
                &["kb_source.create"],
                parsed.as_ref(),
            );
        }
        self.plan(_store, r, viewer, p, raw)
    }

    fn plan(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        p: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan> {
        let Some(id) = &p.target_id else {
            return plan_ops(&self.0, r, viewer, raw, &["kb_source.create"], None);
        };
        let s = folder::own_source_in(r, &caller_of(viewer), id)?;
        let mut plan = Plan::default();
        let mut patch = SourcePatch::default();
        for op in raw {
            let pairs: Vec<(String, Value)> = match op_name(&op).as_str() {
                "set" => vec![(
                    op.get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    op.get("value").cloned().unwrap_or(Value::Null),
                )],
                "kb_source.patch" => op
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .filter(|(k, _)| !matches!(k.as_str(), "op" | "id"))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => {
                    plan.changes
                        .push(Change::new(unrecognized(), "—", show(&op.to_string())));
                    continue;
                }
            };
            for (key, v) in pairs {
                if let Some(line) = patch_field(r, viewer, &s, &key, &v, &mut patch)? {
                    plan.changes.push(line);
                }
            }
        }
        if patch != SourcePatch::default() {
            plan.ops
                .push(json!({ "op": OP_SOURCE_PATCH, "id": s.id, "patch": patch }));
        }
        Ok(plan)
    }

    fn revision(
        &self,
        _store: &steve_store::Store,
        w: &mut steve_store::W<'_>,
        ws: &str,
        id: &str,
    ) -> ApiResult<Option<i64>> {
        Ok(Documents(w)
            .source(id)?
            .filter(|s| s.workspace_id == ws)
            .map(|s| s.revision))
    }

    fn candidates(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
    ) -> ApiResult<Vec<Candidate>> {
        Ok(visible_sources(r, viewer)?
            .into_iter()
            .map(|s| Candidate {
                code: format!("kb_source:{}", s.id),
                label: format!("知识来源 {}", s.name),
            })
            .collect())
    }
}

/// One field of a `kb_source` patch: records it in `patch` and returns its preview line (`None`
/// when the value is what it already is).
fn patch_field(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    s: &SourceRow,
    key: &str,
    v: &Value,
    patch: &mut SourcePatch,
) -> ApiResult<Option<Change>> {
    let raw = text_of(v).unwrap_or_default();
    let folder = s.kind == "folder";
    let owner_only = |what: Field, from: String| {
        Change::new(
            what.label(),
            from,
            steve_i18n::t!("knowledge.draft.not_changed", reason = folder::owner_only()),
        )
    };
    let may_rescope = !is_builtin(&s.kind) || folder::is_owner_in(r, &viewer.ws, &viewer.user)?;
    Ok(match key {
        "name" => {
            let n: String = raw.trim().to_string();
            if !(1..=40).contains(&n.chars().count()) {
                return Ok(Some(unknown(Field::Name, &raw)));
            }
            if n == s.name {
                return Ok(None);
            }
            patch.name = Some(n.clone());
            Some(Change::new(Field::Name.label(), show(&s.name), show(&n)))
        }
        "paused" => {
            let Some(p) = parse_paused(&raw) else {
                return Ok(Some(unknown(Field::Paused, &raw)));
            };
            if p == s.paused {
                return Ok(None);
            }
            patch.paused = Some(p);
            Some(Change::new(
                Field::Paused.label(),
                paused_text(s.paused),
                paused_text(p),
            ))
        }
        "visibility" => {
            let Some(vis) = parse_vis(r, viewer, &raw)? else {
                return Ok(Some(unknown(Field::Visibility, &raw)));
            };
            if vis == s.visibility {
                return Ok(None);
            }
            let from = vis_text(r, &s.visibility);
            if !may_rescope {
                return Ok(Some(owner_only(Field::Visibility, from)));
            }
            let to = vis_text(r, &vis);
            patch.visibility = Some(vis);
            Some(Change::new(Field::Visibility.label(), from, to))
        }
        "level" => {
            let Some(l) = parse_level(&raw) else {
                return Ok(Some(unknown(Field::Level, &raw)));
            };
            if l == s.level {
                return Ok(None);
            }
            if !may_rescope {
                return Ok(Some(owner_only(Field::Level, level_text(s.level))));
            }
            patch.level = Some(l);
            Some(Change::new(
                Field::Level.label(),
                level_text(s.level),
                level_text(l),
            ))
        }
        "include" | "exclude" if folder => {
            let field = Field::list(key);
            let max = if key == "include" { 20 } else { 50 };
            let list = match list_of(v) {
                Some(l) if l.len() <= max && l.iter().all(|x| crate::scan::valid_pattern(x)) => l,
                _ => return Ok(Some(unknown(field, &v.to_string()))),
            };
            let cur: Vec<String> = s.config.get(key).and_then(list_of_ref).unwrap_or_default();
            if list == cur {
                return Ok(None);
            }
            let line = Change::new(field.label(), list_text(&cur), list_text(&list));
            if key == "include" {
                patch.include = Some(list);
            } else {
                patch.exclude = Some(list);
            }
            Some(line)
        }
        _ => {
            let said = text_of(v).unwrap_or_else(|| v.to_string());
            Some(Change::new(
                unrecognized(),
                "—",
                show(&format!("{key}: {said}")),
            ))
        }
    })
}

fn list_of_ref(v: &Value) -> Option<Vec<String>> {
    list_of(v)
}

struct SourcePatchOp(Knowledge);

fn patch_args(op: &Value) -> ApiResult<(String, SourcePatch)> {
    let id = op["id"].as_str().unwrap_or("").to_string();
    let patch: SourcePatch =
        serde_json::from_value(op["patch"].clone()).map_err(|_| ApiError::invalid("patch"))?;
    Ok((id, patch))
}

impl ChangeOp for SourcePatchOp {
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let (id, patch) = patch_args(op)?;
        folder::check_patch(&patch)?;
        let who = cx_caller(cx);
        let p = {
            let old = folder::own_source_in(w, &who, &id)?;
            if folder::owner_refuses_in(w, &who, &old, &patch)? {
                return Err(ApiError::forbidden(folder::owner_only()));
            }
            folder::check_patch_include(self.0.folder_policy(), &old, &patch)?;
            let p = folder::patch_tx(w, &who, &id, &patch, now())?;
            crate::state::emit_change(w, cx.ws, &id);
            p
        };
        if p.rescan {
            self.0.request_scan(&id);
        }
        Ok(serde_json::to_value(SourcePatch::restoring(&p.old))?)
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        let (id, _) = patch_args(op)?;
        let back: SourcePatch =
            serde_json::from_value(before.clone()).map_err(|_| ApiError::invalid("before"))?;
        let p = {
            let p = folder::patch_tx(w, &cx_caller(cx), &id, &back, now())?;
            crate::state::emit_change(w, cx.ws, &id);
            p
        };
        if p.rescan {
            self.0.request_scan(&id);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- kb_source:new, knowledge:new

fn level_codes() -> String {
    Level::ALL.map(Level::code).join("|")
}

fn create_spec() -> OpSpec {
    OpSpec::new(
        "kb_source.create",
        &format!(
            "{{\"kind\": \"folder\", \"path\": <absolute path or ~/…>, \"name\"?: <1-40 chars>, \"visibility\"?: \"private|workspace|<team name>\", \"level\"?: \"{}\", \"include\"?: [glob], \"exclude\"?: [glob]}} — add a folder on this computer to the knowledge base",
            level_codes()
        ),
    )
}

fn create_prepared() -> Prepared {
    Prepared {
        target_id: None,
        revision: None,
        title: steve_i18n::t!("knowledge.draft.new_source_title"),
        href: "#/knowledge?tab=sources".into(),
        subject: "the user's knowledge sources (a new folder)".into(),
        fields: vec![],
        ops: vec![create_spec()],
        free_text: None,
        context: Value::Null,
    }
}

struct KnowledgeTarget(Knowledge);

const KNOWLEDGE_OPS: [&str; 4] = ["mem.add", "note.create", "doc.patch", "kb_source.create"];

impl DraftTarget for KnowledgeTarget {
    fn prepare(
        &self,
        _store: &steve_store::Store,
        _: &mut steve_store::R<'_>,
        _: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared> {
        if !matches!(id, None | Some("new")) {
            return Err(ApiError::not_found("知识库"));
        }
        let lv = level_codes();
        Ok(Prepared {
            target_id: None,
            revision: None,
            title: steve_i18n::t!("knowledge.draft.knowledge_title"),
            href: "#/knowledge".into(),
            subject: "the user's knowledge base (memories, notes, documents, sources)".into(),
            fields: vec![],
            ops: vec![
                OpSpec::new(
                    "mem.add",
                    &format!(
                        "{{\"kind\": \"fact|decision|preference|rule|event\", \"text\": <the fact in one sentence, in the user's language, without the instruction words>, \"level\"?: \"{lv}\", \"visibility\"?: \"private|workspace|<team name>\", \"about\"?: [<exact names of people, organizations, teams, bots or projects>]}} — remember something the user said"
                    ),
                ),
                OpSpec::new(
                    "note.create",
                    &format!(
                        "{{\"title\": <1-120 chars>, \"body\": <Markdown>, \"level\"?: \"{lv}\", \"visibility\"?: \"private|workspace|<team name>\"}} — write a longer note"
                    ),
                ),
                OpSpec::new(
                    "doc.patch",
                    &format!(
                        "{{\"doc\": <exact document title>, \"level\"?: \"{lv}|follow\", \"visibility\"?: \"private|workspace|<team name>|follow\"}} — change a document's level or visibility (follow = back to its source's)"
                    ),
                ),
                create_spec(),
            ],
            free_text: None,
            context: Value::Null,
        })
    }

    fn pre_plan<'a>(
        &'a self,
        _: &'a Prepared,
        raw: &'a [Value],
    ) -> steve_modules::changes::BoxFuture<'a, ApiResult<Value>> {
        Box::pin(async move { pre_plan_folder_creates(&self.0, raw, &KNOWLEDGE_OPS).await })
    }

    fn plan_with_context(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        _: &Prepared,
        raw: Vec<Value>,
        pre: Value,
    ) -> ApiResult<Plan> {
        let parsed = parse_pre_plan_folder_checks(pre)?;
        plan_ops(&self.0, r, viewer, raw, &KNOWLEDGE_OPS, parsed.as_ref())
    }

    fn plan(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        _: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan> {
        plan_ops(&self.0, r, viewer, raw, &KNOWLEDGE_OPS, None)
    }

    fn revision(
        &self,
        _store: &steve_store::Store,
        _: &mut steve_store::W<'_>,
        _: &str,
        _: &str,
    ) -> ApiResult<Option<i64>> {
        Ok(None)
    }

    fn candidates(
        &self,
        _store: &steve_store::Store,
        _: &mut steve_store::R<'_>,
        _: &Viewer,
    ) -> ApiResult<Vec<Candidate>> {
        Ok(vec![Candidate {
            code: "knowledge:new".into(),
            label: "记一条记忆或笔记".into(),
        }])
    }
}

/// Typed outcome of a pre-plan Node folder path check passed between `DraftTarget::pre_plan`
/// and `DraftTarget::plan_with_context`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum PrePlanFolderCheck {
    Ok { path: String },
    Err { reason: String },
}

/// Collection of pre-probed folder paths keyed by expanded path string.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct PrePlanFolderChecks {
    paths: std::collections::HashMap<String, PrePlanFolderCheck>,
}

fn parse_pre_plan_folder_checks(pre: Value) -> ApiResult<Option<PrePlanFolderChecks>> {
    if pre.is_null() {
        return Ok(None);
    }
    serde_json::from_value(pre)
        .map(Some)
        .map_err(|e| ApiError::Internal(format!("invalid pre_plan folder checks: {e}")))
}

/// Pre-probes folder paths for any `kb_source.create` operations asynchronously *before*
/// `changes::draft` opens a SQLite read transaction, so Node path checks never run inside
/// `store.read` or invoke `block_in_place`.
async fn pre_plan_folder_creates(
    kb: &Knowledge,
    raw: &[Value],
    allowed: &[&str],
) -> ApiResult<Value> {
    if !allowed.contains(&"kb_source.create") {
        return Ok(Value::Null);
    }
    let mut probed = PrePlanFolderChecks::default();
    for op in raw {
        if op_name(op) != "kb_source.create" {
            continue;
        }
        let said = op.get("path").and_then(text_of).unwrap_or_default();
        if said.is_empty() {
            continue;
        }
        let expanded = expand_home(kb, &said);
        if probed.paths.contains_key(&expanded) {
            continue;
        }
        let entry = match folder::check_path_via_node_async(
            kb,
            &expanded,
            steve_store::knowledge::SourceRole::Knowledge,
        )
        .await?
        {
            Ok(path) => PrePlanFolderCheck::Ok {
                path: path.to_string_lossy().into_owned(),
            },
            Err(reason) => PrePlanFolderCheck::Err { reason },
        };
        probed.paths.insert(expanded, entry);
    }
    serde_json::to_value(probed).map_err(|e| ApiError::Internal(e.to_string()))
}

/// Plans the creating operations `allowed` on this target; others are “（没认出）” lines.
fn plan_ops(
    kb: &Knowledge,
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    raw: Vec<Value>,
    allowed: &[&str],
    pre: Option<&PrePlanFolderChecks>,
) -> ApiResult<Plan> {
    let mut plan = Plan::default();
    for op in raw {
        let name = op_name(&op);
        if !allowed.contains(&name.as_str()) {
            plan.changes
                .push(Change::new(unrecognized(), "—", show(&op.to_string())));
            continue;
        }
        let (stored, lines) = match name.as_str() {
            "kb_source.create" => plan_create(kb, r, viewer, &op, pre)?,
            "mem.add" => plan_mem(r, viewer, &op)?,
            "note.create" => plan_note(r, viewer, &op)?,
            "doc.patch" => plan_doc(r, viewer, &op)?,
            _ => (None, vec![]),
        };
        plan.changes.extend(lines);
        plan.ops.extend(stored);
    }
    Ok(plan)
}

type Planned = (Option<Value>, Vec<Change>);
/// A visibility and a level, each optional.
type Scope = (Option<Visibility>, Option<Level>);
/// Resolved `about` objects with their names.
type Abouts = Vec<(ObjRef, String)>;

/// Optional `visibility` / `level` of a raw op: `Err(line)` when said but not recognized.
fn scope_of(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    op: &Value,
) -> ApiResult<Result<Scope, Change>> {
    let vis = match op
        .get("visibility")
        .and_then(text_of)
        .filter(|s| !s.is_empty())
    {
        None => None,
        Some(s) => match parse_vis(r, viewer, &s)? {
            Some(v) => Some(v),
            None => return Ok(Err(unknown(Field::Visibility, &s))),
        },
    };
    let level = match op.get("level").and_then(text_of).filter(|s| !s.is_empty()) {
        None => None,
        Some(s) => match parse_level(&s) {
            Some(l) => Some(l),
            None => return Ok(Err(unknown(Field::Level, &s))),
        },
    };
    Ok(Ok((vis, level)))
}

/// `~` and `~/…` are the Hub user's home.
fn expand_home(kb: &Knowledge, raw: &str) -> String {
    let home = &kb.folder_policy().home;
    match raw.trim() {
        "~" => home.to_string_lossy().into_owned(),
        r => match r.strip_prefix("~/") {
            Some(rest) => home.join(rest).to_string_lossy().into_owned(),
            None => r.to_string(),
        },
    }
}

fn folder_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().chars().take(40).collect())
        .filter(|n: &String| !n.is_empty())
        .unwrap_or_else(|| "文件夹".into())
}

/// `kb_source.create`: the path is checked now (preferring the pre-probed async result collected
/// by `pre_plan` outside any SQLite read transaction); a refusal is the only line, with no op.
fn plan_create(
    kb: &Knowledge,
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    op: &Value,
    pre: Option<&PrePlanFolderChecks>,
) -> ApiResult<Planned> {
    let said = op.get("path").and_then(text_of).unwrap_or_default();
    if said.is_empty() {
        return Ok((
            None,
            vec![Change::new(
                unclear(),
                "—",
                steve_i18n::t!("knowledge.draft.missing_path"),
            )],
        ));
    }
    let raw = expand_home(kb, &said);
    let refused = |why: String| {
        Ok((
            None,
            vec![Change::new(
                steve_i18n::t!("knowledge.draft.new_source", path = raw),
                "—",
                folder::refusal(&why),
            )],
        ))
    };
    let checked = match pre.and_then(|m| m.paths.get(&raw)) {
        Some(PrePlanFolderCheck::Ok { path }) => Ok(std::path::PathBuf::from(path)),
        Some(PrePlanFolderCheck::Err { reason }) => Err(reason.clone()),
        None => {
            folder::check_path_via_node(kb, &raw, steve_store::knowledge::SourceRole::Knowledge)?
        }
    };
    let path = match checked {
        Ok(p) => p,
        Err(why) => return refused(why),
    };
    if let Some(why) = folder::overlap_reason_in(r, &viewer.ws, &path)? {
        return refused(why);
    }
    let (vis, level) = match scope_of(r, viewer, op)? {
        Ok(x) => x,
        Err(line) => return Ok((None, vec![line])),
    };
    let mut lists = Map::new();
    for (key, max) in [("include", 20), ("exclude", 50)] {
        if let Some(v) = op.get(key).filter(|v| !v.is_null()) {
            match list_of(v) {
                Some(l) if l.len() <= max && l.iter().all(|x| crate::scan::valid_pattern(x)) => {
                    lists.insert(key.into(), json!(l));
                }
                _ => {
                    return Ok((None, vec![unknown(Field::list(key), &v.to_string())]));
                }
            }
        }
    }
    let name = op
        .get("name")
        .and_then(text_of)
        .filter(|n| (1..=40).contains(&n.chars().count()))
        .unwrap_or_else(|| folder_name(&path));
    let vis = vis.unwrap_or(Visibility::Private);
    let level = level.unwrap_or(Level::Conclusion);
    let shown = path.to_string_lossy().into_owned();
    let line = Change::new(
        steve_i18n::t!("knowledge.draft.new_source", path = shown),
        "—",
        steve_i18n::t!(
            "knowledge.draft.new_source_detail",
            name = name,
            vis = vis_text(r, &vis),
            level = level_text(level)
        ),
    );
    let mut stored = json!({
        "op": OP_SOURCE_CREATE, "kind": "folder", "path": shown, "name": name,
        "visibility": vis, "level": level, "as": "source",
    });
    if let Some(o) = stored.as_object_mut() {
        o.extend(lists);
    }
    Ok((Some(stored), vec![line]))
}

/// Resolves `about` names: “我”, contacts, organizations, teams (name or alias), bots and projects
/// (exact name). Returns the references and a line per name that did not resolve to exactly one.
fn resolve_about(
    r: &mut impl steve_store::Read,
    viewer: &Viewer,
    names: &[String],
) -> ApiResult<(Abouts, Vec<Change>)> {
    let mut refs: Vec<(ObjRef, String)> = Vec::new();
    let mut lines = Vec::new();
    for said in names {
        let n = said.trim();
        if n.is_empty() {
            continue;
        }
        let mut found: Vec<(ObjRef, String)> = Vec::new();
        if n == "我" || n.eq_ignore_ascii_case("me") {
            if let Some(me) = people::me_of(r, &viewer.ws, &viewer.user)? {
                found.push((ObjRef::new("party", &me.id), me.name));
            }
        } else {
            let q = ContactQuery {
                q: Some(n.to_string()),
                limit: 500,
                ..Default::default()
            };
            let parties = people::contacts(r, viewer, &q)?
                .into_iter()
                .chain(people::orgs(r, viewer)?)
                .chain(teams(r, viewer)?);
            for p in parties.filter(|p| named(p, n)) {
                if !found.iter().any(|(r, _)| r.id == p.id) {
                    found.push((ObjRef::new("party", &p.id), p.name));
                }
            }
            if let Some(id) = steve_store::BotRows(r).first_named(&viewer.ws, n)? {
                found.push((ObjRef::new("bot", &id), n.to_owned()));
            }
            if let Some(id) = steve_store::ProjectRows(r).first_named(&viewer.ws, n)? {
                found.push((ObjRef::new("project", &id), n.to_owned()));
            }
        }
        match found.len() {
            1 => {
                let f = found.remove(0);
                if !refs.iter().any(|(r, _)| *r == f.0) {
                    refs.push(f);
                }
            }
            0 => lines.push(Change::new(
                unrecognized_said(n),
                "—",
                steve_i18n::t!("knowledge.draft.about_not_added"),
            )),
            k => lines.push(Change::new(
                unrecognized_said(n),
                "—",
                steve_i18n::t!("knowledge.draft.about_ambiguous", count = k),
            )),
        }
    }
    Ok((refs, lines))
}

fn mem_kind(s: &str) -> Option<&'static str> {
    if same("decision", s) {
        return Some("decision");
    }
    MEM_KINDS
        .iter()
        .find(|(code, label)| same(code, s) || *label == s.trim())
        .map(|(code, _)| *code)
}

fn unclear() -> String {
    steve_i18n::t!("knowledge.draft.unclear")
}

/// `mem.add`: one line “新记忆 — <text> · <种类> · <级别> · <范围> · 关于 …”.
fn plan_mem(r: &mut impl steve_store::Read, viewer: &Viewer, op: &Value) -> ApiResult<Planned> {
    let text = op.get("text").and_then(text_of).unwrap_or_default();
    if !(1..=2000).contains(&text.chars().count()) {
        return Ok((
            None,
            vec![Change::new(
                unclear(),
                "—",
                steve_i18n::t!("knowledge.draft.missing_mem_text"),
            )],
        ));
    }
    let kind_said = op.get("kind").and_then(text_of).unwrap_or_default();
    let kind = if kind_said.is_empty() {
        "fact"
    } else {
        match mem_kind(&kind_said) {
            Some(k) => k,
            None => return Ok((None, vec![unknown(Field::Kind, &kind_said)])),
        }
    };
    let (vis, level) = match scope_of(r, viewer, op)? {
        Ok(x) => x,
        Err(line) => return Ok((None, vec![line])),
    };
    let names = op.get("about").and_then(list_of).unwrap_or_default();
    let (about, mut lines) = resolve_about(r, viewer, &names)?;
    let about = about.into_iter().take(10).collect::<Vec<_>>();
    let vis = vis.unwrap_or(Visibility::Private);
    let level = level.unwrap_or(Level::Conclusion);
    let (text_s, kind_s, level_s, vis_s) = (
        show(&text),
        mem_kind_text(kind),
        level_text(level),
        vis_text(r, &vis),
    );
    let to = if about.is_empty() {
        steve_i18n::t!(
            "knowledge.draft.mem_detail",
            text = text_s,
            kind = kind_s,
            level = level_s,
            vis = vis_s
        )
    } else {
        let names: Vec<&str> = about.iter().map(|(_, n)| n.as_str()).collect();
        steve_i18n::t!(
            "knowledge.draft.mem_detail_about",
            text = text_s,
            kind = kind_s,
            level = level_s,
            vis = vis_s,
            names = names.join(&steve_i18n::t!("knowledge.list_sep"))
        )
    };
    lines.insert(
        0,
        Change::new(steve_i18n::t!("knowledge.draft.new_mem"), "—", to),
    );
    let refs: Vec<&ObjRef> = about.iter().map(|(r, _)| r).collect();
    Ok((
        Some(json!({
            "op": OP_MEM_ADD, "kind": kind, "text": text, "level": level,
            "visibility": vis, "about": refs,
        })),
        lines,
    ))
}

/// `note.create`: one line “新建笔记 — <title>”.
fn plan_note(r: &mut impl steve_store::Read, viewer: &Viewer, op: &Value) -> ApiResult<Planned> {
    let body = op.get("body").and_then(text_of).unwrap_or_default();
    let title = op
        .get("title")
        .and_then(text_of)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| {
            body.lines()
                .map(|l| l.trim_start_matches('#').trim())
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .chars()
                .take(120)
                .collect()
        });
    if title.is_empty() || title.chars().count() > 120 || body.len() > 200_000 {
        return Ok((
            None,
            vec![Change::new(
                unclear(),
                "—",
                steve_i18n::t!("knowledge.draft.note_unclear"),
            )],
        ));
    }
    let (vis, level) = match scope_of(r, viewer, op)? {
        Ok(x) => x,
        Err(line) => return Ok((None, vec![line])),
    };
    let mut to = show(&title);
    if let Some(l) = level {
        to.push_str(&format!(" · {}", level_text(l)));
    }
    if let Some(v) = &vis {
        to.push_str(&format!(" · {}", vis_text(r, v)));
    }
    Ok((
        Some(json!({
            "op": OP_NOTE_CREATE, "title": title, "body": body,
            "visibility": vis, "level": level,
        })),
        vec![Change::new(
            steve_i18n::t!("knowledge.draft.new_note"),
            "—",
            to,
        )],
    ))
}

fn is_follow(s: &str) -> bool {
    matches!(s.trim(), "follow" | "跟随来源" | "跟随" | "null" | "默认")
}

/// `doc.patch`: the document by exact title among those the viewer sees; one line per field.
fn plan_doc(r: &mut impl steve_store::Read, viewer: &Viewer, op: &Value) -> ApiResult<Planned> {
    let title = op
        .get("doc")
        .or_else(|| op.get("title"))
        .and_then(text_of)
        .unwrap_or_default();
    if title.is_empty() {
        return Ok((
            None,
            vec![Change::new(
                unclear(),
                "—",
                steve_i18n::t!("knowledge.draft.which_doc"),
            )],
        ));
    }
    let f = DocFilter {
        q: Some(title.clone()),
        limit: 200,
        ..Default::default()
    };
    let docs: Vec<DocRow> = Documents(r)
        .docs_visible(viewer, &f)?
        .into_iter()
        .filter(|d| same(&d.title, &title))
        .collect();
    let d = match docs.as_slice() {
        [d] => d,
        [] => {
            return Ok((
                None,
                vec![Change::new(
                    unrecognized_said(&title),
                    "—",
                    steve_i18n::t!("knowledge.draft.no_such_doc"),
                )],
            ));
        }
        many => {
            return Ok((
                None,
                vec![Change::new(
                    unrecognized_said(&title),
                    "—",
                    steve_i18n::t!("knowledge.draft.doc_ambiguous", count = many.len()),
                )],
            ));
        }
    };
    let s = Documents(r)
        .source(&d.source_id)?
        .ok_or_else(|| ApiError::not_found("文档"))?;
    let mut set = Map::new();
    let mut lines = Vec::new();
    if let Some(said) = op
        .get("visibility")
        .and_then(text_of)
        .filter(|s| !s.is_empty())
    {
        let new = if is_follow(&said) {
            Some(None)
        } else {
            parse_vis(r, viewer, &said)?.map(Some)
        };
        match new {
            None => lines.push(unknown(Field::Visibility, &said)),
            Some(v) if v != d.visibility => {
                let to = match &v {
                    Some(v) => vis_text(r, v),
                    None => {
                        steve_i18n::t!("knowledge.draft.follow", label = vis_text(r, &s.visibility))
                    }
                };
                lines.push(Change::new(
                    steve_i18n::t!("knowledge.draft.doc_visibility", title = d.title),
                    vis_text(r, &d.eff_visibility(&s)),
                    to,
                ));
                set.insert("visibility".into(), json!(v));
            }
            Some(_) => {}
        }
    }
    plan_doc_level(d, &s, op, &mut set, &mut lines);
    if set.is_empty() {
        return Ok((None, lines));
    }
    Ok((
        Some(json!({ "op": OP_DOC_PATCH, "doc": d.id, "set": set })),
        lines,
    ))
}

fn plan_doc_level(
    d: &DocRow,
    s: &SourceRow,
    op: &Value,
    set: &mut Map<String, Value>,
    lines: &mut Vec<Change>,
) {
    if let Some(said) = op.get("level").and_then(text_of).filter(|s| !s.is_empty()) {
        let new = if is_follow(&said) {
            Some(None)
        } else {
            parse_level(&said).map(Some)
        };
        match new {
            None => lines.push(unknown(Field::Level, &said)),
            Some(l) if l != d.level => {
                let to = match l {
                    Some(l) => level_text(l),
                    None => steve_i18n::t!("knowledge.draft.follow", label = level_text(s.level)),
                };
                lines.push(Change::new(
                    steve_i18n::t!("knowledge.draft.doc_level", title = d.title),
                    level_text(d.eff_level(s)),
                    to,
                ));
                set.insert("level".into(), json!(l));
            }
            Some(_) => {}
        }
    }
}

// ---------------------------------------------------------------- creating operations

/// `kb.source.create {kind:"folder", path, name, visibility, level, include?, exclude?}`.
struct SourceCreateOp(Knowledge);

fn source_body(op: &Value) -> ApiResult<SourceBody> {
    serde_json::from_value(op.clone()).map_err(|_| ApiError::invalid("op"))
}

impl ChangeOp for SourceCreateOp {
    fn prepare(&self, op: &Value) -> ApiResult<Value> {
        // Probe the folder on the Node *before* opening the SQLite write transaction so the single
        // SQLite writer connection is never held across a Node RPC.
        let f = folder::check_new(&self.0, &source_body(op)?)?;
        serde_json::to_value(&f).map_err(|e| ApiError::Internal(e.to_string()))
    }

    fn prepare_async<'a>(
        &'a self,
        op: &'a Value,
    ) -> steve_modules::changes::BoxFuture<'a, ApiResult<Value>> {
        Box::pin(async move {
            // Native async probe *before* opening the SQLite write transaction: never holds a
            // blocking-pool thread or calls `block_in_place` while waiting on the Node link.
            let f = folder::check_new_async(&self.0, &source_body(op)?).await?;
            serde_json::to_value(&f).map_err(|e| ApiError::Internal(e.to_string()))
        })
    }

    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, _op: &Value) -> ApiResult<Value> {
        let f: folder::NewFolder = serde_json::from_value(cx.prepared())
            .map_err(|_| ApiError::Internal("source create op missing pre-probed folder".into()))?;
        let at = now();
        let s = {
            sources::ensure_builtin(w, cx.ws, cx.actor, at)?;
            let s = folder::insert_folder(w, cx.ws, cx.actor, &f, at)?;
            crate::state::emit_change(w, cx.ws, &s.id);
            s
        };
        cx.bind("source", json!(s.id));
        self.0.request_scan(&s.id);
        Ok(json!({ "id": s.id }))
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        _: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        let id = before["id"].as_str().unwrap_or("");
        if let Some(s) = Documents(w).source(id)?.filter(|s| s.workspace_id == cx.ws) {
            let owner = Caller {
                ws: cx.ws.into(),
                me: s.created_by,
            };
            folder::delete_tx(w, &owner, id)?;
            crate::state::emit_change(w, cx.ws, id);
        }
        Ok(())
    }
}

fn scope_arg<T: serde::de::DeserializeOwned>(op: &Value, key: &str) -> ApiResult<Option<T>> {
    match op.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|_| ApiError::invalid(key)),
    }
}

/// `kb.mem.add {kind, text, level, visibility, about:[{type,id}]}`: confirmed (the user said it).
struct MemAddOp;

fn check_about(c: &mut impl Read, cx: &OpCx, about: &[ObjRef]) -> ApiResult<()> {
    for a in about {
        if !References(c).exists(&Viewer::bare(cx.ws, cx.actor), a)? {
            return Err(ApiError::not_found(if a.kind == "bot" {
                "Bot"
            } else if a.kind == "project" {
                "项目"
            } else {
                "联系人"
            }));
        }
    }
    Ok(())
}

struct MemArgs {
    kind: String,
    text: String,
    level: Level,
    visibility: Visibility,
    about: Vec<ObjRef>,
}

fn mem_args(op: &Value) -> ApiResult<MemArgs> {
    let kind = op["kind"].as_str().unwrap_or("fact").to_string();
    let text = op["text"].as_str().unwrap_or("").trim().to_string();
    let about: Vec<ObjRef> = scope_arg(op, "about")?.unwrap_or_default();
    Check::new()
        .len("text", &text, 1, 2000)
        .one_of(
            "kind",
            &kind,
            &["fact", "decision", "preference", "rule", "event"],
        )
        .that("about", about.len() <= 10)
        .done()?;
    Ok(MemArgs {
        kind,
        text,
        level: scope_arg(op, "level")?.unwrap_or(Level::Conclusion),
        visibility: scope_arg(op, "visibility")?.unwrap_or(Visibility::Private),
        about,
    })
}

impl ChangeOp for MemAddOp {
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let a = mem_args(op)?;
        let m = {
            if !References(w).scope_exists(cx.ws, &a.visibility)? {
                return Err(ApiError::not_found("团队"));
            }
            check_about(w, cx, &a.about)?;
            let at = now();
            sources::ensure_builtin(w, cx.ws, cx.actor, at)?;
            let m = Memories(w).create(
                cx.ws,
                &NewMem {
                    kind: a.kind.clone(),
                    text: a.text,
                    source_type: "me".into(),
                    source_label: "你说的".into(),
                    visibility: a.visibility,
                    level: a.level,
                    status: "confirmed".into(),
                    writer: "me".into(),
                    created_by: cx.actor.into(),
                    about: a.about,
                    ..Default::default()
                },
            )?;
            sync::sync_mem(w, &m.id, at)?;
            w.audit(
                cx.ws,
                cx.actor,
                "mem.create",
                &m.id,
                &json!({ "kind": a.kind, "changeset": cx.changeset_id }),
            )?;
            m
        };
        cx.bind("mem", json!(m.id));
        Ok(json!({ "id": m.id }))
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        _: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        if let Some(id) = before["id"].as_str() {
            Memories(w).delete(id)?;
            sync::sync_mem(w, id, now())?;
            w.audit(
                cx.ws,
                cx.actor,
                "mem.delete",
                id,
                &json!({ "undo": cx.changeset_id }),
            )?;
        }
        Ok(())
    }
}

/// `kb.note.create {title, body, visibility?, level?}`.
struct NoteCreateOp;

impl ChangeOp for NoteCreateOp {
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let title = op["title"].as_str().unwrap_or("").trim();
        let body = op["body"].as_str().unwrap_or("");
        Check::new()
            .len("title", title, 1, 120)
            .len("body", body, 0, 200_000)
            .done()?;
        let visibility = scope_arg::<Visibility>(op, "visibility")?;
        let id = {
            if let Some(v) = &visibility
                && !References(w).scope_exists(cx.ws, v)?
            {
                return Err(ApiError::not_found("团队"));
            }
            let id = notes::create(
                w,
                cx.ws,
                cx.actor,
                &NewNote {
                    title: title.into(),
                    body: body.into(),
                    visibility,
                    level: scope_arg(op, "level")?,
                    about: vec![],
                },
                now(),
            )?;
            crate::state::emit_change(w, cx.ws, &id);
            id
        };
        cx.bind("note", json!(id));
        Ok(json!({ "id": id }))
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        _: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        if let Some(id) = before["id"].as_str()
            && Documents(w).doc(id)?.is_some()
        {
            index::delete_doc(w, id)?;
            w.audit(
                cx.ws,
                cx.actor,
                "kb_note.delete",
                id,
                &json!({ "undo": cx.changeset_id }),
            )?;
            crate::state::emit_change(w, cx.ws, id);
        }
        Ok(())
    }
}

/// `kb.doc.patch {doc, set:{visibility?: code|null, level?: code|null}}` (`null` = follow the source).
struct DocPatchOp;

/// Sets a document's own scope and rewrites its index rows; returns the scope it had.
fn set_doc_scope(tx: &mut W<'_>, cx: &OpCx, doc_id: &str, set: &Value) -> ApiResult<Value> {
    let viewer = Viewer::bare(cx.ws, cx.actor);
    let (d, s) = own_doc(tx, &viewer, doc_id, "文档")?;
    let vis: Option<Visibility> = match set.get("visibility") {
        None => d.visibility.clone(),
        Some(v) => scope_arg(&json!({ "v": v }), "v")?,
    };
    let level: Option<Level> = match set.get("level") {
        None => d.level,
        Some(v) => scope_arg(&json!({ "v": v }), "v")?,
    };
    if let Some(v) = &vis
        && !References(tx).scope_exists(cx.ws, v)?
    {
        return Err(ApiError::not_found("团队"));
    }
    let before = json!({ "visibility": d.visibility, "level": d.level });
    if vis != d.visibility || level != d.level {
        Documents(tx).set_doc_scope(&d.id, vis.as_ref(), level, now())?;
        let eff = vis.clone().unwrap_or_else(|| s.visibility.clone());
        index::rescope(tx, "chunk", &d.id, &eff, level.unwrap_or(s.level))?;
    }
    tx.audit(
        cx.ws,
        cx.actor,
        "kb_doc.patch",
        &d.id,
        &json!({ "visibility": vis, "level": level, "changeset": cx.changeset_id }),
    )?;
    crate::state::emit_change(tx, cx.ws, doc_id);
    Ok(before)
}

impl ChangeOp for DocPatchOp {
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let id = op["doc"].as_str().unwrap_or("");
        set_doc_scope(w, cx, id, &op["set"])
    }

    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        cx: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        let id = op["doc"].as_str().unwrap_or("");
        if Documents(w).doc(id)?.is_some() {
            set_doc_scope(w, cx, id, before)?;
        }
        Ok(())
    }
}
