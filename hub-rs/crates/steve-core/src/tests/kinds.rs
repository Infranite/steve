//! Item creation keeps at most one optional category (`kind`) without guessing.

use super::flows::kind_id;
use crate::orchestrator::{CreateItem, is_design_output_kind};
use crate::repo::WS;
use crate::testkit::Kit;

fn kinds_of(k: &Kit, item: &str) -> Vec<String> {
    let kinds = k.db().kinds(WS).unwrap();
    k.db()
        .tags_of_item(item)
        .unwrap()
        .iter()
        .filter_map(|t| kinds.iter().find(|x| &x.id == t).map(|x| x.name.clone()))
        .collect()
}

fn make(k: &Kit, title: &str, goal: &str, tags: Vec<String>) -> String {
    k.core
        .create_item(CreateItem {
            ws: WS.into(),
            goal: goal.into(),
            title: title.into(),
            tag_ids: tags,
            propose: true,
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap()
        .id
}

#[test]
fn an_item_made_without_a_category_stays_uncategorized_and_never_takes_two() {
    let k = Kit::new();
    let web = k
        .db()
        .tag_create(WS, "前端", "domain", "界面", "user")
        .unwrap()
        .id;
    // nobody named one (a flow, a mail rule, a channel bot): stays uncategorized (no guessed feat)
    let a = make(&k, "修复登录失败", "点登录没反应", vec![web.clone()]);
    assert_eq!(kinds_of(&k, &a), Vec::<String>::new());
    assert_eq!(k.db().tags_of_item(&a).unwrap(), [web]);
    assert!(!k.timeline_texts(&a)[0].contains("按目标归为"));
    // two named: the first stays; a tag of another workspace or none at all is dropped
    let (doc, ops) = (kind_id(&k, "doc"), kind_id(&k, "ops"));
    let b = make(&k, "x", "y", vec![doc.clone(), "tag_ghost".into(), ops]);
    assert_eq!(k.db().tags_of_item(&b).unwrap(), [doc]);
}

#[test]
fn an_optional_delivery_name_collision_does_not_block_item_creation() {
    let k = Kit::new();
    let report = k.db().tag_by_name(WS, "报告").unwrap().unwrap();
    k.db()
        .tag_patch(
            &report.id,
            &steve_store::TagPatch {
                cat: Some("domain".into()),
                description: Some("user report".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let item = make(&k, "调研报告", "分析结论", vec![]);
    assert_eq!(kinds_of(&k, &item), Vec::<String>::new());
    assert!(!k.db().tags_of_item(&item).unwrap().contains(&report.id));
    let kept = k.db().tag(&report.id).unwrap().unwrap();
    assert_eq!(kept.cat, "domain");
    assert_eq!(kept.description, "user report");
}

#[test]
fn design_gate_matches_canonical_design_plan_report_without_explanation_false_positive() {
    for kind in [
        "design",
        "plan",
        "report",
        "设计",
        "方案",
        "报告",
        "调研报告",
    ] {
        assert!(is_design_output_kind(kind), "expected design kind: {kind}");
    }
    for kind in ["explanation", "commit", "branch", "file"] {
        assert!(
            !is_design_output_kind(kind),
            "unexpected design kind: {kind}"
        );
    }
}
