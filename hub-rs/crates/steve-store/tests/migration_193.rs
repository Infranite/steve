use rusqlite::{Connection, params};
use steve_store::{DecisionRows, NewDecision, NoPublisher, Store, Views, db};
use steve_types::{
    CardOption, CardSource, CardSourceKind, DecisionCard, ValidationProfile, validate_card,
};

const WS: &str = steve_store::WS;

#[test]
fn migration_193_adds_decisions_card_column_and_round_trips_structured_card() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("ALTER TABLE decisions ADD COLUMN card TEXT"))
        .expect("193.sql migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");

    {
        db::testkit::migrate_to(&path, idx).unwrap();
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO workspaces(id, name, created) VALUES (?1, 'W', 1)",
            [WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO decisions(id, workspace_id, kind, subject_type, subject_id, question, draft, options, status, requested_by, created)
             VALUES ('dec_pre', ?1, 'approve', 'action', 'act_1', 'Ship build?', 'details', '[\"yes\",\"no\"]', 'open', 'steve', 100)",
            params![WS],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();

    // Existing upgraded row with card IS NULL projects a valid synthesized DecisionCard.
    let pre_view = store
        .read(|r| r.decision_views().of(WS, &["dec_pre".to_string()]))
        .unwrap();
    assert_eq!(pre_view.len(), 1);
    assert_eq!(
        validate_card(&pre_view[0].card, ValidationProfile::SystemBuilt),
        Ok(())
    );

    // Newly opened decision persists and reads back its validated DecisionCard verbatim.
    let explicit = DecisionCard {
        title: "将修复步骤存成通用技能？".into(),
        impact: "同意后，后续同类任务会直接按这 2 步排查".into(),
        body: "1. 先复现偶发超时\n2. 改用条件唤醒替代固定等待".into(),
        sources: vec![CardSource {
            kind: CardSourceKind::Item,
            label: "事项 ST-1".into(),
            href: Some("#/items/ST-1".into()),
        }],
        options: vec![
            CardOption {
                id: "yes".into(),
                label: "存成技能".into(),
                effect: "写入通用手册，后续项目助手直接复用".into(),
                recommended: true,
            },
            CardOption {
                id: "no".into(),
                label: "暂不保存".into(),
                effect: "忽略这条建议，不改动通用手册".into(),
                recommended: false,
            },
        ],
        terms: vec![],
        allow_free_text: false,
        fallback_used: false,
    };
    let created = store
        .write(|tx| {
            DecisionRows(tx).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "confirm".into(),
                subject_type: "agents_proposal".into(),
                subject_id: "prop_1".into(),
                question: explicit.title.clone(),
                options: Some(vec!["yes".into(), "no".into()]),
                requested_by: "steve".into(),
                card: Some(explicit.clone()),
                ..Default::default()
            })
        })
        .unwrap();
    assert_eq!(created.card.as_ref(), Some(&explicit));

    let fetched = store
        .read(|r| r.decision_views().of(WS, std::slice::from_ref(&created.id)))
        .unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].card, explicit);
}
