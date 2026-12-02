//! The crate graph has two inventories: reviewed target edges and debt edges with a removal owner.
//! Both use one-way ratchets: new or growing edges always fail, while removals pass without editing
//! baselines and can be tightened on `main` (`STEVE_GUARD_BLESS=1` tightens debt; target edits are explicit).

#[path = "support/ratchet.rs"]
mod ratchet;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const LIST: &str = "tests/layering.txt";

fn found() -> BTreeSet<String> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
        .expect("cargo metadata");
    assert!(
        out.status.success(),
        "cargo metadata: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).expect("metadata JSON");
    for package in meta["packages"].as_array().expect("packages") {
        let name = package["name"].as_str().expect("package name");
        let deps = package["dependencies"].as_array().expect("dependencies");
        // The Node process owns a separate local execution journal.
        if !matches!(name, "steve-store" | "steve-store-sqlite" | "steve-node") {
            assert!(
                deps.iter().all(|dep| dep["name"] != "rusqlite"),
                "{name} must use the Store contract for Hub data"
            );
        }
        // Only the sandboxed workflow JS engine (and the legacy automation flow script node) may
        // depend directly on rquickjs; Hub parent code runs JS exclusively via --workflow-step.
        if !matches!(name, "steve-workflow-js" | "steve-flow") {
            assert!(
                deps.iter().all(|dep| dep["name"] != "rquickjs"),
                "{name} must not depend directly on rquickjs; isolate JS execution in steve-workflow-js"
            );
        }
    }
    collect_edges(&meta)
}

fn is_production_dep(dep: &serde_json::Value) -> bool {
    dep["kind"].as_str() != Some("dev")
}

fn collect_edges(meta: &serde_json::Value) -> BTreeSet<String> {
    let packages = meta["packages"].as_array().expect("packages");
    let members: BTreeSet<&str> = packages.iter().filter_map(|p| p["name"].as_str()).collect();
    let mut lines = BTreeSet::new();
    for p in packages {
        let name = p["name"].as_str().expect("package name");
        for d in p["dependencies"].as_array().into_iter().flatten() {
            let dep = d["name"].as_str().expect("dependency name");
            if !is_production_dep(d) {
                continue;
            }
            if dep == "rusqlite" {
                lines.insert(format!("rusqlite {name}"));
            }
            if members.contains(dep) {
                lines.insert(format!("edge {name} {dep}"));
            }
        }
    }
    lines
}

const DEBT: &str = "tests/layering_debt.txt";
const DEBT_HEADER: &str = "# Edges to remove; only this segment ratchets.\n# removal wave<TAB>responsible group<TAB>edge-or-rusqlite key<TAB>count\n# c1 awaits context ownership at wave-4 C1; wave is the edge removal deadline.\n# g0/g2/g4 rows have active owners; g2 owns the storage facade retirement.\n# STEVE_GUARD_BLESS=1 rewrites after removals; new or growing edges always fail.\n";

fn partition(
    now: BTreeSet<String>,
    target: &ratchet::Counts,
    debt: &ratchet::Counts,
) -> (ratchet::Counts, ratchet::Counts) {
    let mut owners = std::collections::BTreeMap::new();
    for (key, count) in debt {
        assert!(
            *count == 1 && key[0].starts_with('w') && (key[1] == "c1" || key[1].starts_with('g')),
            "invalid debt: {key:?}"
        );
        assert!(
            !target.contains_key(&vec![key[2].clone()]),
            "edge in both segments: {key:?}"
        );
        assert!(
            owners.insert(key[2].clone(), key.clone()).is_none(),
            "duplicate debt edge: {key:?}"
        );
    }
    assert!(
        target.values().all(|n| *n == 1),
        "target edges must have count 1"
    );
    let mut target_now = ratchet::Counts::new();
    let mut debt_now = ratchet::Counts::new();
    for edge in now {
        let key = vec![edge.clone()];
        if target.contains_key(&key) {
            target_now.insert(key, 1);
        } else {
            debt_now.insert(
                owners
                    .get(&edge)
                    .cloned()
                    .unwrap_or_else(|| vec!["unassigned".into(), "unassigned".into(), edge]),
                1,
            );
        }
    }
    (target_now, debt_now)
}

