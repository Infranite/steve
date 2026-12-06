use std::{fs, path::Path};

fn collect_crate_src_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_crate_src_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn mail_thread_href_matches_web_router_contract() {
    let href = steve_types::routes::mail_thread_href("mt_42");
    assert_eq!(href, "#/mail/t/mt_42");

    let segments: Vec<&str> = href.strip_prefix("#/").unwrap().split('/').collect();
    assert_eq!(segments, ["mail", "t", "mt_42"]);

    let web_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../web/src");
    let app_tsx = fs::read_to_string(web_src.join("App.tsx")).unwrap();
    assert!(
        app_tsx.contains(
            r#"a === "mail" || a.startsWith("mail?") ? (b === "t" && c ? <ThreadView key={c} id={c} /> : <MailView />)"#
        ),
        "web/src/App.tsx mail thread route changed; update steve_types::routes::mail_thread_href"
    );

    let list_tsx = fs::read_to_string(web_src.join("mail/list.tsx")).unwrap();
    let expected_go = format!("go(\"{}\"", steve_types::routes::MAIL_THREAD_HREF_PREFIX);
    assert!(
        list_tsx.contains(&expected_go),
        "web/src/mail/list.tsx does not navigate using `{}`",
        steve_types::routes::MAIL_THREAD_HREF_PREFIX
    );

    let thread_tsx = fs::read_to_string(web_src.join("mail/thread.tsx")).unwrap();
    let first_line = thread_tsx.lines().next().unwrap_or("");
    assert!(
        first_line.contains("#/mail/t/:id"),
        "web/src/mail/thread.tsx header changed: {first_line}"
    );
}

#[test]
fn no_duplicate_mail_thread_href_literals_in_hub_src() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let canonical =
        fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/routes.rs")).unwrap();

    let mut violations = Vec::new();
    let mut crate_dirs: Vec<_> = fs::read_dir(&crates_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_dir())
        .collect();
    crate_dirs.sort();

    for crate_dir in crate_dirs {
        let src_dir = crate_dir.join("src");
        if !src_dir.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        collect_crate_src_files(&src_dir, &mut files);
        files.sort();
        for file in files {
            if fs::canonicalize(&file).ok().as_ref() == Some(&canonical) {
                continue;
            }
            let content = fs::read_to_string(&file).unwrap();
            for (idx, line) in content.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                if line.contains("\"#/mail/") {
                    violations.push(format!("{}:{}: {}", file.display(), idx + 1, line.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Use steve_types::routes::mail_thread_href instead of literal `#/mail/...` routes:\n{}",
        violations.join("\n")
    );
}
