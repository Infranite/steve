//! Source guard ensuring all Hub-admin (`users.role`) and Workspace-owner
//! (`workspace_members.role`) checks use canonical helpers instead of
//! handwritten `"owner"` comparisons or SQL role literals.

use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, Item, Lit, Meta, Token};

const ALLOW_FILES: &[&str] = &[
    "crates/steve-store/src/contract/user_rows.rs",
    "crates/steve-store/src/contract/workspaces.rs",
];

/// Non-account / non-workspace domain roles (IM space roles, calendar ACL roles, steward roles).
const NON_AUTHZ_ROLE_ALLOWLIST: &[&str] = &[
    "crates/steve-channels/src/disclosure.rs",
    "crates/steve-calendar/src/sync.rs",
    "crates/steve-modules/src/contacts/stewards.rs",
    "crates/steve-store/src/contract/channel_spaces/members.rs",
    "crates/steve-store/src/contract/steward_rows.rs",
];

fn workspace_crates_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .to_path_buf()
}

fn rel_path(crates_dir: &Path, file: &Path) -> String {
    let hub_rs = crates_dir.parent().unwrap_or(crates_dir);
    file.strip_prefix(hub_rs)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

fn production_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if matches!(
                name.as_ref(),
                "tests" | "testkit" | "fake" | "fixtures" | "migrations"
            ) {
                continue;
            }
            production_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            if name == "tests.rs"
                || name.ends_with("_tests.rs")
                || name.ends_with("_test.rs")
                || name == "testkit.rs"
                || name == "fake.rs"
            {
                continue;
            }
            out.push(path);
        }
    }
}

fn test_meta(meta: &Meta) -> bool {
    match meta {
        Meta::Path(p) => p.is_ident("test"),
        Meta::NameValue(n) if n.path.is_ident("feature") => {
            matches!(&n.value, Expr::Lit(l) if matches!(&l.lit, Lit::Str(s) if ["fake", "testkit"].contains(&s.value().as_str())))
        }
        Meta::List(l) => {
            let children = l
                .parse_args_with(syn::punctuated::Punctuated::<Meta, Token![,]>::parse_terminated)
                .unwrap_or_default();
            if l.path.is_ident("all") {
                children.iter().any(test_meta)
            } else if l.path.is_ident("any") {
                !children.is_empty() && children.iter().all(test_meta)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn test_attrs(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.path().is_ident("cfg") && a.parse_args::<Meta>().is_ok_and(|m| test_meta(&m)))
}

fn item_attrs(item: &Item) -> &[syn::Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn contains_owner_str(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(l) => matches!(&l.lit, Lit::Str(s) if s.value() == "owner"),
        Expr::Call(c) => {
            let is_some = matches!(&*c.func, Expr::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "Some"));
            is_some && c.args.len() == 1 && contains_owner_str(&c.args[0])
        }
        Expr::Group(g) => contains_owner_str(&g.expr),
        Expr::Paren(p) => contains_owner_str(&p.expr),
        _ => false,
    }
}

#[derive(Default)]
struct RoleLookupFinder {
    found: bool,
    mentions_role_key: bool,
}

impl<'ast> Visit<'ast> for RoleLookupFinder {
    fn visit_ident(&mut self, i: &'ast syn::Ident) {
        let s = i.to_string();
        if s == "role" || s == "UserRows" || s == "Members" || s == "members" {
            self.found = true;
        }
    }

    fn visit_lit_str(&mut self, l: &'ast syn::LitStr) {
        if l.value() == "role" {
            self.found = true;
            self.mentions_role_key = true;
        }
    }
}

fn expr_mentions_role_lookup(expr: &Expr) -> bool {
    let mut f = RoleLookupFinder::default();
    f.visit_expr(expr);
    f.found
}

fn expr_is_role_col(expr: &Expr) -> bool {
    let mut f = RoleLookupFinder::default();
    f.visit_expr(expr);
    f.mentions_role_key
}

fn has_raw_sql_owner_role(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let normalized: String = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    normalized.contains("role = 'owner'") || normalized.contains("role='owner'")
}

fn find_matching_lines(src: &str, needle: &str) -> String {
    let hits: Vec<String> = src
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("//")
                && line.contains(needle)
                && (line.contains("role")
                    || line.contains("Role")
                    || line.contains("UserRows")
                    || line.contains("Members")
                    || line.contains("members"))
        })
        .map(|(i, _)| (i + 1).to_string())
        .collect();
    if hits.is_empty() {
        "?".to_string()
    } else {
        hits.join(",")
    }
}