fn debt_counts(debt: &ratchet::Counts) -> (usize, usize) {
    let pending = debt.keys().filter(|key| key[1] == "c1").count();
    (debt.len() - pending, pending)
}

#[test]
fn the_crate_graph_only_loses_edges() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = ratchet::read(&root.join(LIST), 1);
    let debt = ratchet::read(&root.join(DEBT), 3);
    let (target_now, debt_now) = partition(found(), &target, &debt);
    let (assigned, pending) = debt_counts(&debt_now);
    eprintln!(
        "layering: target {} edges; debt {} (assigned {assigned}, C1 awaiting {pending})",
        target_now.len(),
        debt_now.len(),
    );
    let problems = ratchet::growth_with(
        &target_now,
        &target,
        "review the target architecture",
        |key| key.join(" "),
    );
    assert!(
        problems.is_empty(),
        "target architecture grew; edit layering.txt explicitly:\n{}",
        problems.join("\n")
    );
    let shrunk_target = ratchet::reductions(&target_now, &target);
    if !shrunk_target.is_empty() {
        eprintln!(
            "layering: {} target edge(s) can be removed from layering.txt on main",
            shrunk_target.len()
        );
    }
    ratchet::check(
        debt_now,
        &root.join(DEBT),
        3,
        DEBT_HEADER,
        "depend on a lower layer contract; SQL belongs to steve-store-sqlite",
    );
}

#[test]
fn target_and_debt_are_disjoint_and_ratchet_allows_shrink_only() {
    let target = ratchet::Counts::from([(vec!["edge app contract".into()], 1)]);
    let debt_key = vec!["w4".into(), "g0".into(), "edge app other".into()];
    let debt = ratchet::Counts::from([(debt_key.clone(), 1)]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("debt.txt");
    ratchet::check_at(debt.clone(), &file, 3, "", "fix", ratchet::Mode::Init);
    let (actual_target, shrunk_debt) =
        partition(BTreeSet::from(["edge app contract".into()]), &target, &debt);
    assert_eq!(actual_target, target);
    assert!(shrunk_debt.is_empty());
    // Reduction passes Check without modifying the baseline, and Bless tightens the file.
    ratchet::check_at(
        shrunk_debt.clone(),
        &file,
        3,
        "",
        "fix",
        ratchet::Mode::Check,
    );
    assert_eq!(ratchet::read(&file, 3), debt);
    ratchet::check_at(shrunk_debt, &file, 3, "", "fix", ratchet::Mode::Bless);
    assert!(ratchet::read(&file, 3).is_empty());
    let (gone_target, new_debt) =
        partition(BTreeSet::from(["edge app new".into()]), &target, &debt);
    assert!(
        ratchet::growth_with(&gone_target, &target, "review target", |k| k.join(" ")).is_empty()
    );
    assert!(!ratchet::reductions(&gone_target, &target).is_empty());
    assert!(!ratchet::growth(&new_debt, &debt).is_empty());
    for mode in [ratchet::Mode::Check, ratchet::Mode::Bless] {
        assert!(
            std::panic::catch_unwind(|| ratchet::check_at(
                new_debt.clone(),
                &file,
                3,
                "",
                "fix",
                mode,
            ))
            .is_err()
        );
    }
    assert!(
        std::panic::catch_unwind(|| partition(
            BTreeSet::new(),
            &target,
            &ratchet::Counts::from([(
                vec!["w4".into(), "g0".into(), "edge app contract".into()],
                1
            )])
        ))
        .is_err()
    );
}

#[test]
fn c1_debt_is_not_reported_as_an_assigned_group() {
    let target = ratchet::Counts::new();
    let debt = ratchet::Counts::from([
        (vec!["w3".into(), "g4".into(), "edge app node".into()], 1),
        (vec!["w4".into(), "c1".into(), "edge app other".into()], 1),
    ]);
    let (_, actual) = partition(
        BTreeSet::from(["edge app node".into(), "edge app other".into()]),
        &target,
        &debt,
    );
    assert_eq!(actual, debt);
    assert_eq!(debt_counts(&actual), (1, 1));
}

fn metadata_with_deps(dependencies: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"packages": [
        {"name": "app", "dependencies": dependencies},
        {"name": "contract", "dependencies": []}
    ]})
}

