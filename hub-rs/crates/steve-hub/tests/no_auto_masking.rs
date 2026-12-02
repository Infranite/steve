//! Guards against automatic heuristic masking/redaction creeping back into Rust production code.
//!
//! Policy (commit 01090197f and 2026-12-02 reaffirmation):
//! - Allowed: length truncation (`bound_chars`, `slim::ev_out` UTF-16 cutting), exact-value masking
//!   of Steve's own managed vault/injected secrets (if ever added, allowlist that single vault
//!   module explicitly below), sandbox path hiding (`steve-confine`), and owner/scope authorization.
//! - Forbidden: `[REDACTED]` placeholders, regex-based secret guessing (PEM/Bearer/token prefixes/
//!   key=value secret alternations), and keyword lists guessing whether arbitrary identifiers hold
//!   secrets.

use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};
use syn::{Expr, Item, Lit, Meta, Token};

/// Explicit allowlist reserved strictly for exact-value masking of Steve's own managed vault
/// secrets (never regex or keyword guessing). Empty today because vault secret fields stay `None`
/// in API responses until explicitly revealed via passkey/auth.
const EXACT_VAULT_MASK_ALLOWLIST: &[&str] = &[];

const SECRET_KEYWORD_WORDS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "APIKEY",
    "API_KEY",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTHORIZATION",
    "BEARER",
    "JWT",
    "OAUTH",
    "ACCESS_TOKEN",
    "REFRESH_TOKEN",
    "CLIENT_SECRET",
    "PRIVATE_KEY",
];

fn workspace_crates_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .to_path_buf()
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
            if matches!(name.as_ref(), "tests" | "testkit" | "fake" | "fixtures") {
                continue;
            }
            production_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            if name == "tests.rs"
                || name.ends_with("_tests.rs")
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

fn looks_like_secret_guessing_regex(pattern: &str) -> Option<&'static str> {
    let lower = pattern.to_ascii_lowercase();
    if lower.contains("begin") && lower.contains("private key") {
        return Some("PEM private-key redaction regex");
    }
    if lower.contains("bearer") && lower.contains("basic") {
        return Some("Authorization Bearer/Basic redaction regex");
    }
    let prefix_hits = ["sk-", "ghp_", "gh[pousr]_", "github_pat_", "xox[", "aiza"]
        .iter()
        .filter(|p| lower.contains(**p))
        .count();
    if prefix_hits >= 2 {
        return Some("token-prefix secret-guessing regex");
    }
    let kv_hits = [
        "api[_-]?key",
        "api_key",
        "access[_-]?token",
        "refresh[_-]?token",
        "secret[_-]?key",
        "client[_-]?secret",
        "password",
        "passwd",
        "authorization",
    ]
    .iter()
    .filter(|k| lower.contains(**k))
    .count();
    if kv_hits >= 2 {
        return Some("key/value credential-guessing regex");
    }
    None
}

fn extract_str_lit(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(l) => match &l.lit {
            Lit::Str(s) => Some(s.value()),
            _ => None,
        },
        Expr::Group(g) => extract_str_lit(&g.expr),
        Expr::Paren(p) => extract_str_lit(&p.expr),
        _ => None,
    }
}

fn is_regex_ctor(func: &Expr) -> bool {
    let Expr::Path(p) = func else {
        return false;
    };
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    matches!(
        segs.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        [.., "Regex", "new"] | [.., "RegexBuilder", "new"]
    )
}

struct Scanner {
    rel: String,
    violations: Vec<String>,
}

impl Scanner {
    fn check_literal_for_redacted(&mut self, value: &str) {
        if value.to_ascii_lowercase().contains("[redacted]") {
            self.violations.push(format!(
                "{}: forbidden [REDACTED] placeholder literal {:?}",
                self.rel, value
            ));
        }
    }

    fn check_macro_tokens_for_redacted(&mut self, mac: &syn::Macro) {
        let text = mac.tokens.to_string();
        if text.to_ascii_lowercase().contains("[redacted]") {
            self.violations.push(format!(
                "{}: forbidden [REDACTED] literal inside macro: {text}",
                self.rel
            ));
        }
    }
}