struct Visitor<'a> {
    rel: &'a str,
    src: &'a str,
    violations: Vec<String>,
}

impl Visitor<'_> {
    fn record(&mut self, reason: &str, needle: &str) {
        let lines = find_matching_lines(self.src, needle);
        self.violations.push(format!(
            "{} (lines {}): {reason}\n  \
             Use `steve_hub::api::is_hub_admin` / `steve_store::UserRows(..).is_hub_admin` / `steve_store::HUB_ADMIN_ROLE` for Hub admins,\n  \
             or `steve_store::Members::new(..).is_owner` / `steve_store::is_workspace_owner_role` / `steve_store::WORKSPACE_OWNER_ROLE` for workspace owners.",
            self.rel, lines
        ));
    }
}

impl<'ast> Visit<'ast> for Visitor<'_> {
    fn visit_attribute(&mut self, _attr: &'ast syn::Attribute) {}

    fn visit_item(&mut self, item: &'ast Item) {
        if test_attrs(item_attrs(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        if matches!(node.op, BinOp::Eq(_) | BinOp::Ne(_))
            && !NON_AUTHZ_ROLE_ALLOWLIST.contains(&self.rel)
        {
            let lhs_owner = contains_owner_str(&node.left);
            let rhs_owner = contains_owner_str(&node.right);
            if (lhs_owner && expr_mentions_role_lookup(&node.right))
                || (rhs_owner && expr_mentions_role_lookup(&node.left))
            {
                self.record("handwritten `\"owner\"` role comparison", "\"owner\"");
            }
        }
        visit::visit_expr_binary(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if !NON_AUTHZ_ROLE_ALLOWLIST.contains(&self.rel)
            && node.method == "eq"
            && node.args.len() == 1
        {
            let arg_is_owner = contains_owner_str(&node.args[0]) || {
                // Also catch `Expr::Constant("owner".into())`
                let mut has_owner = false;
                struct OwnerStr(bool);
                impl<'a> Visit<'a> for OwnerStr {
                    fn visit_lit_str(&mut self, l: &'a syn::LitStr) {
                        if l.value() == "owner" {
                            self.0 = true;
                        }
                    }
                }
                let mut o = OwnerStr(false);
                o.visit_expr(&node.args[0]);
                has_owner |= o.0;
                has_owner
            };
            if arg_is_owner
                && (expr_is_role_col(&node.receiver) || expr_mentions_role_lookup(&node.receiver))
            {
                self.record(
                    "handwritten SeaQuery `.eq(\"owner\")` role comparison",
                    "\"owner\"",
                );
            }
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let text = node.tokens.to_string();
        if !NON_AUTHZ_ROLE_ALLOWLIST.contains(&self.rel) && has_raw_sql_owner_role(&text) {
            self.record("handwritten SQL `role = 'owner'` inside macro", "'owner'");
        }
        visit::visit_macro(self, node);
    }

    fn visit_lit_str(&mut self, node: &'ast syn::LitStr) {
        let val = node.value();
        if !NON_AUTHZ_ROLE_ALLOWLIST.contains(&self.rel) && has_raw_sql_owner_role(&val) {
            self.record("handwritten SQL `role = 'owner'` string literal", "'owner'");
        }
        visit::visit_lit_str(self, node);
    }
}

#[test]
fn production_code_uses_canonical_hub_admin_and_workspace_owner_helpers() {
    let crates_dir = workspace_crates_dir();
    let mut files = Vec::new();
    production_rust_files(&crates_dir, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "expected production Rust files under crates/"
    );

    let mut violations = Vec::new();
    for path in files {
        let rel = rel_path(&crates_dir, &path);
        if ALLOW_FILES.contains(&rel.as_str()) {
            continue;
        }
        let Ok(src) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(file) = syn::parse_file(&src) else {
            continue;
        };
        let mut v = Visitor {
            rel: &rel,
            src: &src,
            violations: Vec::new(),
        };
        v.visit_file(&file);
        violations.extend(v.violations);
    }

    assert!(
        violations.is_empty(),
        "Found {} forbidden handwritten role literal check(s):\n{}",
        violations.len(),
        violations.join("\n")
    );
}
