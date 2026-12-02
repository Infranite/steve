use super::*;

/// Builds a v2 directory library containing `echo` with one or more versions (latest first) plus
/// an unsupported `later` plugin. Returns the library directory.
fn library_with_versions(root: &Path, name: &str, versions: &[(&str, &[u8])]) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    let mut ver_entries = Vec::new();
    for (ver, script) in versions {
        let archive = format!("dist/echo-{ver}.tar.gz");
        let sha = install::tests::archive(
            &dir.join(&archive),
            &[
                ("bin/echo", 0o755, script),
                ("VERSION", 0o644, ver.as_bytes()),
            ],
        );
        let size_bytes = std::fs::metadata(dir.join(&archive)).unwrap().len();
        let mut artifacts = serde_json::Map::new();
        artifacts.insert(
            env!("STEVE_BUILD_TARGET").into(),
            json!({"url": archive, "sha256": sha, "size_bytes": size_bytes}),
        );
        ver_entries.push(json!({
            "version": ver,
            "released_at": 1796140800000u64,
            "protocol": index::PROVIDER_PROTOCOL,
            "entry": "bin/echo",
            "changelog": {"en": format!("Release {ver}"), "zh-CN": format!("版本 {ver}")},
            "config": [
                {"key": "address", "label": "Address"},
                {"key": "token", "label": "Token", "secret": true},
                {"key": "note", "label": "Note", "required": false}
            ],
            "artifacts": artifacts,
        }));
    }
    let latest = versions[0].0;
    let index = json!({
        "store": index::STORE_FORMAT,
        "name": {"en": "Test library", "zh-CN": "测试库"},
        "updated_at": 1796140800000u64,
        "plugins": [{
            "id": "echo",
            "kind": index::KIND_PROVIDER,
            "platform": "example",
            "platform_name": {"en": "Example", "zh-CN": "示例"},
            "identities": ["self"],
            "name": "Echo",
            "summary": "Says it back",
            "capabilities": [
                {"id": "im.receive", "risk": "read"},
                {"id": "im.send", "risk": "act_as_user"}
            ],
            "latest": latest,
            "versions": ver_entries,
        }, {
            "id": "later",
            "kind": "tool",
            "name": "Later",
            "summary": "From a newer Steve",
            "latest": "1.0.0",
            "versions": [{
                "version": "1.0.0",
                "protocol": 1,
                "entry": "bin/later",
            }],
        }]
    });
    std::fs::write(
        dir.join(index::INDEX_FILE),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    dir
}

/// Convenience helper for a single-version v2 directory library named `library`.
fn library(root: &Path, version: &str) -> PathBuf {
    library_with_versions(root, "library", &[(version, b"#!/bin/sh\ncat\n")])
}

fn who() -> Caller {
    Caller {
        ws: "default".into(),
        me: "u1".into(),
    }
}