impl<'ast> Visit<'ast> for Scanner {
    fn visit_attribute(&mut self, _attr: &'ast syn::Attribute) {}

    fn visit_item(&mut self, item: &'ast Item) {
        if test_attrs(item_attrs(item)) {
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
        self.check_literal_for_redacted(&lit.value());
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.check_macro_tokens_for_redacted(mac);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if is_regex_ctor(&call.func)
            && let Some(first) = call.args.first()
            && let Some(pattern) = extract_str_lit(first)
            && let Some(kind) = looks_like_secret_guessing_regex(&pattern)
        {
            self.violations
                .push(format!("{}: forbidden {kind}", self.rel));
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_array(&mut self, arr: &'ast syn::ExprArray) {
        let mut matched: Vec<String> = Vec::new();
        for elem in &arr.elems {
            if let Some(s) = extract_str_lit(elem) {
                let upper = s.trim().to_ascii_uppercase();
                if SECRET_KEYWORD_WORDS.contains(&upper.as_str()) && !matched.contains(&upper) {
                    matched.push(upper);
                }
            }
        }
        if matched.len() >= 3 {
            self.violations.push(format!(
                "{}: forbidden secret-guessing keyword list ({})",
                self.rel,
                matched.join(", ")
            ));
        }
        visit::visit_expr_array(self, arr);
    }
}

fn scan_source(rel: &str, src: &str) -> Vec<String> {
    let ast = syn::parse_file(src).unwrap_or_else(|e| panic!("{rel}: parse failed: {e}"));
    let mut scanner = Scanner {
        rel: rel.to_string(),
        violations: Vec::new(),
    };
    scanner.visit_file(&ast);
    scanner.violations
}

#[test]
fn no_automatic_masking_or_secret_guessing_in_rust_production_code() {
    let crates_dir = workspace_crates_dir();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)
        .expect("read crates dir")
        .flatten()
    {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            production_rust_files(&src_dir, &mut files);
        }
    }
    files.sort();
    assert!(!files.is_empty(), "expected workspace Rust source files");

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&crates_dir)
            .expect("under crates")
            .to_string_lossy()
            .replace('\\', "/");
        if EXACT_VAULT_MASK_ALLOWLIST.contains(&rel.as_str()) {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("read rust source");
        violations.extend(scan_source(&rel, &src));
    }

    assert!(
        violations.is_empty(),
        "Automatic content masking / secret-guessing is forbidden (use length truncation or exact-value vault masking only):\n{}",
        violations.join("\n")
    );
}

#[test]
fn guard_catches_redacted_literals_secret_regexes_and_keyword_lists_while_ignoring_tests() {
    let bad = r#"
        use regex::Regex;
        const PLACEHOLDER: &str = "[REDACTED]";
        fn mask(s: &str) -> String {
            let _a = Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----").unwrap();
            let _b = Regex::new(r"(?i)\b(Bearer|Basic)\s+\S+").unwrap();
            let _c = Regex::new(r"\b(?:sk-[A-Za-z0-9]+|ghp_[A-Za-z0-9]+)\b").unwrap();
            let _d = Regex::new(r"(?i)\b(api_key|password|access_token)=").unwrap();
            let _words = ["TOKEN", "SECRET", "PASSWORD"];
            format!("masked: [REDACTED] {s}")
        }
        #[cfg(test)]
        mod tests {
            #[test]
            fn ok_in_tests() {
                let _ = "[REDACTED]";
                let _words = ["TOKEN", "SECRET", "PASSWORD"];
            }
        }
    "#;
    let hits = scan_source("fixture.rs", bad);
    assert!(
        hits.iter()
            .any(|h| h.contains("forbidden [REDACTED] placeholder")),
        "{hits:?}"
    );
    assert!(
        hits.iter().any(|h| h.contains("literal inside macro")),
        "{hits:?}"
    );
    assert!(
        hits.iter().any(|h| h.contains("PEM private-key")),
        "{hits:?}"
    );
    assert!(hits.iter().any(|h| h.contains("Bearer/Basic")), "{hits:?}");
    assert!(hits.iter().any(|h| h.contains("token-prefix")), "{hits:?}");
    assert!(
        hits.iter()
            .any(|h| h.contains("key/value credential-guessing")),
        "{hits:?}"
    );
    assert!(
        hits.iter()
            .any(|h| h.contains("secret-guessing keyword list")),
        "{hits:?}"
    );
    // Ensure #[cfg(test)] items were not reported.
    assert_eq!(hits.len(), 7, "{hits:?}");

    let clean = r#"
        /// Comments mentioning [REDACTED] or Bearer/Basic are ignored.
        pub fn bound_chars(raw: &str, max_chars: usize) -> String {
            raw.chars().take(max_chars).collect()
        }
    "#;
    assert!(scan_source("clean.rs", clean).is_empty());
}