#[test]
fn only_explicit_dev_dependencies_are_exempt_for_both_rules() {
    for scope in [
        serde_json::json!({"kind": null}),
        serde_json::json!({}),
        serde_json::json!({"kind": null, "optional": true}),
        serde_json::json!({"kind": null, "target": "cfg(unix)"}),
        serde_json::json!({"kind": "build"}),
        serde_json::json!({"kind": "future"}),
        serde_json::json!({"kind": 1}),
        serde_json::json!({"kind": true}),
    ] {
        let dependencies = ["rusqlite", "contract"]
            .into_iter()
            .map(|name| {
                let mut dep = scope.clone();
                dep["name"] = name.into();
                dep
            })
            .collect();
        assert_eq!(
            collect_edges(&metadata_with_deps(dependencies)),
            BTreeSet::from(["rusqlite app".into(), "edge app contract".into()]),
            "production scope: {scope}"
        );
    }
}

#[test]
fn dev_duplicates_never_hide_normal_or_build_dependencies() {
    for kind in [serde_json::Value::Null, serde_json::json!("build")] {
        for dev_first in [true, false] {
            let mut dependencies = Vec::new();
            for name in ["rusqlite", "contract"] {
                let mut pair = vec![
                    serde_json::json!({"name": name, "kind": "dev"}),
                    serde_json::json!({"name": name, "kind": kind}),
                ];
                if !dev_first {
                    pair.reverse();
                }
                dependencies.extend(pair);
            }
            assert_eq!(
                collect_edges(&metadata_with_deps(dependencies)),
                BTreeSet::from(["rusqlite app".into(), "edge app contract".into()]),
                "kind: {kind}, dev first: {dev_first}"
            );
        }
    }
}

#[test]
fn dev_only_rusqlite_and_workspace_edges_are_exempt() {
    let meta = metadata_with_deps(vec![
        serde_json::json!({"name": "rusqlite", "kind": "dev"}),
        serde_json::json!({"name": "contract", "kind": "dev"}),
    ]);
    assert!(collect_edges(&meta).is_empty());
}

#[test]
fn the_store_exposes_only_contract_transactions() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let retired_methods =
        regex::Regex::new(r"\bfn\s+(legacy|transaction|atomic|with_conn|reader)\s*(?:<|\()")
            .unwrap();
    let retired_types = regex::Regex::new(r"\b(struct|enum|type)\s+Tx\b").unwrap();
    for name in ["lib.rs", "tx.rs", "contract/mod.rs"] {
        let path = crates.join("steve-store/src").join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !retired_methods.is_match(&text)
                && !retired_types.is_match(&text)
                && !text.contains("type Target = Connection"),
            "retired Store entry point in {}",
            path.display()
        );
    }

    let calls =
        regex::Regex::new(r"\.\s*legacy\s*\(|\bTx\s*::\s*write\b|\bsteve_store\s*::\s*Tx\b")
            .unwrap();
    let fixture_calls =
        regex::Regex::new(r"\b(?:fixture_(?:read|write)|sqlite_writer)\s*\(").unwrap();
    let storage = crates.join("steve-store");
    let mut paths: Vec<PathBuf> = vec![crates];
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(
                std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            assert!(
                !calls.is_match(&source),
                "retired Store call in {}",
                path.display()
            );
            assert!(
                path.starts_with(&storage) || !fixture_calls.is_match(&source),
                "SQLite engine fixture used outside Store in {}",
                path.display()
            );
        }
    }
}

#[test]
fn hub_uses_workflow_js_only_in_the_subprocess_entrypoint() {
    let hub_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let allowed = hub_src.join("workflow_step.rs");
    let mut paths: Vec<PathBuf> = vec![hub_src];
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(
                std::fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if path.extension().is_some_and(|ext| ext == "rs") && path != allowed {
            let source = std::fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains("steve_workflow_js"),
                "Hub code outside workflow_step.rs must not invoke steve_workflow_js directly: {}",
                path.display()
            );
        }
    }
}