fn test_store(root: &Path) -> steve_store::Store {
    let store =
        steve_store::Store::open(root.join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    store
}

fn test_vault(root: &Path, store: &steve_store::Store) -> steve_modules::vault::Vault {
    use steve_modules::vault::Vault;
    use steve_modules::vault::keystore::FileKeyStore;
    Vault::new(
        store.clone(),
        Arc::new(FileKeyStore::open(root.join("vault-keys")).unwrap()),
    )
}

fn audit_entries(store: &steve_store::Store, ws: &str) -> Vec<steve_store::AuditEntry> {
    let mut entries = store.audit_page(ws, "u1", None, 200).unwrap().entries;
    entries.reverse();
    entries
}

#[tokio::test]
async fn a_new_installation_lists_the_official_library_without_reading_it() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let p = Plugins::new(home.path(), None, store.clone(), vault.clone()).unwrap();
    let v = p.list(&who(), true).unwrap();
    let stores = v["stores"].as_array().unwrap();
    assert_eq!(stores.len(), 1, "{v}");
    assert_eq!(stores[0]["id"], "infranite-steve-extensions");
    assert_eq!(stores[0]["address"], OFFICIAL_LIBRARY);
    assert_eq!(stores[0]["official"], true);
    assert_eq!(stores[0]["private"], false);
    assert!(stores[0]["checked"].is_null() && stores[0]["plugins"].as_array().unwrap().is_empty());
    assert_eq!(v["target"], env!("STEVE_BUILD_TARGET"));
    // nothing was written: the list is still the default one
    assert!(!home.path().join("plugins").exists());

    let none = Plugins::new(
        home.path(),
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    assert!(none.stores().unwrap().is_empty());
    let other = Plugins::new(home.path(), Some("someone/plugins".into()), store, vault).unwrap();
    assert_eq!(
        other.stores().unwrap()[0].address,
        "https://github.com/someone/plugins"
    );
}

#[tokio::test]
async fn a_library_is_added_installed_from_upgraded_rolled_back_and_removed() {
    let home = tempfile::tempdir().unwrap();
    let dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    let caller = who();

    // an address without an index is not added (and leaves no audit entry)
    let e = p
        .add_store(&caller, home.path().to_str().unwrap(), None)
        .await
        .unwrap_err();
    assert!(matches!(e, Refused::Rule(400, _)), "{e:?}");
    assert!(p.stores().unwrap().is_empty());
    assert!(audit_entries(&store, &caller.ws).is_empty());

    let rec = p
        .add_store(&caller, dir.to_str().unwrap(), None)
        .await
        .unwrap();
    assert_eq!(rec.id, "library");
    let twice = p
        .add_store(&caller, &format!("{}/", dir.display()), None)
        .await
        .unwrap_err();
    assert!(matches!(twice, Refused::Rule(409, _)), "{twice:?}");

    // listed: v2 fields, capabilities, what can be installed here, and what needs a newer Steve
    let v = p.list(&caller, false).unwrap();
    let s = &v["stores"][0];
    assert!(
        s.get("address").is_none(),
        "a path on the Hub's machine is the owner's to see: {s}"
    );
    assert_eq!(s["name"]["zh-CN"], "测试库");
    let (echo, later) = (&s["plugins"][0], &s["plugins"][1]);
    assert_eq!(echo["kind"], "provider");
    assert_eq!(echo["platform"], "example");
    assert_eq!(echo["identities"], json!(["self"]));
    assert_eq!(echo["capabilities"][1]["risk"], "act_as_user");
    assert_eq!(
        (&echo["available"], &echo["unsupported"]),
        (&json!(true), &Value::Null)
    );
    assert!(echo["installed"].is_null());
    assert_eq!(
        (&later["available"], &later["unsupported"]),
        (&json!(false), &json!("kind"))
    );

    assert!(matches!(
        p.install(&caller, "library", "later", None)
            .await
            .unwrap_err(),
        Refused::Rule(400, _)
    ));
    assert!(matches!(
        p.install(&caller, "library", "nope", None)
            .await
            .unwrap_err(),
        Refused::NotFound(_)
    ));
    assert!(matches!(
        p.install(&caller, "nope", "echo", None).await.unwrap_err(),
        Refused::NotFound(_)
    ));

    let done = p.install(&caller, "library", "echo", None).await.unwrap();
    assert_eq!(done.current.version.version, "0.1.0");
    assert!(done.previous.is_none());
    let root = home.path().join("steve/plugins/installed/library/echo");
    assert_eq!(std::fs::read(root.join("0.1.0/VERSION")).unwrap(), b"0.1.0");

    // lockfile written on install
    let lock: InstalledLock = read_json(&p.lock_file()).unwrap();
    assert_eq!(lock.format, LOCKFILE_FORMAT);
    assert_eq!(lock.plugins.len(), 1);
    assert_eq!(lock.plugins[0].current_version, "0.1.0");
    assert_eq!(lock.plugins[0].previous_version, None);

    // upgrade to 0.2.0 keeps 0.1.0 in the local rollback cache!
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.2.0", b"#!/bin/sh\ncat\n"),
            ("0.1.0", b"#!/bin/sh\ncat\n"),
        ],
    );
    assert_eq!(
        p.list(&caller, true).unwrap()["stores"][0]["plugins"][0]["update"],
        false
    );
    p.refresh(&caller, "library").await.unwrap();
    let v = p.list(&caller, true).unwrap();
    let echo = &v["stores"][0]["plugins"][0];
    assert_eq!(
        (&echo["version"], &echo["installed"]["version"]),
        (&json!("0.2.0"), &json!("0.1.0"))
    );
    assert_eq!(echo["update"], true);
    let up2 = p.install(&caller, "library", "echo", None).await.unwrap();
    assert_eq!(up2.current.version.version, "0.2.0");
    assert_eq!(
        up2.previous.as_ref().unwrap().version.version,
        "0.1.0",
        "previous version must remain cached"
    );
    assert!(root.join("0.2.0/bin/echo").is_file());
    assert!(root.join("0.1.0/bin/echo").is_file());

    // upgrade to 0.3.0 keeps 0.2.0 as previous and prunes 0.1.0
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.3.0", b"#!/bin/sh\ncat\n"),
            ("0.2.0", b"#!/bin/sh\ncat\n"),
            ("0.1.0", b"#!/bin/sh\ncat\n"),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();
    let up3 = p.install(&caller, "library", "echo", None).await.unwrap();
    assert_eq!(up3.current.version.version, "0.3.0");
    assert_eq!(up3.previous.as_ref().unwrap().version.version, "0.2.0");
    assert!(root.join("0.3.0/bin/echo").is_file());
    assert!(root.join("0.2.0/bin/echo").is_file());
    assert!(
        !root.join("0.1.0").exists(),
        "older than previous is pruned"
    );

    // instant rollback from local cache switches 0.3.0 -> 0.2.0 without touching the library
    let rb = p.rollback(&caller, "library", "echo", None).await.unwrap();
    assert_eq!(rb.current.version.version, "0.2.0");
    assert_eq!(rb.previous.as_ref().unwrap().version.version, "0.3.0");

    // historical rollback to 0.1.0 downloads from store versions[]
    let rb_hist = p
        .rollback(&caller, "library", "echo", Some("0.1.0"))
        .await
        .unwrap();
    assert_eq!(rb_hist.current.version.version, "0.1.0");
    assert_eq!(rb_hist.previous.as_ref().unwrap().version.version, "0.2.0");

    // cross-store plugin_id conflict returns 409
    let dir2 = library_with_versions(home.path(), "other-lib", &[("0.1.0", b"#!/bin/sh\ncat\n")]);
    p.add_store(&caller, dir2.to_str().unwrap(), None)
        .await
        .unwrap();
    let conflict = p
        .install(&caller, "other-lib", "echo", None)
        .await
        .unwrap_err();
    assert!(matches!(conflict, Refused::Rule(409, _)), "{conflict:?}");
    p.remove_store(&caller, "other-lib").await.unwrap();

    // an index that stops being readable is recorded; what was read before stays
    std::fs::write(dir.join(index::INDEX_FILE), b"{").unwrap();
    let rec = p.refresh(&caller, "library").await.unwrap();
    assert!(rec.error.is_some() && rec.index.is_some());
    let v = p.list(&caller, false).unwrap();
    assert_eq!(v["stores"][0]["failed"], true);
    assert!(v["stores"][0].get("error").is_none());

    // a library with something installed stays; uninstalling frees it
    let e = p.remove_store(&caller, "library").await.unwrap_err();
    assert!(matches!(e, Refused::Rule(409, _)), "{e:?}");
    p.uninstall(&caller, "library", "echo", false)
        .await
        .unwrap();
    assert!(!root.exists());
    let lock_after: InstalledLock = read_json(&p.lock_file()).unwrap();
    assert!(lock_after.plugins.is_empty());
    assert!(matches!(
        p.uninstall(&caller, "library", "echo", false)
            .await
            .unwrap_err(),
        Refused::NotFound(_)
    ));
    p.remove_store(&caller, "library").await.unwrap();

    // every committed library/package action left a typed audit entry in order
    let entries = audit_entries(&store, &caller.ws);
    let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(
        actions,
        vec![
            "plugin.store.add",
            "plugin.install",
            "plugin.store.refresh",
            "plugin.upgrade",
            "plugin.store.refresh",
            "plugin.upgrade",
            "plugin.rollback",
            "plugin.rollback",
            "plugin.store.add",
            "plugin.store.remove",
            "plugin.store.refresh",
            "plugin.uninstall",
            "plugin.store.remove",
        ]
    );
    assert!(entries.iter().all(|e| e.actor == caller.me));
    assert_eq!(entries[3].detail["auto_rollback"], false);
    assert_eq!(entries[6].detail["from"], "0.3.0");
    assert_eq!(entries[6].detail["to"], "0.2.0");
    assert_eq!(entries[7].detail["from"], "0.2.0");
    assert_eq!(entries[7].detail["to"], "0.1.0");

    // the owner emptied the list: the first library does not come back by itself
    assert!(
        Plugins::new(&home.path().join("steve"), None, store, vault)
            .unwrap()
            .stores()
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bad_upgrade_automatically_rolls_back_to_previous_version() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    let dir = library_with_versions(
        home.path(),
        "library",
        &[("0.1.0", b"#!/bin/sh\nexec cat >/dev/null\n")],
    );
    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    p.add_store(&caller, dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "library", "echo", None).await.unwrap();

    // Start a live connected instance on 0.1.0
    let secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:echo",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("tok-auto-rb".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_rb_1".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::new(),
        secret_item: Some(secret_item),
        connection: Some("conn_rb_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    for _ in 0..50 {
        if matches!(p.status(&inst.id), Status::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(matches!(p.status(&inst.id), Status::Running { .. }));

    // Publish broken 0.2.0 that exits immediately with an error message
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.2.0", b"#!/bin/sh\necho broken-v2 >&2\nexit 1\n"),
            ("0.1.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();

    let err = p
        .install(&caller, "library", "echo", None)
        .await
        .unwrap_err();
    match &err {
        Refused::Rule(502, msg) => assert!(msg.contains("broken-v2"), "{msg}"),
        other => panic!("expected 502 auto-rollback error, got {other:?}"),
    }

    // Current version is automatically restored to 0.1.0 and broken 0.2.0 dir is pruned
    let cur = p.installed("library", "echo").unwrap();
    assert_eq!(cur.current.version.version, "0.1.0");
    assert!(cur.previous.is_none());
    let root = p.plugin_dir("library", "echo");
    assert!(root.join("0.1.0/bin/echo").is_file());
    assert!(!root.join("0.2.0").exists());

    // Process is restarted back on healthy 0.1.0
    for _ in 0..50 {
        if matches!(p.status(&inst.id), Status::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(matches!(p.status(&inst.id), Status::Running { .. }));

    // Audit records `plugin.upgrade` with `auto_rollback: true`
    let entries = audit_entries(&store, &caller.ws);
    let up = entries
        .iter()
        .find(|e| e.action == "plugin.upgrade")
        .expect("upgrade audit entry");
    assert_eq!(up.detail["from"], "0.1.0");
    assert_eq!(up.detail["to"], "0.2.0");
    assert_eq!(up.detail["auto_rollback"], true);

    p.stop_all().await;
}

#[tokio::test]
async fn startup_auto_sync_reads_unread_local_store_without_user_audit() {
    let home = tempfile::tempdir().unwrap();
    let dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let p = Plugins::new(
        &home.path().join("steve"),
        Some(dir.to_str().unwrap().into()),
        store.clone(),
        vault,
    )
    .unwrap();

    // Before sync: listed unread
    assert!(p.stores().unwrap()[0].checked.is_none());
    assert!(p.stores().unwrap()[0].index.is_none());

    // Startup auto-sync populates the unread store silently (no user audit spam)
    p.sync_stores(true).await;
    let after = p.stores().unwrap();
    assert!(after[0].checked.is_some());
    assert_eq!(after[0].index.as_ref().unwrap().plugins[0].id, "echo");
    assert!(audit_entries(&store, "default").is_empty());

    // Calling only_unread again leaves already-checked store untouched
    let checked_at = after[0].checked;
    p.sync_stores(true).await;
    assert_eq!(p.stores().unwrap()[0].checked, checked_at);
}

#[tokio::test]
async fn private_store_rejects_local_dir_auth_token_and_cleans_vault_on_remove() {
    let home = tempfile::tempdir().unwrap();
    let dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();

    // Bearer auth is refused for local directory libraries
    let err = p
        .add_store(
            &caller,
            dir.to_str().unwrap(),
            Some(Zeroizing::new("ghp_secret".into())),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(400, _)), "{err:?}");

    // Removing a store whose StoreRec references a Vault auth_item destroys the Vault item
    let item_id = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin-store:priv",
            None,
            vec![(
                VAULT_STORE_TOKEN_KEY.to_string(),
                Zeroizing::new("ghp_private_store_secret".into()),
            )],
        )
        .unwrap();
    let rec = StoreRec {
        id: "priv".into(),
        address: "https://github.com/example/private-plugins".into(),
        added: now(),
        checked: Some(now()),
        error: None,
        etag: Some("\"v1\"".into()),
        private: true,
        auth_item: Some(item_id.clone()),
        auth_ws: Some(caller.ws.clone()),
        index: None,
    };
    write_json(&p.stores_file(), &vec![rec]).unwrap();
    let stores_disk = std::fs::read_to_string(p.stores_file()).unwrap();
    assert!(!stores_disk.contains("ghp_private_store_secret"));

    p.remove_store(&caller, "priv").await.unwrap();
    assert!(
        vault
            .with_credential(&caller.ws, &item_id, "test", "verify", |_| ())
            .is_err(),
        "removing a private store must destroy its Vault auth token"
    );
}

#[test]
fn settings_are_the_ones_the_plugin_asks_for() {
    let field = |key: &str, required: bool, secret: bool| Field {
        key: key.into(),
        label: index::Text::One(key.into()),
        hint: None,
        secret,
        required,
    };
    let fields = [
        field("address", true, false),
        field("gateway_token", true, true),
        field("note", false, false),
    ];
    let values = |kv: &[(&str, &str)]| -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let ok = Plugins::check_values(
        &fields,
        values(&[
            ("address", " wss://x "),
            ("gateway_token", " gw-secret "),
            ("note", ""),
        ]),
    )
    .unwrap();
    assert_eq!(ok.plain, values(&[("address", "wss://x")]));
    assert_eq!(ok.secrets.len(), 1);
    assert_eq!(ok.secrets["gateway_token"].as_str(), "gw-secret");
    for bad in [
        values(&[("note", "n")]),
        values(&[("address", "a"), ("gateway_token", "s"), ("extra", "x")]),
    ] {
        assert!(matches!(
            Plugins::check_values(&fields, bad),
            Err(Refused::Rule(400, _))
        ));
    }
}

#[tokio::test]
async fn a_theme_plugin_is_installed_for_the_web_client_and_never_runs() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("themes");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = json!({"id": "ocean", "name": {"en": "Ocean"}, "kind": "accent",
        "tokens": {"light": {"primary": "#0b6bc0"}, "dark": {"primary": "#4aa3f0"}}});
    let good = install::tests::archive(
        &dir.join("ocean.tar.gz"),
        &[("theme.json", 0o644, manifest.to_string().as_bytes())],
    );
    let bad = install::tests::archive(&dir.join("bad.tar.gz"), &[("theme.json", 0o644, b"[1]")]);
    let theme = |id: &str, url: &str, sha: &str| {
        json!({
            "id": id, "name": "Ocean", "summary": "A blue accent", "kind": "theme",
            "latest": "1.0.0",
            "versions": [{
                "version": "1.0.0",
                "protocol": 1,
                "entry": "theme.json",
                "artifacts": {"any": {"url": url, "sha256": sha}}
            }]
        })
    };
    let index = json!({"store": 2, "name": "Themes", "plugins": [
        theme("ocean", "ocean.tar.gz", &good), theme("broken", "bad.tar.gz", &bad)]});
    std::fs::write(dir.join(index::INDEX_FILE), index.to_string()).unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault,
    )
    .unwrap();
    p.add_store(&caller, dir.to_str().unwrap(), None)
        .await
        .unwrap();

    // an archive for any machine fits this one
    let v = p.list(&caller, true).unwrap();
    assert_eq!(v["stores"][0]["plugins"][0]["available"], true, "{v}");
    assert!(p.themes().unwrap().is_empty());

    p.install(&caller, "themes", "ocean", None).await.unwrap();
    let file = home
        .path()
        .join("steve/plugins/installed/themes/ocean/1.0.0/theme.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "a theme is not made executable");
    }
    let themes = p.themes().unwrap();
    assert_eq!(themes.len(), 1);
    assert_eq!(
        (&themes[0]["plugin"], &themes[0]["manifest"]),
        (&json!("ocean"), &manifest)
    );

    // a manifest that is not an object with an id is not installed
    let e = p
        .install(&caller, "themes", "broken", None)
        .await
        .unwrap_err();
    assert!(matches!(e, Refused::Rule(400, _)), "{e:?}");
    assert!(p.installed("themes", "broken").is_none());
}

#[test]
fn plugins_normalizes_relative_steve_home_to_an_absolute_path() {
    let dir = tempfile::tempdir().unwrap();
    let store = test_store(dir.path());
    let vault = test_vault(dir.path(), &store);
    let p = Plugins::new(
        Path::new("relative-steve-home-for-test"),
        Some("off".into()),
        store,
        vault,
    )
    .unwrap();
    assert!(p.0.dir.is_absolute(), "{}", p.0.dir.display());
    assert!(p.0.dir.ends_with("relative-steve-home-for-test/plugins"));
}

fn test_modules(store: steve_store::Store) -> Modules {
    struct NoGateway;
    #[async_trait::async_trait]
    impl steve_modules::Gateway for NoGateway {
        async fn run(
            &self,
            _: steve_modules::Tier,
            _: &str,
            _: Duration,
        ) -> std::result::Result<steve_modules::GatewayOut, steve_modules::gateway::GatewayError>
        {
            Err(steve_modules::gateway::GatewayError::Other(
                "no gateway in plugin unit test".into(),
            ))
        }
    }
    Modules::new(store, Arc::new(NoGateway), steve_modules::Registry::new())
}

#[tokio::test]
async fn reconcile_audits_disconnected_and_orphan_plugin_instances() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let modules = test_modules(store.clone());
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault,
    )
    .unwrap();

    let disconnected = Instance {
        id: "inst_disc".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: "default".into(),
        me: "u1".into(),
        port: 1,
        config: BTreeMap::new(),
        secret_item: None,
        connection: Some("conn_gone".into()),
        created: now(),
    };
    let orphan = Instance {
        id: "inst_orphan".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: "default".into(),
        me: "u1".into(),
        port: 2,
        config: BTreeMap::new(),
        secret_item: None,
        connection: None,
        created: 0,
    };
    write_json(
        &p.instance_dir(&disconnected.id).join("instance.json"),
        &disconnected,
    )
    .unwrap();
    write_json(&p.instance_dir(&orphan.id).join("instance.json"), &orphan).unwrap();

    p.reconcile(&modules).await;

    assert!(!p.instance_dir(&disconnected.id).exists());
    assert!(!p.instance_dir(&orphan.id).exists());
    let entries = audit_entries(&store, "default");
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries.iter().all(|e| e.action == "plugin.instance.stop"));
    assert!(entries.iter().all(|e| e.actor == audit::HUB_ACTOR));
    let by_target: BTreeMap<&str, &steve_store::AuditEntry> =
        entries.iter().map(|e| (e.target.as_str(), e)).collect();
    assert_eq!(by_target["inst_disc"].detail["reason"], "disconnected");
    assert_eq!(by_target["inst_disc"].detail["connection"], "conn_gone");
    assert_eq!(by_target["inst_disc"].detail["plugin"], "echo");
    assert_eq!(by_target["inst_orphan"].detail["reason"], "orphan");
    assert!(by_target["inst_orphan"].detail.get("connection").is_none());
}

