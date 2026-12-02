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
    p.uninstall(&caller, "library", "echo").await.unwrap();
    assert!(!root.exists());
    let lock_after: InstalledLock = read_json(&p.lock_file()).unwrap();
    assert!(lock_after.plugins.is_empty());
    assert!(matches!(
        p.uninstall(&caller, "library", "echo").await.unwrap_err(),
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
        secret_item,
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
    let values = |kv: &[(&str, &str)]| -> BTreeMap<String, Zeroizing<String>> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), Zeroizing::new(v.to_string())))
            .collect()
    };
    let plain = |kv: &[(&str, &str)]| -> BTreeMap<String, String> {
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
    assert_eq!(ok.plain, plain(&[("address", "wss://x")]));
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
        secret_item: "vi_test".into(),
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
        secret_item: "vi_test".into(),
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
        secret_item: "vi_test".into(),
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
        secret_item: "vi_test".into(),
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
        secret_item,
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

    let ready_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let ready_port = ready_listener.local_addr().unwrap().port();
    let inst = Instance {
        id: "inst_vault_1".into(),
        store: "lib".into(),
        plugin: "secret-check".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: ready_port,
        config: BTreeMap::from([("address".into(), "wss://gw.example".into())]),
        secret_item: secret_item.clone(),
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

    // Plugin restart, upgrade (0.1.0 -> 0.2.0), rollback (0.2.0 -> 0.1.0), and Hub restart
    // must keep Vault secrets intact and never trigger disconnect or upstream revocation.
    let wait_captured = |cfg: &Path, tok: &Path| {
        let cfg = cfg.to_path_buf();
        let tok = tok.to_path_buf();
        async move {
            for _ in 0..100 {
                if std::fs::read_to_string(&cfg).is_ok_and(|s| s.contains(gateway_secret))
                    && std::fs::read_to_string(&tok).is_ok_and(|s| s == hub_token)
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }
    };
    let write_v2_versions = |latest: &str, versions: &[&str]| {
        let mut idx = index.clone();
        let template = idx["plugins"][0]["versions"][0].clone();
        let entries: Vec<Value> = versions
            .iter()
            .map(|ver| {
                let mut e = template.clone();
                e["version"] = json!(ver);
                e
            })
            .collect();
        idx["plugins"][0]["latest"] = json!(latest);
        idx["plugins"][0]["versions"] = Value::Array(entries);
        std::fs::write(lib.join(index::INDEX_FILE), idx.to_string()).unwrap();
    };

    // 1. Plugin restart preserves Vault secrets and re-delivers them in memory.
    let _ = std::fs::remove_file(&cap_cfg);
    let _ = std::fs::remove_file(&cap_tok);
    p.0.runner.restart(p.spec(&inst)).await;
    assert!(
        wait_captured(&cap_cfg, &cap_tok).await,
        "plugin restart must re-read intact Vault secrets"
    );

    // 2. Upgrade (0.1.0 -> 0.2.0) preserves Vault secrets and never triggers disconnect/revoke.
    // Stop the non-TCP test process so upgrade does not run a TCP readiness probe on port 1.
    p.0.runner.stop(&inst.id).await;
    let _ = std::fs::remove_file(&cap_cfg);
    let _ = std::fs::remove_file(&cap_tok);
    write_v2_versions("0.2.0", &["0.2.0", "0.1.0"]);
    p.refresh(&caller, "lib").await.unwrap();
    p.install(&caller, "lib", "secret-check", Some("0.2.0"))
        .await
        .unwrap();
    p.0.runner.ensure(p.spec(&inst));
    assert!(
        wait_captured(&cap_cfg, &cap_tok).await,
        "plugin upgrade must preserve Vault secrets"
    );

    // 3. Rollback (0.2.0 -> 0.1.0) preserves Vault secrets and never triggers disconnect/revoke.
    p.0.runner.stop(&inst.id).await;
    let _ = std::fs::remove_file(&cap_cfg);
    let _ = std::fs::remove_file(&cap_tok);
    p.rollback(&caller, "lib", "secret-check", Some("0.1.0"))
        .await
        .unwrap();
    p.0.runner.ensure(p.spec(&inst));
    assert!(
        wait_captured(&cap_cfg, &cap_tok).await,
        "plugin rollback must preserve Vault secrets"
    );

    // 4. Hub restart (stop_all + new Plugins manager) preserves Vault secrets.
    p.stop_all().await;
    let p_restarted = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    assert!(
        vault
            .with_credential(&caller.ws, &secret_item, "test", "verify", |_| ())
            .is_ok(),
        "Vault secret item must remain intact across restart, upgrade, rollback and Hub restart"
    );
    assert!(
        p_restarted.prepare_secrets(&inst).is_ok(),
        "prepare_secrets must succeed after Hub restart"
    );
    let pre_disconnect_audits = audit_entries(&store, &caller.ws);
    assert!(
        !pre_disconnect_audits
            .iter()
            .any(|e| e.action == "connection.delete"),
        "restart, upgrade, rollback, and Hub restart must never emit connection.delete / revoke"
    );

    // Atomic disconnect hook destroys the Vault secret item in the disconnect transaction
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
        secret_item: orphan_item.clone(),
        connection: None,
        created: 0,
    };
    write_json(&p.instance_dir(&orphan.id).join("instance.json"), &orphan).unwrap();
    // If Vault destruction fails, drop_instance MUST return Err and retain instance.json so
    // reconcile can retry Vault cleanup instead of permanently leaking an orphan Vault item.
    let err = p
        .drop_instance_with(&orphan.id, |_, _, _| async {
            anyhow::bail!("simulated vault write error")
        })
        .await
        .expect_err("vault destroy failure must propagate");
    assert!(format!("{err:#}").contains("simulated vault write error"));
    assert!(
        p.instance_dir(&orphan.id).join("instance.json").exists(),
        "instance.json must stay on disk for cleanup retry after vault failure"
    );
    assert!(
        vault
            .with_credential(&caller.ws, &orphan_item, "test", "verify", |_| ())
            .is_ok(),
        "vault item is still present prior to retry"
    );

    // Retry succeeds: destroys Vault secret AND removes instance directory.
    p.drop_instance(&orphan.id).await.unwrap();
    assert!(!p.instance_dir(&orphan.id).exists());
    assert!(
        vault
            .with_credential(&caller.ws, &orphan_item, "test", "verify", |_| ())
            .is_err(),
        "drop_instance retry must destroy vault secret item"
    );

    p.stop_all().await;
    drop(ready_listener);
}

#[cfg(unix)]
#[tokio::test]
async fn failed_upgrade_preserves_previous_rollback_cache_and_installed_json() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    // Install A (0.1.0), then upgrade to B (0.2.0) so rollback cache has current=0.2.0, previous=0.1.0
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

    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.2.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
            ("0.1.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();
    let at_b = p.install(&caller, "library", "echo", None).await.unwrap();
    assert_eq!(at_b.current.version.version, "0.2.0");
    assert_eq!(at_b.previous.as_ref().unwrap().version.version, "0.1.0");

    // Attach a running instance on B (0.2.0)
    let secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:echo",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("tok-rb-cache".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_rb_cache".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: 1,
        config: BTreeMap::new(),
        secret_item,
        connection: Some("conn_rb_cache".into()),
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

    // Attempt upgrade to broken C (0.3.0)
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.3.0", b"#!/bin/sh\necho broken-v3 >&2\nexit 1\n"),
            ("0.2.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
            ("0.1.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();
    let err = p
        .install(&caller, "library", "echo", None)
        .await
        .unwrap_err();
    match &err {
        Refused::Rule(502, msg) => assert!(msg.contains("broken-v3"), "{msg}"),
        other => panic!("expected 502 auto-rollback, got {other:?}"),
    }

    // B (0.2.0) AND previous A (0.1.0) MUST remain completely intact; failed C (0.3.0) is removed
    let after = p.installed("library", "echo").unwrap();
    assert_eq!(after.current.version.version, "0.2.0");
    assert_eq!(
        after.previous.as_ref().map(|v| v.version.version.as_str()),
        Some("0.1.0"),
        "failed upgrade must NEVER discard previous rollback target A"
    );
    let root = p.plugin_dir("library", "echo");
    assert!(root.join("0.2.0/bin/echo").is_file());
    assert!(root.join("0.1.0/bin/echo").is_file());
    assert!(!root.join("0.3.0").exists());

    // Manual rollback from B -> A still works immediately from local cache
    let rolled = p.rollback(&caller, "library", "echo", None).await.unwrap();
    assert_eq!(rolled.current.version.version, "0.1.0");
    assert_eq!(rolled.previous.as_ref().unwrap().version.version, "0.2.0");

    p.stop_all().await;
}

#[tokio::test]
async fn concurrent_reconcile_cannot_hijack_upgrade_readiness_or_drop_rollback_cache() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    // Install A (0.1.0), then upgrade to B (0.2.0) whose process actually listens on
    // `STEVE_PLUGIN_LISTEN` and takes ~350ms to exit on SIGTERM.
    let slow_exit_b: &[u8] = br#"#!/bin/sh
exec python3 -c '
import os, signal, socket, time
host, port = os.environ["STEVE_PLUGIN_LISTEN"].rsplit(":", 1)
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((host, int(port)))
s.listen(8)
with open(os.path.join(os.environ["STEVE_PLUGIN_DATA"], "b_runs.txt"), "a") as f:
    f.write("run\n")
stopping = False
def on_term(_sig, _frame):
    global stopping
    stopping = True
signal.signal(signal.SIGTERM, on_term)
s.settimeout(0.05)
while not stopping:
    try:
        conn, _ = s.accept()
        conn.close()
    except socket.timeout:
        pass
time.sleep(0.35)
s.close()
'
"#;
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

    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.2.0", slow_exit_b),
            ("0.1.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();
    p.install(&caller, "library", "echo", None).await.unwrap();

    let secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:echo",
            None,
            vec![(
                VAULT_HUB_TOKEN_KEY.to_string(),
                Zeroizing::new("tok-race-guard".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_upgrade_race".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        port: run::free_port().unwrap(),
        config: BTreeMap::new(),
        secret_item,
        connection: Some("conn_upgrade_race".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    p.0.runner
        .ready(&inst.id, inst.port, Duration::from_secs(5))
        .await
        .expect("B must bind and listen on STEVE_PLUGIN_LISTEN");

    // Publish broken C (0.3.0) while a background task hammers `ensure(spec(B))` like `reconcile`.
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.3.0", b"#!/bin/sh\necho broken-v3-race >&2\nexit 1\n"),
            ("0.2.0", slow_exit_b),
            ("0.1.0", b"#!/bin/sh\nexec cat >/dev/null\n"),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();

    let stop_reconcile = tokio_util::sync::CancellationToken::new();
    let p_bg = p.clone();
    let inst_bg = inst.clone();
    let cancel_bg = stop_reconcile.clone();
    let bg = tokio::spawn(async move {
        let mut calls = 0usize;
        while !cancel_bg.is_cancelled() {
            p_bg.0.runner.ensure(p_bg.spec(&inst_bg));
            calls += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        calls
    });

    let err = p
        .install(&caller, "library", "echo", None)
        .await
        .expect_err("broken candidate C must fail readiness even under concurrent reconcile");
    stop_reconcile.cancel();
    let calls = bg.await.unwrap();
    assert!(calls >= 5, "expected concurrent ensure calls, got {calls}");

    match &err {
        Refused::Rule(502, msg) => assert!(msg.contains("broken-v3-race"), "{msg}"),
        other => panic!("expected 502 auto-rollback, got {other:?}"),
    }
    // B must come back online cleanly after auto-rollback, with exactly 2 starts total (initial +
    // auto-rollback restore, never re-launched during C's stop window).
    p.0.runner
        .ready(&inst.id, inst.port, Duration::from_secs(5))
        .await
        .expect("B must be restored after auto-rollback");
    let b_runs = p.instance_dir(&inst.id).join("data/b_runs.txt");
    assert_eq!(
        std::fs::read_to_string(&b_runs)
            .unwrap_or_default()
            .lines()
            .count(),
        2,
        "B must only start once initially and once on auto-rollback"
    );
    let after = p.installed("library", "echo").unwrap();
    assert_eq!(after.current.version.version, "0.2.0");
    assert_eq!(
        after.previous.as_ref().map(|v| v.version.version.as_str()),
        Some("0.1.0"),
        "rollback cache A must stay intact"
    );
    let root = p.plugin_dir("library", "echo");
    assert!(root.join("0.1.0/bin/echo").is_file());
    assert!(root.join("0.2.0/bin/echo").is_file());
    assert!(!root.join("0.3.0").exists());

    p.stop_all().await;
}

#[tokio::test]
async fn rollback_explicit_version_refuses_upgrades_and_same_version() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    let dir = library_with_versions(
        home.path(),
        "library",
        &[
            ("0.3.0", b"#!/bin/sh\ncat\n"),
            ("0.2.0", b"#!/bin/sh\ncat\n"),
            ("0.1.0", b"#!/bin/sh\ncat\n"),
        ],
    );
    let p = Plugins::new(&steve_home, Some("off".into()), store, vault).unwrap();
    p.add_store(&caller, dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "library", "echo", Some("0.2.0"))
        .await
        .unwrap();

    // Upgrading, re-installing same version, or passing an overlong version through /rollback is refused
    let overlong = format!("0.1.0+{}", "a".repeat(index::MAX_VERSION_BYTES));
    assert!(matches!(
        p.rollback(&caller, "library", "echo", Some(&overlong))
            .await
            .unwrap_err(),
        Refused::Rule(400, _)
    ));
    assert!(matches!(
        p.rollback(&caller, "library", "echo", Some("0.3.0"))
            .await
            .unwrap_err(),
        Refused::Rule(400, _)
    ));
    assert!(matches!(
        p.rollback(&caller, "library", "echo", Some("0.2.0"))
            .await
            .unwrap_err(),
        Refused::Rule(400, _)
    ));
    // Explicit older version succeeds without dropping change lock
    let rb = p
        .rollback(&caller, "library", "echo", Some("0.1.0"))
        .await
        .unwrap();
    assert_eq!(rb.current.version.version, "0.1.0");
}

#[tokio::test]
async fn remove_store_destroys_vault_before_updating_stores_json_and_propagates_error() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    vault.init(&caller.ws, &caller.me).unwrap();

    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    let item_id = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin-store:priv-lib",
            None,
            vec![(
                VAULT_STORE_TOKEN_KEY.to_string(),
                Zeroizing::new("pat-123".to_string()),
            )],
        )
        .unwrap();
    let rec = StoreRec {
        id: "priv-lib".into(),
        address: "https://plugins.example/steve-store.json".into(),
        added: now(),
        checked: None,
        error: None,
        etag: None,
        private: true,
        auth_item: Some(item_id.clone()),
        auth_ws: Some(caller.ws.clone()),
        index: None,
    };
    write_json(&p.stores_file(), &vec![rec]).unwrap();

    // Simulated Vault destruction failure must propagate 500 AND keep the store in stores.json
    let err = p
        .remove_store_with(&caller, "priv-lib", |_, _, _| async {
            anyhow::bail!("simulated vault error")
        })
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(500, _)), "{err:?}");
    assert_eq!(p.stores().unwrap().len(), 1);
    assert!(
        vault
            .with_credential(&caller.ws, &item_id, "test", "verify", |_| ())
            .is_ok(),
        "vault item still intact prior to retry"
    );

    // Real remove_store destroys Vault item first and then removes store from stores.json
    p.remove_store(&caller, "priv-lib").await.unwrap();
    assert!(p.stores().unwrap().is_empty());
    assert!(
        vault
            .with_credential(&caller.ws, &item_id, "test", "verify", |_| ())
            .is_err(),
        "vault item must be destroyed on remove_store"
    );
}

#[tokio::test]
async fn sync_stores_does_not_hold_change_lock_during_http_request() {
    use axum::Router;
    use axum::routing::get;

    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);

    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let entered_srv = entered.clone();
    let release_srv = release.clone();
    let body = json!({
        "store": 2,
        "name": "Slow",
        "plugins": []
    })
    .to_string();
    let app = Router::new().route(
        "/steve-store.json",
        get(move || {
            let entered_srv = entered_srv.clone();
            let release_srv = release_srv.clone();
            let body = body.clone();
            async move {
                entered_srv.notify_one();
                release_srv.notified().await;
                body
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let p = Plugins::new(&steve_home, Some("off".into()), store, vault).unwrap();
    let rec = StoreRec {
        id: "slow".into(),
        address: format!("http://127.0.0.1:{port}/steve-store.json"),
        added: now(),
        checked: None,
        error: None,
        etag: None,
        private: false,
        auth_item: None,
        auth_ws: None,
        index: None,
    };
    write_json(&p.stores_file(), &vec![rec]).unwrap();

    let p_sync = p.clone();
    let sync_task = tokio::spawn(async move {
        p_sync.sync_stores(false).await;
    });
    // Wait until HTTP request is actively in flight on the server
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("HTTP request must reach local test server");
    // `change` lock MUST NOT be held while the HTTP fetch is in progress
    let guard =
        p.0.change
            .try_lock()
            .expect("sync_stores must not hold change lock across HTTP I/O");
    drop(guard);

    release.notify_one();
    sync_task.await.unwrap();
    let synced = p.stores().unwrap();
    assert!(synced[0].error.is_none());
    assert!(synced[0].checked.is_some());
    assert!(synced[0].index.is_some());
    srv.abort();
}

#[test]
fn strip_url_queries_and_write_private_cleanup_work() {
    assert_eq!(
        strip_url_queries(
            "download failed for https://objects.githubusercontent.com/a.tar.gz?X-Amz-Signature=secret&exp=1#frag (403)"
        ),
        "download failed for https://objects.githubusercontent.com/a.tar.gz (403)"
    );
    assert_eq!(
        strip_url_queries("plain error without urls"),
        "plain error without urls"
    );

    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("target-is-nonempty-dir");
    std::fs::create_dir_all(blocker.join("child")).unwrap();
    assert!(write_private(&blocker, b"hello").is_err());
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "write_private must remove temporary file on failure: {leftovers:?}"
    );
}