#[tokio::test]
async fn http_routes_record_audit_entries_for_owner_and_refuse_non_owner() {
    use axum::body::Body as AxumBody;
    use axum::http::{Request, StatusCode};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault,
    )
    .unwrap();
    let app = api::routes(p, conns).with_state(modules);

    async fn send(
        app: axum::Router,
        method: &str,
        uri: &str,
        role: &str,
        body: Option<Value>,
    ) -> StatusCode {
        let mut req = Request::builder().method(method).uri(uri);
        let bytes = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                serde_json::to_vec(&v).unwrap()
            }
            None => Vec::new(),
        };
        let mut req = req.body(AxumBody::from(bytes)).unwrap();
        let mut user = serde_json::Map::new();
        user.insert("id".into(), json!("usr_owner"));
        user.insert("role".into(), json!(role));
        req.extensions_mut().insert(crate::api::Ctx {
            user,
            me: "usr_owner".into(),
            ws: "default".into(),
            client: None,
        });
        req.extensions_mut().insert(Caller {
            ws: "default".into(),
            me: "usr_owner".into(),
        });
        app.oneshot(req).await.unwrap().status()
    }

    // non-owner is refused and writes nothing to the audit log
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/stores",
            "member",
            Some(json!({"address": dir}))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert!(audit_entries(&store, "default").is_empty());

    // add store -> install 0.1.0 -> refresh -> upgrade 0.2.0 -> rollback (cached 0.1.0) -> uninstall -> remove store
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/stores",
            "owner",
            Some(json!({"address": dir}))
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/installed/library/echo",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.2.0", b"#!/bin/sh\ncat\n"),
            ("0.1.0", b"#!/bin/sh\ncat\n"),
        ],
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/stores/library/refresh",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/installed/library/echo",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/installed/library/echo/rollback",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "DELETE",
            "/plugins/installed/library/echo",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(app, "DELETE", "/plugins/stores/library", "owner", None).await,
        StatusCode::OK
    );

    let entries = audit_entries(&store, "default");
    let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(
        actions,
        vec![
            "plugin.store.add",
            "plugin.install",
            "plugin.store.refresh",
            "plugin.upgrade",
            "plugin.rollback",
            "plugin.uninstall",
            "plugin.store.remove",
        ]
    );
    assert!(entries.iter().all(|e| e.actor == "usr_owner"));
}

#[tokio::test]
async fn reinstall_same_version_and_replaced_instance_record_typed_audit_entries() {
    let home = tempfile::tempdir().unwrap();
    let dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault,
    )
    .unwrap();
    let caller = who();

    p.add_store(&caller, dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "library", "echo", None).await.unwrap();
    // Re-installing the exact same version records `plugin.install` with `reinstalled: true`
    p.install(&caller, "library", "echo", None).await.unwrap();

    // Replacing an existing instance bound to the same connection emits `plugin.instance.stop`
    // with `reason: "replaced"` instead of leaving an orphan `start` in the audit trail.
    let old_inst = Instance {
        id: "inst_old".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::new(),
        secret_item: None,
        connection: Some("conn_same".into()),
        created: now(),
    };
    let new_inst = Instance {
        id: "inst_new".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 2,
        config: BTreeMap::new(),
        secret_item: None,
        connection: None,
        created: now(),
    };
    write_json(
        &p.instance_dir(&old_inst.id).join("instance.json"),
        &old_inst,
    )
    .unwrap();
    write_json(
        &p.instance_dir(&new_inst.id).join("instance.json"),
        &new_inst,
    )
    .unwrap();

    p.replace_connection_instances(&caller, &new_inst.id, "conn_same")
        .await;
    assert!(!p.instance_dir(&old_inst.id).exists());
    assert!(p.instance_dir(&new_inst.id).exists());

    let entries = audit_entries(&store, &caller.ws);
    let installs: Vec<_> = entries
        .iter()
        .filter(|e| e.action == "plugin.install")
        .collect();
    assert_eq!(installs.len(), 2, "{installs:?}");
    assert!(installs[0].detail.get("reinstalled").is_none());
    assert_eq!(installs[1].detail["reinstalled"], true);

    let stop = entries
        .iter()
        .find(|e| e.action == "plugin.instance.stop")
        .expect("replaced instance stop audit entry");
    assert_eq!(stop.actor, caller.me);
    assert_eq!(stop.target, "inst_old");
    assert_eq!(stop.detail["plugin"], "echo");
    assert_eq!(stop.detail["store"], "library");
    assert_eq!(stop.detail["instance"], "inst_old");
    assert_eq!(stop.detail["connection"], "conn_same");
    assert_eq!(stop.detail["reason"], "replaced");

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn spec_on_crash_alert_persists_instance_crash_audit_entry_in_sqlite() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("crashlib");
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    let sha = install::tests::archive(
        &dir.join("dist/crasher.tar.gz"),
        &[("bin/crasher", 0o755, b"#!/bin/sh\necho boom >&2\nexit 7\n")],
    );
    let mut artifacts = serde_json::Map::new();
    artifacts.insert(
        env!("STEVE_BUILD_TARGET").into(),
        json!({"url": "dist/crasher.tar.gz", "sha256": sha}),
    );
    let index = json!({
        "store": index::STORE_FORMAT,
        "name": "Crash Library",
        "plugins": [{
            "id": "crasher",
            "kind": index::KIND_PROVIDER,
            "platform": "example",
            "identities": ["self"],
            "name": "Crasher",
            "summary": "Always exits non-zero",
            "latest": "0.1.0",
            "versions": [{
                "version": "0.1.0",
                "protocol": index::PROVIDER_PROTOCOL,
                "entry": "bin/crasher",
                "artifacts": artifacts,
            }],
        }]
    });
    std::fs::write(dir.join(index::INDEX_FILE), index.to_string()).unwrap();

    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();
    let p = Plugins::new(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    p.add_store(&caller, dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "crashlib", "crasher", None)
        .await
        .unwrap();

    let secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:crasher",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("crash-tok".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_crash_1".into(),
        store: "crashlib".into(),
        plugin: "crasher".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::new(),
        secret_item: Some(secret_item),
        connection: Some("conn_crash_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();

    let spec = p.spec(&inst);
    let stop = tokio_util::sync::CancellationToken::new();
    let status = Arc::new(std::sync::Mutex::new(Status::Starting));
    let task = tokio::spawn(run::supervise_with_timing(
        spec,
        stop.clone(),
        status,
        Duration::from_millis(10),
        Duration::from_secs(60),
    ));

    let mut found = None;
    for _ in 0..100 {
        if let Some(entry) = audit_entries(&store, &caller.ws)
            .into_iter()
            .find(|e| e.action == "plugin.instance.crash")
        {
            found = Some(entry);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.cancel();
    task.await.unwrap();

    let crash = found.expect("plugin.instance.crash row persisted in SQLite");
    assert_eq!(crash.actor, audit::HUB_ACTOR);
    assert_eq!(crash.target, "inst_crash_1");
    assert_eq!(crash.detail["plugin"], "crasher");
    assert_eq!(crash.detail["store"], "crashlib");
    assert_eq!(crash.detail["instance"], "inst_crash_1");
    assert_eq!(crash.detail["connection"], "conn_crash_1");
    assert_eq!(
        crash.detail["consecutive_failures"],
        run::CRASH_ALERT_THRESHOLD
    );
    assert!(
        crash.detail["error"]
            .as_str()
            .is_some_and(|s| s.contains("exited")),
        "{:?}",
        crash.detail
    );
    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn plugin_secrets_stay_in_vault_only_and_destroy_on_disconnect() {
    fn contains_bytes_under(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
        let mut hits = Vec::new();
        let Ok(rd) = std::fs::read_dir(dir) else {
            return hits;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                hits.extend(contains_bytes_under(&path, needle));
            } else if let Ok(data) = std::fs::read(&path)
                && data.windows(needle.len()).any(|w| w == needle)
            {
                hits.push(path);
            }
        }
        hits
    }

    let home = tempfile::tempdir().unwrap();
    let capture = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    let lib = home.path().join("lib");
    std::fs::create_dir_all(lib.join("dist")).unwrap();
    let cap_cfg = capture.path().join("seen_config.json");
    let cap_tok = capture.path().join("seen_token.txt");
    let script = format!(
        "#!/bin/sh\ncat \"$STEVE_PLUGIN_CONFIG\" > \"{}\"\ncat \"$STEVE_PLUGIN_TOKEN_FILE\" > \"{}\"\nexec cat >/dev/null\n",
        cap_cfg.display(),
        cap_tok.display(),
    );
    let sha = install::tests::archive(
        &lib.join("dist/secret-check.tar.gz"),
        &[("bin/check", 0o755, script.as_bytes())],
    );
    let mut artifacts = serde_json::Map::new();
    artifacts.insert(
        env!("STEVE_BUILD_TARGET").into(),
        json!({"url": "dist/secret-check.tar.gz", "sha256": sha}),
    );
    let index = json!({
        "store": 2,
        "name": "Secret Check",
        "plugins": [{
            "id": "secret-check",
            "kind": "provider",
            "platform": "example",
            "identities": ["self"],
            "name": "Secret Check",
            "summary": "Verifies in-memory secret pipe injection",
            "latest": "0.1.0",
            "versions": [{
                "version": "0.1.0",
                "protocol": 1,
                "entry": "bin/check",
                "config": [
                    {"key": "address", "label": "Address"},
                    {"key": "gateway_token", "label": "Gateway Token", "secret": true}
                ],
                "artifacts": artifacts,
            }]
        }]
    });
    std::fs::write(lib.join(index::INDEX_FILE), index.to_string()).unwrap();

    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    p.add_store(&caller, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "lib", "secret-check", None)
        .await
        .unwrap();

    let gateway_secret = "gw-secret-value-999";
    let hub_token = "hub-loopback-token-xyz";
    let secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:secret-check",
            None,
            vec![
                (
                    VAULT_HUB_TOKEN_KEY.to_string(),
                    Zeroizing::new(hub_token.to_string()),
                ),
                (
                    "gateway_token".to_string(),
                    Zeroizing::new(gateway_secret.to_string()),
                ),
            ],
        )
        .unwrap();

    let inst = Instance {
        id: "inst_vault_1".into(),
        store: "lib".into(),
        plugin: "secret-check".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::from([("address".into(), "wss://gw.example".into())]),
        secret_item: Some(secret_item.clone()),
        connection: Some("conn_vault_1".into()),
        created: now(),
    };
    let inst_dir = p.instance_dir(&inst.id);
    write_json(&inst_dir.join("instance.json"), &inst).unwrap();

    p.0.runner.ensure(p.spec(&inst));
    for _ in 0..100 {
        if std::fs::read_to_string(&cap_cfg).is_ok_and(|s| s.contains(gateway_secret))
            && std::fs::read_to_string(&cap_tok).is_ok_and(|s| s == hub_token)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let seen_cfg: Value =
        serde_json::from_slice(&std::fs::read(&cap_cfg).expect("child config")).unwrap();
    assert_eq!(
        seen_cfg,
        json!({"address": "wss://gw.example", "gateway_token": gateway_secret})
    );
    assert_eq!(std::fs::read_to_string(&cap_tok).unwrap(), hub_token);

    let instances_root = steve_home.join("plugins/instances");
    assert!(!inst_dir.join("config.json").exists());
    assert!(!inst_dir.join("token").exists());
    assert!(
        contains_bytes_under(&instances_root, gateway_secret.as_bytes()).is_empty(),
        "gateway_token plaintext leaked under instances/"
    );
    assert!(
        contains_bytes_under(&instances_root, hub_token.as_bytes()).is_empty(),
        "hub loopback token plaintext leaked under instances/"
    );

    let hook = p.usage_hook();
    store
        .write(|tx| hook.on_disconnect(tx, &caller.ws, "conn_vault_1"))
        .unwrap();
    assert!(
        vault
            .with_credential(&caller.ws, &secret_item, "test", "verify", |_| ())
            .is_err(),
        "vault secret item must be destroyed on disconnect"
    );
    assert!(
        p.prepare_secrets(&inst).is_err(),
        "prepare_secrets must fail after vault item destruction"
    );

    let orphan_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:secret-check",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("orphan-tok".to_string()),
            )],
        )
        .unwrap();
    let orphan = Instance {
        id: "inst_vault_orphan".into(),
        store: "lib".into(),
        plugin: "secret-check".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 2,
        config: BTreeMap::new(),
        secret_item: Some(orphan_item.clone()),
        connection: None,
        created: 0,
    };
    write_json(&p.instance_dir(&orphan.id).join("instance.json"), &orphan).unwrap();
    p.drop_instance(&orphan.id).await;
    assert!(!p.instance_dir(&orphan.id).exists());
    assert!(
        vault
            .with_credential(&caller.ws, &orphan_item, "test", "verify", |_| ())
            .is_err(),
        "drop_instance must destroy vault secret item"
    );

    p.stop_all().await;
}

#[cfg(unix)]
fn contains_bytes_under(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return hits;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            hits.extend(contains_bytes_under(&path, needle));
        } else if let Ok(data) = std::fs::read(&path)
            && data.windows(needle.len()).any(|w| w == needle)
        {
            hits.push(path);
        }
    }
    hits
}

/// Builds a v2 directory library with a provider plugin bundling a companion daemon.
#[cfg(unix)]
fn companion_library(
    root: &Path,
    name: &str,
    plugin_id: &str,
    scope: &str,
    health: Value,
    companion_config: Value,
    versions: &[(&str, &[u8], &[u8])],
) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    let mut ver_entries = Vec::new();
    for (ver, plugin_script, companion_script) in versions {
        let archive = format!("dist/{plugin_id}-{ver}.tar.gz");
        let sha = install::tests::archive(
            &dir.join(&archive),
            &[
                ("bin/plugin", 0o755, plugin_script),
                ("bin/gateway", 0o755, companion_script),
                ("VERSION", 0o644, ver.as_bytes()),
            ],
        );
        let size_bytes = std::fs::metadata(dir.join(&archive)).unwrap().len();
        let mut artifacts = serde_json::Map::new();
        artifacts.insert(
            env!("STEVE_BUILD_TARGET").into(),
            json!({"url": archive, "sha256": sha, "size_bytes": size_bytes}),
        );
        ver_entries.push(json!({
            "version": ver,
            "released_at": 1796140800000u64,
            "protocol": index::PROVIDER_PROTOCOL,
            "entry": "bin/plugin",
            "config": [
                {"key": "mode", "label": "Mode"}
            ],
            "companion": {
                "id": "gateway",
                "entry": "bin/gateway",
                "args": ["--mode", "unix"],
                "scope": scope,
                "health": health,
                "config": companion_config,
            },
            "artifacts": artifacts,
        }));
    }
    let index = json!({
        "store": index::STORE_FORMAT,
        "name": "Companion Test Library",
        "plugins": [{
            "id": plugin_id,
            "kind": index::KIND_PROVIDER,
            "platform": "example",
            "identities": ["self"],
            "name": "Bridge",
            "summary": "Provider with bundled companion daemon",
            "latest": versions[0].0,
            "versions": ver_entries,
        }]
    });
    std::fs::write(
        dir.join(index::INDEX_FILE),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    dir
}

#[cfg(unix)]
fn marker_probe_runner(plugin_ready_file: Option<PathBuf>) -> Runner {
    Runner::with_probe(Arc::new(move |probe| {
        let probe = probe.clone();
        let plugin_ready = plugin_ready_file.clone();
        Box::pin(async move {
            match probe {
                run::ReadinessProbe::UnixSocket(sock) => sock.with_extension("ready").exists(),
                run::ReadinessProbe::TcpPort(_) => {
                    plugin_ready.as_ref().is_some_and(|p| p.exists())
                }
                run::ReadinessProbe::Http { .. } => true,
            }
        })
    }))
}

#[cfg(unix)]
#[tokio::test]
async fn shared_companion_lifecycle_secrets_upgrade_auto_rollback_and_uninstall() {
    let home = tempfile::tempdir().unwrap();
    let capture = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    let comp_cfg_cap = capture.path().join("comp_cfg.json");
    let comp_tok_cap = capture.path().join("comp_tok.txt");
    let comp_args_cap = capture.path().join("comp_args.txt");
    let comp_ver_cap = capture.path().join("comp_ver.txt");
    let plug_ep_cap = capture.path().join("plug_ep.txt");
    let plug_ctok_cap = capture.path().join("plug_ctok.txt");
    let plug_ver_cap = capture.path().join("plug_ver.txt");
    let plug_ready = capture.path().join("plug.ready");

    let mk_comp = |ver: &str| {
        format!(
            r#"#!/bin/sh
READY="${{STEVE_COMPANION_LISTEN%.sock}}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
printf '%s|%s' "$1" "$2" > "{args}"
cat "$STEVE_COMPANION_CONFIG" > "{cfg}"
cat "$STEVE_COMPANION_TOKEN_FILE" > "{tok}"
printf '%s' "{ver}" > "{vcap}"
[ -f state.db ] || printf 'persisted-v1' > state.db
printf '%s' "{ver}" > "$READY"
cat >/dev/null
"#,
            args = comp_args_cap.display(),
            cfg = comp_cfg_cap.display(),
            tok = comp_tok_cap.display(),
            vcap = comp_ver_cap.display(),
            ver = ver,
        )
    };
    let mk_plug = |ver: &str| {
        format!(
            r#"#!/bin/sh
READY="{ready}"
trap 'rm -f "$READY"' EXIT TERM INT
printf '%s' "$STEVE_PLUGIN_COMPANION_ENDPOINT" > "{ep}"
cat "$STEVE_PLUGIN_COMPANION_TOKEN_FILE" > "{ctok}"
cat "$STEVE_PLUGIN_CONFIG" >/dev/null
cat "$STEVE_PLUGIN_TOKEN_FILE" >/dev/null
printf '%s' "{ver}" > "{vcap}"
printf '%s' "{ver}" > "$READY"
cat >/dev/null
"#,
            ready = plug_ready.display(),
            ep = plug_ep_cap.display(),
            ctok = plug_ctok_cap.display(),
            vcap = plug_ver_cap.display(),
            ver = ver,
        )
    };

    let c_v1 = mk_comp("0.1.0");
    let p_v1 = mk_plug("0.1.0");
    let health = json!({"kind": "unix_socket", "socket": "gateway.sock"});
    let c_cfg_schema = json!([
        {"key": "region", "label": "Region"},
        {"key": "api_secret", "label": "API Secret", "secret": true}
    ]);
    let lib = companion_library(
        home.path(),
        "complib",
        "bridge",
        "shared",
        health.clone(),
        c_cfg_schema.clone(),
        &[("0.1.0", p_v1.as_bytes(), c_v1.as_bytes())],
    );

    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(Some(plug_ready.clone())),
    )
    .unwrap();
    p.add_store(&caller, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "complib", "bridge", None).await.unwrap();

    // Before configure_companion: listed as unconfigured
    let before = p.list(&caller, true).unwrap();
    let comp_view = &before["stores"][0]["plugins"][0]["installed"]["companion"];
    assert_eq!(comp_view["id"], "gateway");
    assert_eq!(comp_view["scope"], "shared");
    assert_eq!(comp_view["configured"], false);

    // Configure & start shared companion
    let secret_val = "comp-secret-value-777";
    let res = p
        .configure_companion(
            &caller,
            "complib",
            "bridge",
            BTreeMap::from([
                ("region".into(), "cn-east".into()),
                ("api_secret".into(), secret_val.into()),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(res["id"], "gateway");
    assert_eq!(res["scope"], "shared");
    assert_eq!(res["configured"], true);
    assert_eq!(res["status"]["state"], "running");
    let endpoint = res["endpoint"].as_str().unwrap().to_owned();
    assert!(endpoint.starts_with("unix://"), "{endpoint}");

    // Verify companion received args, config pipe, token pipe, and wrote persistent data
    assert_eq!(
        std::fs::read_to_string(&comp_args_cap).unwrap(),
        "--mode|unix"
    );
    let seen_comp_cfg: Value =
        serde_json::from_slice(&std::fs::read(&comp_cfg_cap).unwrap()).unwrap();
    assert_eq!(
        seen_comp_cfg,
        json!({"region": "cn-east", "api_secret": secret_val})
    );
    let comp_token = std::fs::read_to_string(&comp_tok_cap).unwrap();
    assert_eq!(comp_token.len(), 64);
    assert_eq!(std::fs::read_to_string(&comp_ver_cap).unwrap(), "0.1.0");

    let daemon_dir = p.daemon_dir("complib", "bridge");
    let state_db = daemon_dir.join("data/state.db");
    assert_eq!(std::fs::read_to_string(&state_db).unwrap(), "persisted-v1");

    // Zero plaintext companion secrets or internal bearer token under daemons/
    let daemons_root = steve_home.join("plugins/daemons");
    assert!(
        contains_bytes_under(&daemons_root, secret_val.as_bytes()).is_empty(),
        "companion api_secret leaked under daemons/"
    );
    assert!(
        contains_bytes_under(&daemons_root, comp_token.as_bytes()).is_empty(),
        "companion internal bearer token leaked under daemons/"
    );

    // Owner sees endpoint; non-owner does not
    let owner_list = p.list(&caller, true).unwrap();
    assert_eq!(
        owner_list["stores"][0]["plugins"][0]["installed"]["companion"]["endpoint"],
        endpoint
    );
    let member_list = p.list(&caller, false).unwrap();
    assert!(
        member_list["stores"][0]["plugins"][0]["installed"]["companion"]
            .get("endpoint")
            .is_none()
    );

    // Start a dependent plugin instance and verify it receives endpoint + matching /dev/fd/5 token
    let inst_secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:bridge",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("hub-tok-1".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_bridge_1".into(),
        store: "complib".into(),
        plugin: "bridge".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::from([("mode".into(), "direct".into())]),
        secret_item: Some(inst_secret_item),
        connection: Some("conn_bridge_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    p.0.runner
        .ready(&inst.id, inst.port, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&plug_ep_cap).unwrap(), endpoint);
    assert_eq!(std::fs::read_to_string(&plug_ctok_cap).unwrap(), comp_token);
    assert_eq!(std::fs::read_to_string(&plug_ver_cap).unwrap(), "0.1.0");
    // running_pids includes BOTH companion and plugin under "bridge"
    let bridge_pids: Vec<u32> = p
        .running_pids()
        .into_iter()
        .filter(|(k, _)| k == "bridge")
        .map(|(_, pid)| pid)
        .collect();
    assert_eq!(bridge_pids.len(), 2, "expected companion + plugin PIDs");

    // Bad-companion upgrade (0.1.0 -> 0.2.0): companion exits 2 -> auto-rollback to 0.1.0,
    // preserving persistent companion data/state.db!
    let bad_comp = b"#!/bin/sh\necho gateway broken >&2\nexit 2\n";
    let p_v2 = mk_plug("0.2.0");
    companion_library(
        home.path(),
        "complib",
        "bridge",
        "shared",
        health.clone(),
        c_cfg_schema.clone(),
        &[
            ("0.2.0", p_v2.as_bytes(), bad_comp),
            ("0.1.0", p_v1.as_bytes(), c_v1.as_bytes()),
        ],
    );
    p.refresh(&caller, "complib").await.unwrap();
    let _ = std::fs::remove_file(daemon_dir.join("gateway.ready"));
    let err = p
        .install(&caller, "complib", "bridge", None)
        .await
        .unwrap_err();
    match err {
        Refused::Rule(502, msg) => assert!(msg.contains("gateway broken"), "{msg}"),
        other => panic!("expected 502 auto-rollback, got {other:?}"),
    }
    let cur_after_rb = p.installed("complib", "bridge").unwrap();
    assert_eq!(cur_after_rb.current.version.version, "0.1.0");
    assert!(cur_after_rb.previous.is_none());
    assert!(!p.plugin_dir("complib", "bridge").join("0.2.0").exists());
    assert_eq!(std::fs::read_to_string(&state_db).unwrap(), "persisted-v1");
    assert!(matches!(
        p.status(&companion::shared_runner_id("complib", "bridge")),
        Status::Running { .. }
    ));
    p.0.runner
        .ready(&inst.id, inst.port, Duration::from_secs(5))
        .await
        .unwrap();

    // Good upgrade (0.1.0 -> 0.3.0) + manual rollback (0.3.0 -> 0.1.0)
    let c_v3 = mk_comp("0.3.0");
    let p_v3 = mk_plug("0.3.0");
    companion_library(
        home.path(),
        "complib",
        "bridge",
        "shared",
        health,
        c_cfg_schema,
        &[
            ("0.3.0", p_v3.as_bytes(), c_v3.as_bytes()),
            ("0.1.0", p_v1.as_bytes(), c_v1.as_bytes()),
        ],
    );
    p.refresh(&caller, "complib").await.unwrap();
    let _ = std::fs::remove_file(daemon_dir.join("gateway.ready"));
    let _ = std::fs::remove_file(&plug_ready);
    let up = p.install(&caller, "complib", "bridge", None).await.unwrap();
    assert_eq!(up.current.version.version, "0.3.0");
    assert_eq!(std::fs::read_to_string(&comp_ver_cap).unwrap(), "0.3.0");
    assert_eq!(std::fs::read_to_string(&plug_ver_cap).unwrap(), "0.3.0");
    assert_eq!(std::fs::read_to_string(&state_db).unwrap(), "persisted-v1");

    let _ = std::fs::remove_file(daemon_dir.join("gateway.ready"));
    let _ = std::fs::remove_file(&plug_ready);
    let rb = p
        .rollback(&caller, "complib", "bridge", None)
        .await
        .unwrap();
    assert_eq!(rb.current.version.version, "0.1.0");
    assert_eq!(std::fs::read_to_string(&comp_ver_cap).unwrap(), "0.1.0");
    p.0.runner
        .ready(&inst.id, inst.port, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&plug_ver_cap).unwrap(), "0.1.0");
    assert_eq!(std::fs::read_to_string(&state_db).unwrap(), "persisted-v1");

    // Uninstall with purge_data=false stops companion, destroys its Vault item, preserves data/
    let comp_vault_item = p
        .shared_companion_state("complib", "bridge")
        .unwrap()
        .secret_item
        .unwrap();
    p.drop_instance(&inst.id).await;
    p.uninstall(&caller, "complib", "bridge", false)
        .await
        .unwrap();
    assert_eq!(
        p.status(&companion::shared_runner_id("complib", "bridge")),
        Status::Stopped
    );
    assert!(
        vault
            .with_credential(&caller.ws, &comp_vault_item, "test", "verify", |_| ())
            .is_err(),
        "uninstall must destroy companion Vault secret item"
    );
    assert_eq!(
        std::fs::read_to_string(&state_db).unwrap(),
        "persisted-v1",
        "uninstall with purge_data=false must preserve companion data/"
    );

    // Re-install, reconfigure, then uninstall with purge_data=true removes daemons/ dir
    p.install(&caller, "complib", "bridge", Some("0.1.0"))
        .await
        .unwrap();
    p.configure_companion(
        &caller,
        "complib",
        "bridge",
        BTreeMap::from([
            ("region".into(), "cn-east".into()),
            ("api_secret".into(), secret_val.into()),
        ]),
    )
    .await
    .unwrap();
    p.uninstall(&caller, "complib", "bridge", true)
        .await
        .unwrap();
    assert!(
        !daemon_dir.exists(),
        "uninstall with purge_data=true must remove companion daemon directory"
    );

    // Verify typed companion & upgrade audit entries
    let entries = audit_entries(&store, &caller.ws);
    assert!(entries.iter().any(|e| e.action == "plugin.companion.start"));
    assert!(
        entries.iter().any(|e| {
            e.action == "plugin.companion.stop" && e.detail["reason"] == "uninstalled"
        })
    );
    assert!(
        entries
            .iter()
            .any(|e| { e.action == "plugin.upgrade" && e.detail["auto_rollback"] == true })
    );
    assert!(
        entries
            .iter()
            .any(|e| { e.action == "plugin.uninstall" && e.detail["purged_data"] == false })
    );
    assert!(
        entries
            .iter()
            .any(|e| { e.action == "plugin.uninstall" && e.detail["purged_data"] == true })
    );

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn per_instance_companion_http_contract_and_atomic_disconnect_cleanup() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    let lib = companion_library(
        home.path(),
        "isolib",
        "iso",
        "per_instance",
        json!({"kind": "http", "path": "/healthz"}),
        json!([{"key": "upstream_secret", "label": "Upstream Secret", "secret": true}]),
        &[(
            "0.1.0",
            b"#!/bin/sh\ncat >/dev/null\n",
            b"#!/bin/sh\ncat >/dev/null\n",
        )],
    );

    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(None),
    )
    .unwrap();
    p.add_store(&caller, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "isolib", "iso", None).await.unwrap();

    // Shared companion endpoint rejects per_instance companions cleanly
    let err = p
        .configure_companion(&caller, "isolib", "iso", BTreeMap::new())
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(400, _)), "{err:?}");

    // Provision an instance + per-instance companion
    let done = p.installed("isolib", "iso").unwrap();
    let comp = done.current.version.companion.as_ref().unwrap();
    let inst_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:iso",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("iso-hub-tok".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_iso_1".into(),
        store: "isolib".into(),
        plugin: "iso".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::new(),
        secret_item: Some(inst_item.clone()),
        connection: Some("conn_iso_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    let cdir = p.instance_companion_dir(&inst.id);
    let (cstate, _) = p
        .provision_companion_state(
            &caller,
            "isolib",
            "iso",
            comp,
            &cdir,
            companion::instance_runner_id(&inst.id),
            BTreeMap::from([("upstream_secret".into(), "iso-upstream-999".into())]),
        )
        .await
        .unwrap();
    let comp_item = cstate.secret_item.clone().unwrap();

    // Verify HTTP health probe + endpoint + companion_token injection into plugin secrets
    assert!(companion::endpoint(&cstate).starts_with("http://127.0.0.1:"));
    let probe = companion::readiness_probe(&cstate, &comp.health).unwrap();
    assert!(matches!(
        probe,
        run::ReadinessProbe::Http { ref path, .. } if path == "/healthz"
    ));
    let prepared = p.prepare_secrets(&inst).unwrap();
    let injected_tok = prepared.companion_token.expect("companion token injected");
    assert_eq!(injected_tok.len(), 64);

    // usage_hook().on_disconnect destroys BOTH instance & per-instance companion Vault items atomically
    let hook = p.usage_hook();
    store
        .write(|tx| hook.on_disconnect(tx, &caller.ws, "conn_iso_1"))
        .unwrap();
    assert!(
        vault
            .with_credential(&caller.ws, &inst_item, "test", "verify", |_| ())
            .is_err()
    );
    assert!(
        vault
            .with_credential(&caller.ws, &comp_item, "test", "verify", |_| ())
            .is_err()
    );

    // drop_instance cleans up both processes, Vault items, and instances/<id>/companion/
    let orphan_inst_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:iso",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("orphan-hub-tok".to_string()),
            )],
        )
        .unwrap();
    let orphan = Instance {
        id: "inst_iso_orphan".into(),
        store: "isolib".into(),
        plugin: "iso".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 2,
        config: BTreeMap::new(),
        secret_item: Some(orphan_inst_item.clone()),
        connection: None,
        created: 0,
    };
    write_json(&p.instance_dir(&orphan.id).join("instance.json"), &orphan).unwrap();
    let ocdir = p.instance_companion_dir(&orphan.id);
    let (ocstate, _) = p
        .provision_companion_state(
            &caller,
            "isolib",
            "iso",
            comp,
            &ocdir,
            companion::instance_runner_id(&orphan.id),
            BTreeMap::from([("upstream_secret".into(), "orphan-secret".into())]),
        )
        .await
        .unwrap();
    let orphan_comp_item = ocstate.secret_item.unwrap();
    p.drop_instance(&orphan.id).await;
    assert!(!p.instance_dir(&orphan.id).exists());
    assert!(
        vault
            .with_credential(&caller.ws, &orphan_inst_item, "test", "verify", |_| ())
            .is_err()
    );
    assert!(
        vault
            .with_credential(&caller.ws, &orphan_comp_item, "test", "verify", |_| ())
            .is_err()
    );
    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn companion_http_api_routes_enforce_owner_and_purge_data() {
    use axum::body::Body as AxumBody;
    use axum::http::{Request, StatusCode};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    vault.init("default", "usr_owner").unwrap();

    let comp_script = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
touch "$READY"
cat >/dev/null
"#;
    let lib = companion_library(
        home.path(),
        "apilib",
        "bridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gateway.sock"}),
        json!([{"key": "api_key", "label": "API Key", "secret": true}]),
        &[("0.1.0", b"#!/bin/sh\ncat >/dev/null\n", comp_script)],
    );
    let plain_lib = library(home.path(), "0.1.0");

    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();
    let p = Plugins::new_with_runner(
        &home.path().join("steve"),
        Some("off".into()),
        store.clone(),
        vault,
        marker_probe_runner(None),
    )
    .unwrap();
    let daemon_dir = p.daemon_dir("apilib", "bridge");
    let app = api::routes(p.clone(), conns).with_state(modules);

    async fn send(
        app: axum::Router,
        method: &str,
        uri: &str,
        role: &str,
        body: Option<Value>,
    ) -> StatusCode {
        let mut req = Request::builder().method(method).uri(uri);
        let bytes = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                serde_json::to_vec(&v).unwrap()
            }
            None => Vec::new(),
        };
        let mut req = req.body(AxumBody::from(bytes)).unwrap();
        let mut user = serde_json::Map::new();
        user.insert("id".into(), json!("usr_owner"));
        user.insert("role".into(), json!(role));
        req.extensions_mut().insert(crate::api::Ctx {
            user,
            me: "usr_owner".into(),
            ws: "default".into(),
            client: None,
        });
        req.extensions_mut().insert(Caller {
            ws: "default".into(),
            me: "usr_owner".into(),
        });
        app.oneshot(req).await.unwrap().status()
    }

    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/stores",
            "owner",
            Some(json!({"address": lib}))
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/stores",
            "owner",
            Some(json!({"address": plain_lib}))
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/installed/apilib/bridge",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send(
            app.clone(),
            "POST",
            "/plugins/installed/library/echo",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );

    // Non-owner refused on PUT /companion
    assert_eq!(
        send(
            app.clone(),
            "PUT",
            "/plugins/installed/apilib/bridge/companion",
            "member",
            Some(json!({"config": {"api_key": "k1"}}))
        )
        .await,
        StatusCode::FORBIDDEN
    );
    // Plugin without companion returns 400
    assert_eq!(
        send(
            app.clone(),
            "PUT",
            "/plugins/installed/library/echo/companion",
            "owner",
            Some(json!({"config": {}}))
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    // Owner configures shared companion -> 200
    assert_eq!(
        send(
            app.clone(),
            "PUT",
            "/plugins/installed/apilib/bridge/companion",
            "owner",
            Some(json!({"config": {"api_key": "k1"}}))
        )
        .await,
        StatusCode::OK
    );
    assert!(daemon_dir.exists());

    // DELETE with ?purge_data=true deletes daemon_dir and records purged_data: true
    assert_eq!(
        send(
            app.clone(),
            "DELETE",
            "/plugins/installed/apilib/bridge?purge_data=true",
            "owner",
            None
        )
        .await,
        StatusCode::OK
    );
    assert!(!daemon_dir.exists());
    let entries = audit_entries(&store, "default");
    assert!(entries.iter().any(|e| {
        e.action == "plugin.uninstall"
            && e.detail["plugin"] == "bridge"
            && e.detail["purged_data"] == true
    }));

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn backup_restore_rehydrates_locked_plugin_and_resumes_with_original_private_data_and_vault_secrets()
 {
    let origin = tempfile::tempdir_in("/tmp").unwrap();
    let origin_home = origin.path().join("home");
    std::fs::create_dir_all(&origin_home).unwrap();
    let store = test_store(&origin_home);
    let vault = test_vault(&origin_home, &store);
    vault.init("default", "usr_owner").unwrap();

    // Shared companion and plugin both read prior state from their private data dirs and write
    // proof containing both the restored private data and the Vault-injected secret.
    let comp_script = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
CFG=$(cat "$STEVE_COMPANION_CONFIG")
TOK=$(cat "$STEVE_COMPANION_TOKEN_FILE")
PREV=$(cat "$STEVE_COMPANION_DATA/gw.state" 2>/dev/null || echo "empty")
printf 'prev=%s|cfg=%s|tok=%s' "$PREV" "$CFG" "$TOK" > "$STEVE_COMPANION_DATA/../resume-proof.txt"
touch "$READY"
cat >/dev/null
"#;
    let plugin_script = br#"#!/bin/sh
CFG=$(cat "$STEVE_PLUGIN_CONFIG")
TOK=$(cat "$STEVE_PLUGIN_TOKEN_FILE")
CTOK=$(cat "$STEVE_PLUGIN_COMPANION_TOKEN_FILE")
PREV=$(cat "$STEVE_PLUGIN_DATA/cursor.json" 2>/dev/null || echo "empty")
printf 'prev=%s|cfg=%s|tok=%s|ctok=%s' "$PREV" "$CFG" "$TOK" "$CTOK" > "$STEVE_PLUGIN_DATA/../resume-proof.txt"
cat >/dev/null
"#;

    let lib = companion_library(
        origin.path(),
        "restlib",
        "bridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gateway.sock"}),
        json!([{"key": "gateway_key", "label": "Gateway Key", "secret": true}]),
        &[("0.1.0", plugin_script, comp_script)],
    );
    let second_lib = library(origin.path(), "0.2.0");

    let p = Plugins::new_with_runner(
        &origin_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(None),
    )
    .unwrap();
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    p.add_store(&caller, &lib.to_string_lossy(), None)
        .await
        .unwrap();
    let second_store = p
        .add_store(&caller, &second_lib.to_string_lossy(), None)
        .await
        .unwrap()
        .id;
    p.install(&caller, "restlib", "bridge", None).await.unwrap();
    p.install(&caller, &second_store, "echo", None)
        .await
        .unwrap();

    p.configure_companion(
        &caller,
        "restlib",
        "bridge",
        BTreeMap::from([("gateway_key".into(), "comp-vault-secret-99".into())]),
    )
    .await
    .unwrap();

    // Seed companion & plugin private data plus Vault-backed plugin instance and runtime logs.
    let daemon_data = p.daemon_dir("restlib", "bridge").join("data");
    std::fs::write(daemon_data.join("gw.state"), "gw-cursor=42").unwrap();
    std::fs::write(
        p.daemon_dir("restlib", "bridge").join("companion.log"),
        "noisy companion log",
    )
    .unwrap();

    let inst_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:bridge",
            None,
            vec![
                (
                    VAULT_HUB_TOKEN_KEY.to_string(),
                    Zeroizing::new("hub-tok-restore-77".to_string()),
                ),
                (
                    "token".to_string(),
                    Zeroizing::new("plug-vault-secret-88".to_string()),
                ),
            ],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_restored_1".into(),
        store: "restlib".into(),
        plugin: "bridge".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::from([("endpoint".into(), "https://gw.example".into())]),
        secret_item: Some(inst_item),
        connection: Some("conn_restored_1".into()),
        created: 1,
    };
    let inst_dir = p.instance_dir(&inst.id);
    std::fs::create_dir_all(inst_dir.join("data")).unwrap();
    write_json(&inst_dir.join("instance.json"), &inst).unwrap();
    std::fs::write(inst_dir.join("data/cursor.json"), r#"{"offset":99}"#).unwrap();
    std::fs::write(inst_dir.join("plugin.log"), "noisy plugin log").unwrap();
    p.stop_all().await;

    // 1. Stage backup files using the real unified backup staging filter.
    let backup_stage = tempfile::tempdir_in("/tmp").unwrap();
    crate::backup::stage_all_for_test(&origin_home, backup_stage.path()).unwrap();
    assert!(!backup_stage.path().join("plugins/installed").exists());
    assert!(
        !backup_stage
            .path()
            .join("plugins/instances/inst_restored_1/plugin.log")
            .exists()
    );
    assert!(
        !backup_stage
            .path()
            .join("plugins/daemons/restlib/bridge/companion.log")
            .exists()
    );
    // Secrets must never appear anywhere in the staged plugin backup tree.
    assert!(
        contains_bytes_under(
            &backup_stage.path().join("plugins"),
            b"comp-vault-secret-99"
        )
        .is_empty()
    );
    assert!(
        contains_bytes_under(
            &backup_stage.path().join("plugins"),
            b"plug-vault-secret-88"
        )
        .is_empty()
    );

    // 2. Restore into a fresh empty Hub home (reusing the same SQLite Vault DB + key).
    let restored = tempfile::tempdir_in("/tmp").unwrap();
    let restored_home = restored.path().join("home");
    std::fs::create_dir_all(&restored_home).unwrap();
    fn copy_tree(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let to = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &to);
            } else {
                std::fs::copy(entry.path(), to).unwrap();
            }
        }
    }
    copy_tree(
        &backup_stage.path().join("plugins"),
        &restored_home.join("plugins"),
    );
    assert!(!restored_home.join("plugins/installed").exists());

    // 3. Verify partial manual reinstall preserves the other pending plugin in installed.lock.json.
    let rp = Plugins::new_with_runner(
        &restored_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(None),
    )
    .unwrap();
    rp.install(&caller, &second_store, "echo", Some("0.2.0"))
        .await
        .unwrap();
    let lock_mid = rp.lockfile().unwrap().unwrap();
    assert!(
        lock_mid
            .plugins
            .iter()
            .any(|lp| lp.store == "restlib" && lp.id == "bridge"),
        "partial reinstall must keep still-pending locked plugins in installed.lock.json"
    );

    // 4. Verify sha256 mismatch is refused before restoring, then restore with the real lockfile.
    let mut tampered = lock_mid.clone();
    tampered
        .plugins
        .iter_mut()
        .find(|lp| lp.id == "bridge")
        .unwrap()
        .current_sha256 = "0".repeat(64);
    write_json(&rp.lock_file(), &tampered).unwrap();
    let bad = rp.restore_from_lockfile().await;
    assert!(bad.restored.is_empty());
    assert_eq!(bad.failed.len(), 1);
    assert!(bad.failed[0].2.contains("sha256 mismatch"));

    write_json(&rp.lock_file(), &lock_mid).unwrap();
    let report = rp.restore_from_lockfile().await;
    assert_eq!(
        report.restored,
        vec![("restlib".into(), "bridge".into(), "0.1.0".into())]
    );
    assert!(report.failed.is_empty());

    // 5. Both the restarted shared companion and plugin instance read their restored data/ and Vault secrets.
    let comp_proof_path = rp.daemon_dir("restlib", "bridge").join("resume-proof.txt");
    let plug_proof_path = rp.instance_dir("inst_restored_1").join("resume-proof.txt");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if comp_proof_path.exists() && plug_proof_path.exists() {
            let c_txt = std::fs::read_to_string(&comp_proof_path).unwrap();
            let p_txt = std::fs::read_to_string(&plug_proof_path).unwrap();
            if c_txt.contains("gw-cursor=42") && p_txt.contains(r#"{"offset":99}"#) {
                assert!(c_txt.contains("comp-vault-secret-99"), "comp={c_txt}");
                assert!(p_txt.contains("plug-vault-secret-88"), "plug={p_txt}");
                assert!(p_txt.contains("hub-tok-restore-77"), "plug={p_txt}");
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "restored companion/plugin did not write resume proof in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rp.stop_all().await;
}

#[tokio::test]
async fn list_reports_domains_linked_totals_and_private_data_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let store = test_store(&home);
    let vault = test_vault(&home, &store);
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };

    // Build a v2 library plugin declaring both IM and Calendar capabilities.
    let lib_dir = tmp.path().join("lib");
    std::fs::create_dir_all(&lib_dir).unwrap();
    let tar_bytes = {
        let mut buf = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut buf, flate2::Compression::default());
            let mut ar = tar::Builder::new(gz);
            let data = b"#!/bin/sh\ncat >/dev/null\n";
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            ar.append_data(&mut h, "suite", &data[..]).unwrap();
            ar.into_inner().unwrap().finish().unwrap();
        }
        buf
    };
    let archive = lib_dir.join("suite.tar.gz");
    std::fs::write(&archive, &tar_bytes).unwrap();
    use sha2::Digest as _;
    let hash = hex::encode(sha2::Sha256::digest(&tar_bytes));
    let target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let target = match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin".to_string(),
        ("x86_64", "macos") => "x86_64-apple-darwin".to_string(),
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu".to_string(),
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu".to_string(),
        _ => target,
    };
    let index = json!({
        "store": 2,
        "id": "sumlib",
        "name": "Summary Lib",
        "plugins": [{
            "id": "suite",
            "kind": "provider",
            "name": "Suite",
            "summary": "Multi-domain provider",
            "platform": "example",
            "identities": ["self"],
            "capabilities": [
                { "id": "im.receive", "risk": "read", "label": "Chats" },
                { "id": "calendar.read", "risk": "read", "label": "Calendar" }
            ],
            "latest": "0.1.0",
            "versions": [{
                "version": "0.1.0",
                "protocol": 1,
                "entry": "suite",
                "artifacts": {
                    target: { "url": "suite.tar.gz", "sha256": hash }
                }
            }]
        }]
    });
    std::fs::write(lib_dir.join("steve-store.json"), index.to_string()).unwrap();

    let p = Plugins::new(&home, Some("off".into()), store.clone(), vault).unwrap();
    let store_id = p
        .add_store(&caller, &lib_dir.to_string_lossy(), None)
        .await
        .unwrap()
        .id;
    p.install(&caller, &store_id, "suite", None).await.unwrap();

    // Seed an account, connection, and two calendars (one enabled, one disabled) in steve-store.
    let conn_id = "con_suite_1";
    store
        .write(|w| -> steve_store::Result<()> {
            let party = w.contacts().insert(
                &caller.ws,
                &steve_store::NewParty::new("person", "Lin Zhou", &caller.me),
            )?;
            let acct = steve_store::Accounts(w).insert(
                &caller.ws,
                &steve_store::account_rows::NewAccount {
                    system_id: "feishu".into(),
                    family: "im".into(),
                    party_id: party.id,
                    kind: "personal".into(),
                    handle: "lin.zhou".into(),
                    handle_display: "lin.zhou".into(),
                    display_name: "Lin Zhou".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "test".into(),
                    source_label: "test".into(),
                },
            )?;
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: conn_id.into(),
                workspace_id: caller.ws.clone(),
                account_id: acct.id,
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec!["cal.read".into()],
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: json!({}),
                last_sync: Some(1_000),
                created_by: caller.me.clone(),
                revision: 1,
                created: 1_000,
                updated: 1_000,
            })?;
            let mut cal_repo = steve_store::calendar::CalendarRepo::new(w);
            for (i, enabled) in [(1, true), (2, false)] {
                cal_repo.insert_calendar(
                    &steve_store::calendar::CalRow {
                        id: format!("cal_{i}"),
                        workspace_id: caller.ws.clone(),
                        connection_id: conn_id.into(),
                        owner_user: caller.me.clone(),
                        ext_id: format!("ext_cal_{i}"),
                        name: format!("Calendar {i}"),
                        color: None,
                        kind: "primary".into(),
                        role: "owner".into(),
                        share: "private".into(),
                        party_id: None,
                        party_set: false,
                        detail: "full".into(),
                        enabled,
                        tz: None,
                        sync_cursor: None,
                        synced_at: Some(1_000),
                        full_at: None,
                        sync_state: "ok".into(),
                        sync_error: None,
                        gone: false,
                    },
                    1_000,
                )?;
            }
            Ok(())
        })
        .unwrap();

    // Seed one plugin instance linked to `conn_id` plus private data files (daemon + instance).
    let inst = Instance {
        id: "inst_suite_1".into(),
        store: store_id.clone(),
        plugin: "suite".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::new(),
        secret_item: None,
        connection: Some(conn_id.into()),
        created: 1,
    };
    let inst_dir = p.instance_dir(&inst.id);
    std::fs::create_dir_all(inst_dir.join("data")).unwrap();
    write_json(&inst_dir.join("instance.json"), &inst).unwrap();
    std::fs::write(inst_dir.join("data/cursor.json"), b"1234567890").unwrap();
    let daemon_data = p.daemon_dir(&store_id, "suite").join("data");
    std::fs::create_dir_all(&daemon_data).unwrap();
    std::fs::write(daemon_data.join("state.bin"), b"abcdef").unwrap();

    let out = p.list(&caller, true).unwrap();
    let plugin_json = &out["stores"][0]["plugins"][0];
    assert_eq!(plugin_json["domains"], json!(["im", "calendar"]));
    assert_eq!(
        plugin_json["linked_totals"],
        json!([{
            "domain": "calendar",
            "count": 2,
            "active": 1,
            "href": "#/calendar"
        }])
    );
    assert_eq!(plugin_json["installed"]["private_data_bytes"], json!(16));
    assert_eq!(
        plugin_json["connections"][0]["account_name"],
        json!("Lin Zhou")
    );
    assert_eq!(
        plugin_json["connections"][0]["linked"],
        json!([{
            "domain": "calendar",
            "count": 2,
            "active": 1,
            "href": "#/calendar"
        }])
    );
}
